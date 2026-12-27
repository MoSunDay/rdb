//! Cluster-mode S3 Multipart upload over ORkv Meta Plane + Multi-Node Extent Store (`22-3`).
//!
//! - `CreateMultipartUpload`: registers `MultipartSessionMeta` in ORkv Meta Plane.
//! - `UploadPart`: streams `256 KiB` chunks (`<= 512 KiB/conn`) directly to 3-replica Extent Store.
//! - `CompleteMultipartUpload`: **zero data-plane copy** — concatenates ordered `ChunkRef`s from
//!   uploaded parts directly into `ObjectManifest` + composite `<md5>-<n>` ETag in ORkv Meta Plane.
//! - `AbortMultipartUpload`: drops session & part metadata cleanly.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use md5::{Digest, Md5};
use tokio::net::TcpStream;

use crate::extent::meta_plane::{
    complete_multipart_commit_async, delete_mp_session, get_bucket, get_mp_session, list_mp_parts,
    mark_orphan_chunks_dead, put_mp_part_async, put_mp_session,
};
use crate::extent::meta_schema::{
    ChunkRef, MultipartPartMeta, MultipartSessionMeta, ObjectManifest,
};

use super::cluster_backend::{
    current_epoch, read_exact_bounded, stream_body_to_extents, S3ClusterBackend,
};
use super::http::{error_reply, xml_reply, Body, Req, Response, BODY_TIMEOUT, MAX_BODY_BYTES};
use super::cluster_ops_ext::{
    parse_content_md5_header, stream_chunked_to_cluster, verify_content_md5,
};
use super::http_chunked::{read_chunked_bytes, BodyFraming};
use super::multipart_xml;

static MP_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn create_multipart(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    resource: &str,
) -> Response {
    match get_bucket(&be.meta, &req.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "bucket does not exist", resource),
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    }
    let seq = MP_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let upload_id = format!("cmp-{:016x}-{seq:06x}", now_ms());
    let ct = req.header("content-type").unwrap_or("application/octet-stream").to_string();
    let sess = MultipartSessionMeta {
        bucket: req.bucket.clone(),
        key: key.to_string(),
        upload_id: upload_id.clone(),
        content_type: ct,
        created_ms: now_ms(),
    };
    if let Err(e) = put_mp_session(&be.meta, &sess) {
        return error_reply(500, "InternalError", &e.to_string(), resource);
    }
    xml_reply(200, multipart_xml::initiate_result(&req.bucket, key, &upload_id))
}

pub(crate) async fn upload_part(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let Some(upload_id) = req.q("uploadId") else {
        return error_reply(400, "InvalidArgument", "missing uploadId", resource);
    };
    let Some(part_no) = req.q("partNumber").and_then(|s| s.parse::<u32>().ok()).filter(|&n| (1..=10_000).contains(&n)) else {
        return error_reply(400, "InvalidArgument", "partNumber must be 1..=10000", resource);
    };
    match get_mp_session(&be.meta, &req.bucket, upload_id) {
        Ok(Some(s)) if s.key == key => {}
        Ok(_) => return error_reply(404, "NoSuchUpload", "multipart upload not found", resource),
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    }
    let expected_md5 = match parse_content_md5_header(req, resource) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let tag = format!("s3:{}", req.bucket);
    let (chunks, digest, len) = match framing {
        BodyFraming::Fixed(len) => {
            if len == 0 || len > MAX_BODY_BYTES {
                return error_reply(400, "EntityTooLarge", "invalid part size", resource);
            }
            let deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
            match stream_body_to_extents(be, &tag, sock, leftover, len, deadline).await {
                Ok((c, d)) => (c, d, len),
                Err(e) => return error_reply(500, "InternalError", &e, resource),
            }
        }
        BodyFraming::Chunked => {
            match stream_chunked_to_cluster(be, &tag, sock, leftover, MAX_BODY_BYTES, false).await {
                Ok((_, c, d, total)) if total > 0 => (c, d, total),
                Ok(_) => return error_reply(400, "EntityTooSmall", "empty multipart part", resource),
                Err((st, code, msg)) => return error_reply(st, code, &msg, resource),
            }
        }
    };
    if let Err(resp) = verify_content_md5(be, expected_md5, digest, &chunks, resource) {
        return resp;
    }
    let Some((first, rest)) = chunks.split_first() else {
        return error_reply(400, "EntityTooSmall", "empty multipart part", resource);
    };
    let etag = format!("\"{}\"", hex::encode(digest));
    let meta = MultipartPartMeta {
        part_number: part_no,
        etag: etag.clone(),
        size: len,
        chunk: first.clone(),
        extra_chunks: rest.to_vec(),
    };
    if let Err(e) = put_mp_part_async(&be.meta, &req.bucket, upload_id, meta).await {
        return error_reply(500, "InternalError", &e.to_string(), resource);
    }
    Response {
        status: 200,
        content_type: "application/xml".into(),
        headers: vec![("ETag".into(), etag)],
        body: Body::Empty,
    }
}

pub(crate) async fn complete_multipart(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let Some(upload_id) = req.q("uploadId") else {
        return error_reply(400, "InvalidArgument", "missing uploadId", resource);
    };
    let sess = match get_mp_session(&be.meta, &req.bucket, upload_id) {
        Ok(Some(s)) if s.key == key => s,
        Ok(_) => return error_reply(404, "NoSuchUpload", "multipart upload not found", resource),
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let body = match framing {
        BodyFraming::Fixed(len) => {
            if len > 4 * 1024 * 1024 {
                return error_reply(400, "MalformedXML", "complete XML too large", resource);
            }
            let deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
            match read_exact_bounded(sock, leftover, len as usize, deadline).await {
                Ok(b) => b,
                Err(e) => return error_reply(400, "IncompleteBody", &e.to_string(), resource),
            }
        }
        BodyFraming::Chunked => match read_chunked_bytes(sock, leftover, 4 * 1024 * 1024).await {
            Ok(b) => b,
            Err(e) => return error_reply(400, "IncompleteBody", &e.to_string(), resource),
        },
    };
    let req_parts = match multipart_xml::parse_complete_xml(&body) {
        Ok(p) if !p.is_empty() => p,
        _ => return error_reply(400, "MalformedXML", "invalid CompleteMultipartUpload XML", resource),
    };
    let stored = match list_mp_parts(&be.meta, &req.bucket, upload_id) {
        Ok(p) => p,
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let by_num: HashMap<u32, MultipartPartMeta> =
        stored.into_iter().map(|p| (p.part_number, p)).collect();

    // Zero data-plane copy: splice ordered ChunkRefs directly into final ObjectManifest!
    let mut all_chunks: Vec<ChunkRef> = Vec::new();
    let mut md5_concat = Vec::with_capacity(req_parts.len() * 16);
    let mut total_size = 0u64;
    let mut prev_no = 0u32;
    for cp in &req_parts {
        if cp.part_number <= prev_no {
            return error_reply(400, "InvalidPartOrder", "parts not in ascending order", resource);
        }
        prev_no = cp.part_number;
        let Some(sp) = by_num.get(&cp.part_number) else {
            return error_reply(400, "InvalidPart", "specified part not found", resource);
        };
        let want_hex = sp.etag.trim().trim_matches('"');
        if want_hex != cp.etag.trim().trim_matches('"') {
            return error_reply(400, "InvalidPart", "part ETag mismatch", resource);
        }
        let Ok(raw_md5) = hex::decode(want_hex) else {
            return error_reply(500, "InternalError", "corrupt stored part md5", resource);
        };
        md5_concat.extend_from_slice(&raw_md5);
        total_size = total_size.saturating_add(sp.size);
        all_chunks.push(sp.chunk.clone());
        all_chunks.extend(sp.extra_chunks.iter().cloned());
    }
    let composite_etag = format!("\"{}-{}\"", hex::encode(Md5::digest(&md5_concat)), req_parts.len());
    let manifest = ObjectManifest {
        key: key.to_string(),
        size: total_size,
        etag: composite_etag.clone(),
        content_type: sess.content_type,
        version_id: 0,
        last_modified_ms: now_ms(),
        inline_data: None,
        chunks: all_chunks,
    };
    let pnos: Vec<u32> = by_num.keys().copied().collect();
    let ver = match complete_multipart_commit_async(&be.meta, &req.bucket, upload_id, manifest.clone(), pnos).await {
        Ok(v) => v,
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let mut cached = manifest;
    cached.version_id = ver;
    be.meta_cache.insert((req.bucket.clone(), key.to_string()), (current_epoch(be), cached));
    xml_reply(200, multipart_xml::complete_result(resource, &req.bucket, key, &composite_etag))
}

pub(crate) fn abort_multipart(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    resource: &str,
) -> Response {
    let Some(upload_id) = req.q("uploadId") else {
        return error_reply(400, "InvalidArgument", "missing uploadId", resource);
    };
    match get_mp_session(&be.meta, &req.bucket, upload_id) {
        Ok(Some(s)) if s.key == key => {
            if let Ok(parts) = list_mp_parts(&be.meta, &req.bucket, upload_id) {
                let mut dead = Vec::new();
                for p in parts {
                    dead.push(p.chunk);
                    dead.extend(p.extra_chunks);
                }
                let _ = mark_orphan_chunks_dead(&be.meta, &dead);
            }
            let _ = delete_mp_session(&be.meta, &req.bucket, upload_id);
            Response { status: 204, content_type: String::new(), headers: Vec::new(), body: Body::Empty }
        }
        Ok(_) => error_reply(404, "NoSuchUpload", "multipart upload not found", resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}
