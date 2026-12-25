//! S3 Multipart Upload HTTP handlers (`13-4`):
//! `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`,
//! `AbortMultipartUpload`, `ListParts`, and `ListMultipartUploads`.

use std::fs;

use md5::{Digest, Md5};
use tokio::net::TcpStream;

use super::http::{
    error_reply, method_not_allowed, valid_header_value, xml_reply, Body, Ctx, Req, Response,
};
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
use super::router::{decode_base64_md5, empty_reply, internal, read_body_to_file};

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
    len: u64,
    resource: &str,
) -> Response {
    if req.q("uploads").is_some() {
        return if req.method == "POST" {
            create_upload(ctx, req, key, resource)
        } else {
            method_not_allowed(resource)
        };
    }
    let Some(upload_id) = req.q("uploadId") else {
        return method_not_allowed(resource);
    };
    match req.method.as_str() {
        "PUT" => upload_part(ctx, req, key, upload_id, sock, leftover, len, resource).await,
        "POST" => complete_upload(ctx, req, key, upload_id, sock, leftover, len, resource).await,
        "DELETE" => abort_upload(ctx, req, key, upload_id, resource),
        "GET" => list_parts(ctx, req, key, upload_id, resource),
        _ => method_not_allowed(resource),
    }
}

/// `GET /{bucket}?uploads`: ListMultipartUploads.
pub(crate) fn list_uploads(ctx: &Ctx, req: &Req, resource: &str) -> Response {
    if !object::bucket_exists(&ctx.store, &req.bucket) {
        return no_such_bucket(resource);
    }
    let prefix = req.q("prefix").unwrap_or("");
    let uploads = scan_uploads(&ctx.store, &req.bucket, prefix);
    xml_reply(200, list_uploads_result(&req.bucket, prefix, &uploads))
}

fn create_upload(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    if !object::bucket_exists(&ctx.store, &req.bucket) {
        return no_such_bucket(resource);
    }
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
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, &upload_id) else {
        return error_reply(400, "InvalidArgument", "invalid upload target", resource);
    };
    if let Err(e) = fs::create_dir_all(&udir) {
        return internal(&e, resource);
    }
    let meta = UploadMeta {
        bucket: req.bucket.clone(),
        key: key.to_string(),
        content_type,
        initiated_ms: now_ms(),
    };
    if let Err(e) = write_json_atomic(&udir.join("meta.json"), &meta) {
        let _ = fs::remove_dir_all(&udir);
        return internal(&e, resource);
    }
    xml_reply(200, initiate_result(&req.bucket, key, &upload_id))
}

#[allow(clippy::too_many_arguments)]
async fn upload_part(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    upload_id: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: u64,
    resource: &str,
) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    if load_upload_meta(&udir, &req.bucket, key).is_none() {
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
    match read_body_to_file(sock, leftover, len, &tmp).await {
        Ok((etag, digest)) => {
            if let Some(want) = expected_md5 {
                if want != digest {
                    let _ = fs::remove_file(&tmp);
                    return error_reply(
                        400,
                        "BadDigest",
                        "The Content-MD5 you specified did not match what we received.",
                        resource,
                    );
                }
            }
            if let Err(e) = fs::rename(&tmp, &dst) {
                let _ = fs::remove_file(&tmp);
                return internal(&e, resource);
            }
            let sidecar = PartSidecar {
                part_number: part_num,
                etag: etag.clone(),
                md5_hex: hex::encode(digest),
                size: len,
                last_modified_ms: now_ms(),
            };
            if let Err(e) = write_json_atomic(&part_meta_path(&udir, part_num), &sidecar) {
                return internal(&e, resource);
            }
            Response {
                status: 200,
                content_type: "application/xml".into(),
                headers: vec![("ETag".into(), etag)],
                body: Body::Empty,
            }
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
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
    len: u64,
    resource: &str,
) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    let Some(meta) = load_upload_meta(&udir, &req.bucket, key) else {
        return no_such_upload(resource);
    };
    if len > MAX_COMPLETE_XML_BYTES {
        return error_reply(400, "MalformedXML", "CompleteMultipartUpload XML too large", resource);
    }
    let body = match read_body_bytes(sock, leftover, len).await {
        Ok(b) => b,
        Err(e) => {
            return error_reply(
                400,
                "IncompleteBody",
                &format!("failed to read complete XML: {e}"),
                resource,
            );
        }
    };
    let req_parts = match multipart_xml::parse_complete_xml(&body) {
        Ok(p) => p,
        Err(e) => return error_reply(400, "MalformedXML", &e, resource),
    };
    let mut part_files = Vec::with_capacity(req_parts.len());
    let mut md5_concat = Vec::with_capacity(req_parts.len() * 16);
    let mut prev_num = 0u32;
    for cp in &req_parts {
        if cp.part_number == 0 || cp.part_number > MAX_PART_NUMBER {
            return error_reply(400, "InvalidPart", "part number out of range", resource);
        }
        if cp.part_number <= prev_num {
            return error_reply(
                400,
                "InvalidPartOrder",
                "The list of parts was not in ascending order.",
                resource,
            );
        }
        prev_num = cp.part_number;
        let Ok(raw) = fs::read(part_meta_path(&udir, cp.part_number)) else {
            return error_reply(400, "InvalidPart", "specified part was not found", resource);
        };
        let Ok(sidecar) = serde_json::from_slice::<PartSidecar>(&raw) else {
            return error_reply(400, "InvalidPart", "corrupt part metadata", resource);
        };
        if sidecar.etag.trim().trim_matches('"') != cp.etag.trim().trim_matches('"') {
            return error_reply(400, "InvalidPart", "part ETag mismatch", resource);
        }
        let Ok(raw_md5) = hex::decode(&sidecar.md5_hex) else {
            return error_reply(400, "InvalidPart", "corrupt part digest", resource);
        };
        md5_concat.extend_from_slice(&raw_md5);
        part_files.push(part_bin_path(&udir, cp.part_number));
    }
    let composite_etag = format!("\"{}-{}\"", hex::encode(Md5::digest(&md5_concat)), part_files.len());
    let (tmp_final, dst_final) = match object::stage_paths(&ctx.store, &req.bucket, key) {
        Ok(pair) => pair,
        Err(e) => return internal(&e, resource),
    };
    let tmp_clone = tmp_final.clone();
    match tokio::task::spawn_blocking(move || assemble_parts(&part_files, &tmp_clone)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = fs::remove_file(&tmp_final);
            return internal(&e, resource);
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_final);
            return error_reply(500, "InternalError", &e.to_string(), resource);
        }
    }
    if let Err(e) = object::commit(&dst_final, &tmp_final, &composite_etag, &meta.content_type) {
        let _ = fs::remove_file(&tmp_final);
        return internal(&e, resource);
    }
    let _ = fs::remove_dir_all(&udir);
    let xml_body = complete_result(resource, &req.bucket, key, &composite_etag);
    Response {
        status: 200,
        content_type: "application/xml".into(),
        headers: vec![("ETag".into(), composite_etag)],
        body: Body::Bytes(xml_body.into_bytes()),
    }
}

fn abort_upload(ctx: &Ctx, req: &Req, key: &str, upload_id: &str, resource: &str) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    if load_upload_meta(&udir, &req.bucket, key).is_none() {
        return no_such_upload(resource);
    }
    let _ = fs::remove_dir_all(&udir);
    empty_reply(204)
}

fn list_parts(ctx: &Ctx, req: &Req, key: &str, upload_id: &str, resource: &str) -> Response {
    let Some(udir) = upload_dir(&ctx.store, &req.bucket, upload_id) else {
        return no_such_upload(resource);
    };
    if load_upload_meta(&udir, &req.bucket, key).is_none() {
        return no_such_upload(resource);
    }
    let parts = scan_parts(&udir);
    xml_reply(200, list_parts_result(&req.bucket, key, upload_id, &parts))
}
