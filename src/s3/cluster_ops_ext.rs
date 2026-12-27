//! Extended cluster S3 operations (`23-2`):
//! - RFC 7230 `Transfer-Encoding: chunked` bounded streaming (`<= 512 KiB/conn`)
//! - `Content-MD5` verification (`InvalidDigest` / `BadDigest` + dead-byte cleanup)
//! - Zero-copy `CopyObject` (`x-amz-copy-source`, atomic `ChunkRef` sharing & `refcount++`)
//! - Batch `DeleteObjects` (`POST /{bucket}?delete`)

use std::sync::Arc;

use md5::{Digest, Md5};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::extent::meta_plane::{
    delete_object_cas_async, get_bucket, get_object, mark_orphan_chunks_dead, now_ms, put_object_cas,
};
use crate::extent::meta_schema::{ChunkRef, ObjectManifest, INLINE_MAX_BYTES};
use crate::extent::placement::route_or_allocate_open_extent;
use crate::extent::repl_client::replicated_append;
use crate::extent::types::DEFAULT_STREAM_CHUNK_BYTES;

use super::cluster_backend::{
    current_epoch, map_ext_err, read_exact_bounded, required_acks, S3ClusterBackend,
};
use super::http::{error_reply, valid_header_value, xml_reply, Req, Response, BODY_TIMEOUT};
use super::http_chunked::{
    consume_crlf, drain_trailers, parse_chunk_size, read_chunked_bytes, read_crlf_line,
    BodyFraming,
};
use super::object::{self, ObjectMeta};
use super::ops_ext::{check_write_preconditions, parse_copy_source, parse_delete_objects_xml};
use super::router::{decode_base64_md5, etag_matches};
use super::xml;

const MAX_DELETE_BODY: usize = 4 * 1024 * 1024;
const NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const XML_DECL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

pub(crate) fn manifest_to_meta(m: &ObjectManifest) -> ObjectMeta {
    ObjectMeta {
        key: m.key.clone(),
        size: m.size,
        etag: m.etag.clone(),
        last_modified_ms: m.last_modified_ms as i64,
        content_type: m.content_type.clone(),
    }
}

pub(crate) fn parse_content_md5_header(
    req: &Req,
    resource: &str,
) -> Result<Option<[u8; 16]>, Response> {
    let Some(raw) = req.header("content-md5") else {
        return Ok(None);
    };
    match decode_base64_md5(raw) {
        Some(bytes) => Ok(Some(bytes)),
        None => Err(error_reply(
            400,
            "InvalidDigest",
            "The Content-MD5 you specified was invalid",
            resource,
        )),
    }
}

pub(crate) fn verify_content_md5(
    be: &S3ClusterBackend,
    expected: Option<[u8; 16]>,
    actual: [u8; 16],
    chunks: &[ChunkRef],
    resource: &str,
) -> Result<(), Response> {
    if let Some(want) = expected {
        if want != actual {
            let _ = mark_orphan_chunks_dead(&be.meta, chunks);
            return Err(error_reply(
                400,
                "BadDigest",
                "The Content-MD5 you specified did not match what we received",
                resource,
            ));
        }
    }
    Ok(())
}

async fn flush_chunk_to_extent(
    be: &Arc<S3ClusterBackend>,
    tag: &str,
    buf: &[u8],
    chunks: &mut Vec<ChunkRef>,
) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    let epoch = current_epoch(be);
    let req_acks = required_acks(be.rf);
    let ext = route_or_allocate_open_extent(
        &be.meta,
        &be.placement,
        tag,
        be.rf,
        be.extent.local_node_id,
        epoch,
        be.extent.cfg.segment_max_bytes,
    )
    .map_err(|e| e.to_string())?;
    let sl = replicated_append(&be.extent, ext.extent_id, epoch, buf, &ext.replicas, req_acks)
        .await
        .map_err(|e| e.to_string())?;
    chunks.push(ChunkRef {
        extent_id: sl.extent_id,
        offset: sl.offset,
        len: sl.len,
        crc32c: sl.crc32c,
        replicas: ext.replicas,
    });
    Ok(())
}

/// Stream an RFC 7230 `Transfer-Encoding: chunked` request body directly to Inline (`<= 16 KiB`)
/// or 3-replica Extent Store (`256 KiB` chunks, peak buffer `<= 512 KiB/conn`).
pub(crate) async fn stream_chunked_to_cluster(
    be: &Arc<S3ClusterBackend>,
    tag: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    max_bytes: u64,
    allow_inline: bool,
) -> Result<(Option<Vec<u8>>, Vec<ChunkRef>, [u8; 16], u64), (u16, &'static str, String)> {
    let mut hasher = Md5::new();
    let mut staging = Vec::with_capacity(INLINE_MAX_BYTES.min(DEFAULT_STREAM_CHUNK_BYTES));
    let mut chunks = Vec::new();
    let mut spilled = !allow_inline;
    let mut total = 0u64;
    let mut tmp = [0u8; 65_536];

    loop {
        let line = read_crlf_line(sock, leftover)
            .await
            .map_err(|e| (400, "IncompleteBody", e.to_string()))?;
        let chunk_len =
            parse_chunk_size(&line).map_err(|e| (400, "IncompleteBody", e.to_string()))?;
        if chunk_len == 0 {
            drain_trailers(sock, leftover)
                .await
                .map_err(|e| (400, "IncompleteBody", e.to_string()))?;
            break;
        }
        total = total
            .checked_add(chunk_len)
            .ok_or_else(|| (400, "EntityTooLarge", "chunked body overflow".to_string()))?;
        if total > max_bytes {
            let _ = mark_orphan_chunks_dead(&be.meta, &chunks);
            return Err((400, "EntityTooLarge", "chunked body exceeds max limit".into()));
        }
        let mut rem = chunk_len;
        while rem > 0 {
            let got_slice: &[u8] = if !leftover.is_empty() {
                let take = (rem as usize).min(leftover.len());
                tmp[..take].copy_from_slice(&leftover[..take]);
                leftover.drain(..take);
                &tmp[..take]
            } else {
                let want = (rem as usize).min(tmp.len());
                let n = tokio::time::timeout(BODY_TIMEOUT, sock.read(&mut tmp[..want]))
                    .await
                    .map_err(|_| (408, "RequestTimeout", "chunked read timeout".to_string()))?
                    .map_err(|e| (400, "IncompleteBody", e.to_string()))?;
                if n == 0 {
                    let _ = mark_orphan_chunks_dead(&be.meta, &chunks);
                    return Err((400, "IncompleteBody", "peer closed mid-chunk".into()));
                }
                &tmp[..n]
            };
            hasher.update(got_slice);
            staging.extend_from_slice(got_slice);
            rem -= got_slice.len() as u64;
            if !spilled && staging.len() > INLINE_MAX_BYTES {
                spilled = true;
            }
            if spilled && staging.len() >= DEFAULT_STREAM_CHUNK_BYTES {
                let flush_res = flush_chunk_to_extent(be, tag, &staging, &mut chunks).await;
                staging.clear();
                if let Err(e) = flush_res {
                    let _ = mark_orphan_chunks_dead(&be.meta, &chunks);
                    return Err((500, "InternalError", e));
                }
            }
        }
        consume_crlf(sock, leftover)
            .await
            .map_err(|e| (400, "IncompleteBody", e.to_string()))?;
    }

    let digest: [u8; 16] = hasher.finalize().into();
    if spilled {
        if !staging.is_empty() {
            if let Err(e) = flush_chunk_to_extent(be, tag, &staging, &mut chunks).await {
                let _ = mark_orphan_chunks_dead(&be.meta, &chunks);
                return Err((500, "InternalError", e));
            }
        }
        Ok((None, chunks, digest, total))
    } else {
        Ok((Some(staging), Vec::new(), digest, total))
    }
}

/// Zero-copy `CopyObject`: clones `ObjectManifest` `ChunkRef`s (or inline bytes) and commits
/// atomically in ORkv Meta Plane (`refcount` incremented on shared extents, 0 bytes copied!).
pub(crate) fn copy_object_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    dest_key: &str,
    raw_source: &str,
    resource: &str,
) -> Response {
    let Some((src_bucket, src_key)) = parse_copy_source(raw_source) else {
        return error_reply(400, "InvalidArgument", "invalid x-amz-copy-source", resource);
    };
    let directive_replace = match req.header("x-amz-metadata-directive") {
        None => false,
        Some(v) if v.eq_ignore_ascii_case("COPY") => false,
        Some(v) if v.eq_ignore_ascii_case("REPLACE") => true,
        Some(_) => return error_reply(400, "InvalidArgument", "invalid metadata directive", resource),
    };
    if src_bucket == req.bucket && src_key == dest_key && !directive_replace {
        return error_reply(400, "InvalidRequest", "illegal self-copy without REPLACE", resource);
    }
    let req_ct = req.header("content-type").unwrap_or("application/octet-stream").to_string();
    if directive_replace && !valid_header_value(&req_ct) {
        return error_reply(400, "InvalidArgument", "invalid content-type", resource);
    }
    match get_bucket(&be.meta, &src_bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "source bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    match get_bucket(&be.meta, &req.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "destination bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    let src = match get_object(&be.meta, &src_bucket, &src_key) {
        Ok(Some(m)) => m,
        Ok(None) => return error_reply(404, "NoSuchKey", "source key does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    };
    if let Some(im) = req.header("x-amz-copy-source-if-match") {
        if !etag_matches(im, &src.etag) {
            return error_reply(412, "PreconditionFailed", "copy source If-Match failed", resource);
        }
    }
    if let Some(inm) = req.header("x-amz-copy-source-if-none-match") {
        if etag_matches(inm, &src.etag) {
            return error_reply(412, "PreconditionFailed", "copy source If-None-Match failed", resource);
        }
    }
    let dest_existing = get_object(&be.meta, &req.bucket, dest_key).ok().flatten().map(|m| manifest_to_meta(&m));
    if let Some(cond) = check_write_preconditions(req, dest_existing.as_ref(), resource) {
        return cond;
    }

    let ts = now_ms();
    let dst_manifest = ObjectManifest {
        key: dest_key.to_string(),
        size: src.size,
        etag: src.etag.clone(),
        content_type: if directive_replace { req_ct } else { src.content_type },
        version_id: 0,
        last_modified_ms: ts,
        inline_data: src.inline_data,
        chunks: src.chunks,
    };
    match put_object_cas(&be.meta, &req.bucket, dst_manifest.clone(), None) {
        Ok(ver) => {
            let mut cached = dst_manifest;
            cached.version_id = ver;
            be.meta_cache.insert((req.bucket.clone(), dest_key.to_string()), (current_epoch(be), cached));
            let body = format!(
                "{XML_DECL}<CopyObjectResult xmlns=\"{NS}\"><LastModified>{}</LastModified><ETag>{}</ETag></CopyObjectResult>",
                super::iso8601_millis(ts as i64),
                xml::escape(&src.etag),
            );
            xml_reply(200, body)
        }
        Err(e) => map_ext_err(&e, resource),
    }
}

/// Batch `POST /{bucket}?delete` (`DeleteObjects`) over ORkv Meta Plane + Extent GC ledger.
pub(crate) async fn delete_objects_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    match get_bucket(&be.meta, &req.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    let raw = match framing {
        BodyFraming::Fixed(len) => {
            if len as usize > MAX_DELETE_BODY {
                return error_reply(413, "EntityTooLarge", "delete body too large", resource);
            }
            let dl = tokio::time::Instant::now() + BODY_TIMEOUT;
            match read_exact_bounded(sock, leftover, len as usize, dl).await {
                Ok(b) => b,
                Err(e) => return error_reply(400, "IncompleteBody", &e.to_string(), resource),
            }
        }
        BodyFraming::Chunked => match read_chunked_bytes(sock, leftover, MAX_DELETE_BODY as u64).await {
            Ok(b) => b,
            Err(e) => return error_reply(400, "IncompleteBody", &e.to_string(), resource),
        },
    };
    let Ok(xml_str) = std::str::from_utf8(&raw) else {
        return error_reply(400, "MalformedXML", "delete XML must be UTF-8", resource);
    };
    let Some((quiet, keys)) = parse_delete_objects_xml(xml_str) else {
        return error_reply(400, "MalformedXML", "malformed DeleteObjects XML", resource);
    };
    let mut out = format!("{XML_DECL}<DeleteResult xmlns=\"{NS}\">");
    for key in keys {
        if !object::valid_key(&key) {
            out.push_str(&format!(
                "<Error><Key>{}</Key><Code>InvalidArgument</Code><Message>invalid key</Message></Error>",
                xml::escape(&key)
            ));
            continue;
        }
        be.meta_cache.remove(&(req.bucket.clone(), key.clone()));
        match delete_object_cas_async(&be.meta, &req.bucket, &key, None).await {
            Ok(_) => {
                if !quiet {
                    out.push_str(&format!("<Deleted><Key>{}</Key></Deleted>", xml::escape(&key)));
                }
            }
            Err(e) => {
                out.push_str(&format!(
                    "<Error><Key>{}</Key><Code>InternalError</Code><Message>{}</Message></Error>",
                    xml::escape(&key),
                    xml::escape(&e.to_string())
                ));
            }
        }
    }
    out.push_str("</DeleteResult>");
    xml_reply(200, out)
}
