//! S3 Multipart Upload HTTP handlers (`13-4` / `14-2`):
//! `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`,
//! `AbortMultipartUpload`, `ListParts`, and `ListMultipartUploads`.
//! Supports both fixed `Content-Length` and `Transfer-Encoding: chunked`, and
//! offloads all blocking filesystem + `sync_all()` work to `spawn_blocking`.

use std::fs;

use md5::{Digest, Md5};
use tokio::net::TcpStream;

use super::http::{
    error_reply, method_not_allowed, valid_header_value, xml_reply, Body, Ctx, Req, Response,
    MAX_BODY_BYTES,
};
use super::http_chunked::{read_chunked_bytes, read_chunked_to_file, BodyFraming};
use super::multipart_store::{
    assemble_parts, load_upload_meta, new_upload_id, part_bin_path, part_meta_path,
    read_body_bytes, scan_parts, scan_uploads, upload_dir, write_json_atomic, PartSidecar,
    UploadMeta,
};
use super::multipart_xml::{
    self, complete_result, initiate_result, list_parts_result, list_uploads_result,
};
use super::now_ms;
use super::object;
use super::router::{decode_base64_md5, empty_reply, internal};

const MAX_PART_NUMBER: u32 = 10_000;
const MAX_COMPLETE_XML_BYTES: u64 = 4 * 1024 * 1024;

fn no_such_upload(resource: &str) -> Response {
    error_reply(
        404,
        "NoSuchUpload",
        "The specified multipart upload does not exist.",
        resource,
    )
}

fn no_such_bucket(resource: &str) -> Response {
    error_reply(404, "NoSuchBucket", "the specified bucket does not exist", resource)
}

/// Dispatch object-level multipart requests (`?uploads` or `?uploadId=...`).
pub(crate) async fn route_object(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    if req.q("uploads").is_some() {
        return if req.method == "POST" {
            create_upload(ctx, req, key, resource).await
        } else {
            method_not_allowed(resource)
        };
    }
    let Some(upload_id) = req.q("uploadId") else {
        return method_not_allowed(resource);
    };
    match req.method.as_str() {
        "PUT" => upload_part(ctx, req, key, upload_id, sock, leftover, framing, resource).await,
        "POST" => complete_upload(ctx, req, key, upload_id, sock, leftover, framing, resource).await,
        "DELETE" => abort_upload(ctx, req, key, upload_id, resource).await,
        "GET" => list_parts(ctx, req, key, upload_id, resource).await,
        _ => method_not_allowed(resource),
    }
}

/// `GET /{bucket}?uploads`: ListMultipartUploads.
pub(crate) async fn list_uploads(ctx: &Ctx, req: &Req, resource: &str) -> Response {
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let prefix = req.q("prefix").unwrap_or("").to_string();
    let prefix_c = prefix.clone();
    let bucket_c = bucket.clone();
    match tokio::task::spawn_blocking(move || {
        if !object::bucket_exists(&store, &bucket_c) {
            return None;
        }
        Some(scan_uploads(&store, &bucket_c, &prefix_c))
    })
    .await
    {
        Ok(Some(uploads)) => xml_reply(200, list_uploads_result(&bucket, &prefix, &uploads)),
        Ok(None) => no_such_bucket(resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

async fn create_upload(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    let content_type = req
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();
    if !valid_header_value(&content_type) {
        return error_reply(
            400,
            "InvalidArgument",
            "content-type must not contain control characters",
            resource,
        );
    }
    let upload_id = new_upload_id();
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let key_s = key.to_string();
    let uid_c = upload_id.clone();
    match tokio::task::spawn_blocking(move || {
        if !object::bucket_exists(&store, &bucket) {
            return Ok(Err(404u16));
        }
        let Some(udir) = upload_dir(&store, &bucket, &uid_c) else {
            return Ok(Err(400u16));
        };
        fs::create_dir_all(&udir)?;
        let meta = UploadMeta {
            bucket,
            key: key_s,
            content_type,
            initiated_ms: now_ms(),
        };
        if let Err(e) = write_json_atomic(&udir.join("meta.json"), &meta) {
            let _ = fs::remove_dir_all(&udir);
            return Err(e);
        }
        Ok(Ok(()))
    })
    .await
    {
        Ok(Ok(Ok(()))) => xml_reply(200, initiate_result(&req.bucket, key, &upload_id)),
        Ok(Ok(Err(404))) => no_such_bucket(resource),
        Ok(Ok(Err(_))) => error_reply(400, "InvalidArgument", "invalid upload target", resource),
        Ok(Err(e)) => internal(&e, resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

#[allow(clippy::too_many_arguments)]
async fn upload_part(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    upload_id: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    let (udir_c, bucket_c, key_c) = (udir.clone(), req.bucket.clone(), key.to_string());
    let exists = tokio::task::spawn_blocking(move || load_upload_meta(&udir_c, &bucket_c, &key_c).is_some())
        .await
        .unwrap_or(false);
    if !exists {
        return no_such_upload(resource);
    }
    let part_num = match req.q("partNumber").and_then(|s| s.parse::<u32>().ok()) {
        Some(n) if (1..=MAX_PART_NUMBER).contains(&n) => n,
        _ => {
            return error_reply(
                400,
                "InvalidArgument",
                "partNumber must be an integer between 1 and 10000",
                resource,
            );
        }
    };
    let expected_md5 = match req.header("content-md5") {
        Some(raw) => match decode_base64_md5(raw) {
            Some(d) => Some(d),
            None => {
                return error_reply(
                    400,
                    "InvalidDigest",
                    "The Content-MD5 you specified was invalid.",
                    resource,
                );
            }
        },
        None => None,
    };
    let tmp = udir.join(format!("part_{part_num:05}.tmp"));
    let dst = part_bin_path(&udir, part_num);
    let read_res = match framing {
        BodyFraming::Fixed(len) => {
            super::multipart_stream::stream_upload_part_fixed(
                sock,
                leftover,
                len,
                &tmp,
                std::time::Duration::from_secs(300),
            )
            .await
            .map(|(etag, digest)| (etag, digest, len))
        }
        BodyFraming::Chunked => read_chunked_to_file(sock, leftover, &tmp, MAX_BODY_BYTES).await,
    };
    match read_res {
        Ok((etag, digest, part_size)) => {
            if let Some(want) = expected_md5 {
                if want != digest {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return error_reply(
                        400,
                        "BadDigest",
                        "The Content-MD5 you specified did not match what we received.",
                        resource,
                    );
                }
            }
            let sidecar = PartSidecar {
                part_number: part_num,
                etag: etag.clone(),
                md5_hex: hex::encode(digest),
                size: part_size,
                last_modified_ms: now_ms(),
            };
            let meta_p = part_meta_path(&udir, part_num);
            let tmp_c = tmp.clone();
            match tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                fs::rename(&tmp_c, &dst)?;
                write_json_atomic(&meta_p, &sidecar)
            })
            .await
            {
                Ok(Ok(())) => Response {
                    status: 200,
                    content_type: "application/xml".into(),
                    headers: vec![("ETag".into(), etag)],
                    body: Body::Empty,
                },
                Ok(Err(e)) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    internal(&e, resource)
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    error_reply(500, "InternalError", &e.to_string(), resource)
                }
            }
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            error_reply(400, "IncompleteBody", &format!("part body read failed: {e}"), resource)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_upload(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    upload_id: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    let (udir_c, bucket_c, key_c) = (udir.clone(), req.bucket.clone(), key.to_string());
    let Some(meta) = tokio::task::spawn_blocking(move || load_upload_meta(&udir_c, &bucket_c, &key_c))
        .await
        .ok()
        .flatten()
    else {
        return no_such_upload(resource);
    };
    let body = match framing {
        BodyFraming::Fixed(len) => {
            if len > MAX_COMPLETE_XML_BYTES {
                return error_reply(400, "MalformedXML", "CompleteMultipartUpload XML too large", resource);
            }
            match read_body_bytes(sock, leftover, len).await {
                Ok(b) => b,
                Err(e) => {
                    return error_reply(400, "IncompleteBody", &format!("failed to read complete XML: {e}"), resource);
                }
            }
        }
        BodyFraming::Chunked => match read_chunked_bytes(sock, leftover, MAX_COMPLETE_XML_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                return error_reply(400, "IncompleteBody", &format!("failed to read chunked XML: {e}"), resource);
            }
        },
    };
    let req_parts = match multipart_xml::parse_complete_xml(&body) {
        Ok(p) => p,
        Err(e) => return error_reply(400, "MalformedXML", &e, resource),
    };
    let store = ctx.store.clone();
    let bucket_s = req.bucket.clone();
    let key_s = key.to_string();
    let res_s = resource.to_string();
    let udir_c = udir.clone();
    let res_v = res_s.clone();
    let validated = tokio::task::spawn_blocking(move || -> Result<(Vec<std::path::PathBuf>, String, u64), Response> {
        let mut part_files = Vec::with_capacity(req_parts.len());
        let mut md5_concat = Vec::with_capacity(req_parts.len() * 16);
        let mut prev_num = 0u32;
        let mut total_len = 0u64;
        for cp in &req_parts {
            if cp.part_number == 0 || cp.part_number > MAX_PART_NUMBER {
                return Err(error_reply(400, "InvalidPart", "part number out of range", &res_v));
            }
            if cp.part_number <= prev_num {
                return Err(error_reply(400, "InvalidPartOrder", "The list of parts was not in ascending order.", &res_v));
            }
            prev_num = cp.part_number;
            let raw = fs::read(part_meta_path(&udir_c, cp.part_number))
                .map_err(|_| error_reply(400, "InvalidPart", "specified part was not found", &res_v))?;
            let sidecar: PartSidecar = serde_json::from_slice(&raw)
                .map_err(|_| error_reply(400, "InvalidPart", "corrupt part metadata", &res_v))?;
            if sidecar.etag.trim().trim_matches('"') != cp.etag.trim().trim_matches('"') {
                return Err(error_reply(400, "InvalidPart", "part ETag mismatch", &res_v));
            }
            let raw_md5 = hex::decode(&sidecar.md5_hex)
                .map_err(|_| error_reply(400, "InvalidPart", "corrupt part digest", &res_v))?;
            md5_concat.extend_from_slice(&raw_md5);
            total_len = total_len.saturating_add(sidecar.size);
            part_files.push(part_bin_path(&udir_c, cp.part_number));
        }
        let composite_etag = format!("\"{}-{}\"", hex::encode(Md5::digest(&md5_concat)), part_files.len());
        Ok((part_files, composite_etag, total_len))
    })
    .await;
    let (part_files, composite_etag, total_len) = match validated {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let res: Result<Result<String, Response>, tokio::task::JoinError> =
        if total_len <= super::blob_pack_stream::MAX_STREAM_PACK_BYTES {
            match super::multipart_stream::complete_into_blobpack(
                &store,
                &bucket_s,
                &key_s,
                &meta.content_type,
                &composite_etag,
                total_len,
                part_files,
                udir,
            )
            .await
            {
                Ok(_) => Ok(Ok(composite_etag)),
                Err(e) => Ok(Err(internal(&e, &res_s))),
            }
        } else {
            tokio::task::spawn_blocking(move || -> Result<String, Response> {
                let (tmp_final, dst_final) =
                    object::stage_paths(&store, &bucket_s, &key_s).map_err(|e| internal(&e, &res_s))?;
                if let Err(e) = assemble_parts(&part_files, &tmp_final) {
                    let _ = fs::remove_file(&tmp_final);
                    return Err(internal(&e, &res_s));
                }
                if let Err(e) = object::commit(&dst_final, &tmp_final, &composite_etag, &meta.content_type) {
                    let _ = fs::remove_file(&tmp_final);
                    return Err(internal(&e, &res_s));
                }
                super::blob_pack::delete_if_present(&store, &bucket_s, &key_s);
                super::meta_cache::refresh_from_dst(&store, &bucket_s, &key_s, &dst_final);
                let _ = fs::remove_dir_all(&udir);
                Ok(composite_etag)
            })
            .await
        };
    match res {
        Ok(Ok(composite_etag)) => {
            let xml_body = complete_result(resource, &req.bucket, key, &composite_etag);
            Response {
                status: 200,
                content_type: "application/xml".into(),
                headers: vec![("ETag".into(), composite_etag)],
                body: Body::Bytes(xml_body.into_bytes()),
            }
        }
        Ok(Err(resp)) => resp,
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

async fn abort_upload(ctx: &Ctx, req: &Req, key: &str, upload_id: &str, resource: &str) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    let (bucket, key_s) = (req.bucket.clone(), key.to_string());
    match tokio::task::spawn_blocking(move || {
        if load_upload_meta(&udir, &bucket, &key_s).is_none() {
            return false;
        }
        let _ = fs::remove_dir_all(&udir);
        true
    })
    .await
    {
        Ok(true) => empty_reply(204),
        Ok(false) => no_such_upload(resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

async fn list_parts(ctx: &Ctx, req: &Req, key: &str, upload_id: &str, resource: &str) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    let (bucket, key_s) = (req.bucket.clone(), key.to_string());
    match tokio::task::spawn_blocking(move || {
        load_upload_meta(&udir, &bucket, &key_s)?;
        Some(scan_parts(&udir))
    })
    .await
    {
        Ok(Some(parts)) => xml_reply(200, list_parts_result(&req.bucket, key, upload_id, &parts)),
        Ok(None) => no_such_upload(resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}
