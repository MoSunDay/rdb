//! S3 object PUT and request-body streaming helpers (`32-4`).

use std::path::Path;

use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::super::http::{
    error_reply, valid_header_value, Body, Ctx, Req, Response, BODY_TIMEOUT, CHUNK, MAX_BODY_BYTES,
};
use super::super::http_chunked::{read_chunked_to_file, BodyFraming};
use super::super::object;
use super::{decode_base64_md5, eof, internal};

/// PUT /{bucket}/{key}: stream the (length-capped) body into the
/// staged tmp file with a running md5, then `object::commit` renames
/// it into place with its sidecar. Replies 200 + ETag.
pub(super) async fn put_object(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let content_type = req
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();
    if !valid_header_value(&content_type) {
        return error_reply(400, "InvalidArgument", "content-type must not contain control characters", resource);
    }
    if req.header("if-match").is_some() || req.header("if-none-match").is_some() {
        let existing_meta = object::head(&ctx.store, &req.bucket, key);
        if let Some(cond) =
            super::super::ops_ext::check_write_preconditions(req, existing_meta.as_ref(), resource)
        {
            return cond;
        }
    }
    let expected_md5 = match req.header("content-md5") {
        Some(raw) => match decode_base64_md5(raw) {
            Some(digest) => Some(digest),
            None => return error_reply(400, "InvalidDigest", "The Content-MD5 you specified was invalid.", resource),
        },
        None => None,
    };
    if let BodyFraming::Fixed(len) = framing {
        if len <= 256 * 1024 {
            let data = match read_body_to_vec(sock, leftover, len as usize).await {
                Ok(b) => b,
                Err(e) => {
                    return error_reply(
                        400,
                        "IncompleteBody",
                        &format!("request body read failed: {e}"),
                        resource,
                    );
                }
            };
            let digest: [u8; 16] = Md5::digest(&data).into();
            if let Some(want) = expected_md5 {
                if want != digest {
                    return error_reply(
                        400,
                        "BadDigest",
                        "The Content-MD5 you specified did not match what we received.",
                        resource,
                    );
                }
            }
            let etag = format!("\"{}\"", hex::encode(digest));
            if super::super::blob_pack::is_pack_eligible(data.len()) {
                return match super::super::blob_pack::put_async(
                    &ctx.store,
                    &req.bucket,
                    key,
                    &data,
                    &etag,
                    &content_type,
                )
                .await
                {
                    Ok(_) => Response {
                        status: 200,
                        content_type: "application/xml".into(),
                        headers: vec![("ETag".into(), etag)],
                        body: Body::Empty,
                    },
                    Err(e) => internal(&e, resource),
                };
            }
            let store = ctx.store.clone();
            let bucket = req.bucket.clone();
            let key_s = key.to_string();
            let etag_c = etag.clone();
            let ct_c = content_type;
            return match tokio::task::spawn_blocking(move || {
                object::put_bytes_fast(&store, &bucket, &key_s, &data, &etag_c, &ct_c)
            })
            .await
            {
                Ok(Ok(_)) => Response {
                    status: 200,
                    content_type: "application/xml".into(),
                    headers: vec![("ETag".into(), etag)],
                    body: Body::Empty,
                },
                Ok(Err(e)) => internal(&e, resource),
                Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
            };
        }
    }
    if let BodyFraming::Fixed(len) = framing {
        if super::super::blob_pack_stream::is_stream_pack_eligible(len) {
            return match super::super::blob_pack_stream::stream_put_large(
                &ctx.store,
                &req.bucket,
                key,
                len,
                expected_md5,
                &content_type,
                sock,
                leftover,
                super::super::http::BODY_TIMEOUT,
            )
            .await
            {
                super::super::blob_pack_stream::StreamPutOutcome::Ok(meta) => Response {
                    status: 200,
                    content_type: "application/xml".into(),
                    headers: vec![("ETag".into(), meta.etag)],
                    body: Body::Empty,
                },
                super::super::blob_pack_stream::StreamPutOutcome::BadDigest => error_reply(
                    400,
                    "BadDigest",
                    "The Content-MD5 you specified did not match what we received.",
                    resource,
                ),
                super::super::blob_pack_stream::StreamPutOutcome::Incomplete(e) => error_reply(
                    400,
                    "IncompleteBody",
                    &format!("request body read failed: {e}"),
                    resource,
                ),
                super::super::blob_pack_stream::StreamPutOutcome::Internal(e) => internal(&e, resource),
            };
        }
    }
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let key_s = key.to_string();
    let (tmp, final_path) = match tokio::task::spawn_blocking(move || object::stage_paths(&store, &bucket, &key_s)).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return internal(&e, resource),
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let (read_res, already_synced) = match framing {
        BodyFraming::Fixed(len) => (
            super::super::stream_io::stream_fixed_to_file(
                sock,
                leftover,
                len,
                &tmp,
                super::super::http::BODY_TIMEOUT,
            )
            .await,
            true,
        ),
        BodyFraming::Chunked => (
            read_chunked_to_file(sock, leftover, &tmp, MAX_BODY_BYTES)
                .await
                .map(|(etag, digest, _)| (etag, digest)),
            false,
        ),
    };
    match read_res {
        Ok((etag, digest)) => {
            if let Some(want) = expected_md5 {
                if want != digest {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return error_reply(400, "BadDigest", "The Content-MD5 you specified did not match what we received.", resource);
                }
            }
            let (dst_c, tmp_c, etag_c, ct_c) = (final_path, tmp.clone(), etag.clone(), content_type);
            let store_c = ctx.store.clone();
            let bucket_c = req.bucket.clone();
            let key_c = key.to_string();
            match tokio::task::spawn_blocking(move || {
                if already_synced {
                    object::commit_synced(&dst_c, &tmp_c, &etag_c, &ct_c)?;
                } else {
                    object::commit(&dst_c, &tmp_c, &etag_c, &ct_c)?;
                }
                super::super::blob_pack::delete_if_present(&store_c, &bucket_c, &key_c);
                super::super::meta_cache::refresh_from_dst(&store_c, &bucket_c, &key_c, &dst_c);
                Ok::<(), std::io::Error>(())
            })
            .await {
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
            error_reply(400, "IncompleteBody", &format!("request body read failed: {e}"), resource)
        }
    }
}

/// Drain `leftover`, then the socket, into `tmp` in CHUNK-sized reads
/// under BODY_TIMEOUT; returns the quoted-md5 etag.
#[allow(dead_code)]
pub(in super::super) async fn read_body_to_file(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: u64,
    tmp: &Path,
) -> std::io::Result<(String, [u8; 16])> {
    let mut file = tokio::fs::File::create(tmp).await?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; CHUNK];
    let mut written = 0u64;
    if !leftover.is_empty() {
        let take = std::cmp::min(len as usize, leftover.len());
        hasher.update(&leftover[..take]);
        file.write_all(&leftover[..take]).await?;
        written = take as u64;
        leftover.drain(..take);
    }
    while written < len {
        let want = std::cmp::min(CHUNK as u64, len - written) as usize;
        let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut buf[..want]))
            .await
            .map_err(|_| eof("body timed out"))??;
        if n == 0 {
            return Err(eof("peer closed mid-body"));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        written += n as u64;
    }
    drop(file);
    let digest: [u8; 16] = hasher.finalize().into();
    Ok((format!("\"{}\"", hex::encode(digest)), digest))
}

pub(in super::super) async fn read_body_to_vec(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    len: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    if !leftover.is_empty() {
        let take = std::cmp::min(len, leftover.len());
        out.extend_from_slice(&leftover[..take]);
        leftover.drain(..take);
    }
    if out.len() < len {
        let start = out.len();
        out.resize(len, 0);
        let mut filled = start;
        while filled < len {
            let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut out[filled..]))
                .await
                .map_err(|_| eof("body timed out"))??;
            if n == 0 {
                return Err(eof("peer closed mid-body"));
            }
            filled += n;
        }
    }
    Ok(out)
}

