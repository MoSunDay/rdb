//! Cluster-mode S3 backend powered by ORkv Meta Plane + Multi-Node Extent Store (`22-3`).
//!
//! - `<= 16 KiB` objects: stored inline in `ObjectManifest.inline_data` (zero data-plane RTT).
//! - `> 16 KiB` objects: streamed in `256 KiB` chunks (`<= 512 KiB/conn`) directly to 3-replica
//!   Extent Store (`RPO=0`), committing `ObjectManifest` atomically only after data lands.
//! - Read & list paths live in [`super::cluster_read`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use md5::{Digest, Md5};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::extent::meta_plane::{
    bucket_exists_fast, delete_bucket, delete_object_cas_async, get_bucket, get_object, list_buckets,
    list_objects_ordered, put_bucket, put_object_cas_async, ExtentMetaPlane,
};
use crate::extent::meta_schema::{ChunkRef, ObjectManifest, INLINE_MAX_BYTES};
use crate::extent::placement::{clear_hot_open_extent, route_or_allocate_open_extent, PlacementRegistry};
use crate::extent::repl_client::{replicated_append_framed_stream_chunk, replicated_sync, ReplicatedExtentCluster};
use crate::extent::repl_proto::BATCH_WIRE_PREFIX_LEN;
use crate::extent::segment_codec::{encode_chunk_header, CHUNK_HEADER_LEN, CHUNK_TRAILER_LEN};
use crate::extent::types::extent_crc32c;
use crate::extent::types::{ExtentError, DEFAULT_STREAM_CHUNK_BYTES};

use super::http::{
    error_reply, method_not_allowed, xml_reply, Body, Req, Response, BODY_TIMEOUT, MAX_BODY_BYTES,
};
use super::http_chunked::BodyFraming;
use super::cluster_ops_ext::{
    copy_object_cluster, delete_objects_cluster, manifest_to_meta, parse_content_md5_header,
    stream_chunked_to_cluster, verify_content_md5,
};
use super::ops_ext::check_write_preconditions;
use super::{cluster_read, object, xml};

/// Shared handle attaching ORkv Meta Plane + Multi-Node Extent Store to the S3 HTTP front.
pub struct S3ClusterBackend {
    pub meta: Arc<ExtentMetaPlane>,
    pub extent: Arc<ReplicatedExtentCluster>,
    pub placement: Arc<PlacementRegistry>,
    pub rf: usize,
    pub epoch: AtomicU64,
    pub meta_cache: DashMap<(String, String), (u64, ObjectManifest)>,
}

pub fn new_s3_cluster_backend(
    meta: Arc<ExtentMetaPlane>,
    extent: Arc<ReplicatedExtentCluster>,
    placement: Arc<PlacementRegistry>,
    rf: usize,
    epoch: u64,
) -> Arc<S3ClusterBackend> {
    Arc::new(S3ClusterBackend {
        meta,
        extent,
        placement,
        rf: rf.max(1),
        epoch: AtomicU64::new(epoch.max(1)),
        meta_cache: DashMap::new(),
    })
}

pub(crate) fn current_epoch(be: &S3ClusterBackend) -> u64 {
    be.epoch.load(Ordering::Acquire)
}

pub(crate) fn required_acks(rf: usize) -> usize {
    (rf / 2) + 1
}

fn empty_reply(status: u16) -> Response {
    Response { status, content_type: String::new(), headers: Vec::new(), body: Body::Empty }
}

pub(crate) fn map_ext_err(e: &ExtentError, resource: &str) -> Response {
    match e {
        ExtentError::NotFound(_) => error_reply(404, "NoSuchKey", &e.to_string(), resource),
        ExtentError::InvalidArg(_) => error_reply(400, "InvalidArgument", &e.to_string(), resource),
        ExtentError::StaleEpoch { .. } => error_reply(503, "SlowDown", &e.to_string(), resource),
        _ => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

/// Top-level cluster S3 HTTP dispatcher invoked by `s3::router::route`.
pub(crate) async fn route_cluster(
    be: &Arc<S3ClusterBackend>,
    req: Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    match req.key.as_deref() {
        None | Some("") => bucket_route_cluster(be, &req, sock, leftover, framing).await,
        Some(key) => object_route_cluster(be, &req, key, sock, leftover, framing).await,
    }
}

async fn bucket_route_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    let resource = format!("/{}", req.bucket);
    if req.bucket.is_empty() {
        if req.method == "GET" {
            return match list_buckets(&be.meta) {
                Ok(bs) => {
                    let names: Vec<String> = bs.into_iter().map(|b| b.name).collect();
                    xml_reply(200, xml::list_all_my_buckets(&names))
                }
                Err(e) => map_ext_err(&e, &resource),
            };
        }
        return method_not_allowed(&resource);
    }
    if !object::valid_bucket_name(&req.bucket) {
        return error_reply(400, "InvalidBucketName", "invalid bucket name", &resource);
    }
    match req.method.as_str() {
        "GET" => cluster_read::list_objects_cluster(be, req, &resource),
        "POST" if req.q("delete").is_some() => {
            delete_objects_cluster(be, req, sock, leftover, framing, &resource).await
        }
        "PUT" => match get_bucket(&be.meta, &req.bucket) {
            Ok(Some(_)) => error_reply(409, "BucketAlreadyOwnedByYou", "bucket already exists", &resource),
            Ok(None) => match put_bucket(&be.meta, &req.bucket) {
                Ok(_) => empty_reply(200),
                Err(e) => map_ext_err(&e, &resource),
            },
            Err(e) => map_ext_err(&e, &resource),
        },
        "HEAD" => match get_bucket(&be.meta, &req.bucket) {
            Ok(Some(_)) => empty_reply(200),
            Ok(None) => error_reply(404, "NoSuchBucket", "bucket does not exist", &resource),
            Err(e) => map_ext_err(&e, &resource),
        },
        "DELETE" => match get_bucket(&be.meta, &req.bucket) {
            Ok(None) => error_reply(404, "NoSuchBucket", "bucket does not exist", &resource),
            Ok(Some(_)) => match list_objects_ordered(&be.meta, &req.bucket, "", "", "", 1) {
                Ok(p) if !p.objects.is_empty() || !p.common_prefixes.is_empty() => {
                    error_reply(409, "BucketNotEmpty", "bucket is not empty", &resource)
                }
                Ok(_) => match delete_bucket(&be.meta, &req.bucket) {
                    Ok(()) => empty_reply(204),
                    Err(e) => map_ext_err(&e, &resource),
                },
                Err(e) => map_ext_err(&e, &resource),
            },
            Err(e) => map_ext_err(&e, &resource),
        },
        _ => method_not_allowed(&resource),
    }
}

async fn object_route_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    let resource = format!("/{}/{key}", req.bucket);
    if !object::valid_bucket_name(&req.bucket) {
        return error_reply(400, "InvalidBucketName", "invalid bucket name", &resource);
    }
    if !object::valid_key(key) {
        return error_reply(400, "InvalidArgument", "invalid object key", &resource);
    }
    match req.method.as_str() {
        "POST" if req.q("uploads").is_some() => {
            super::cluster_multipart::create_multipart(be, req, key, &resource)
        }
        "POST" if req.q("uploadId").is_some() => {
            super::cluster_multipart::complete_multipart(be, req, key, sock, leftover, framing, &resource).await
        }
        "PUT" if req.q("uploadId").is_some() && req.q("partNumber").is_some() => {
            super::cluster_multipart::upload_part(be, req, key, sock, leftover, framing, &resource).await
        }
        "DELETE" if req.q("uploadId").is_some() => {
            super::cluster_multipart::abort_multipart(be, req, key, &resource)
        }
        "GET" => cluster_read::get_object_cluster(be, req, key, false, &resource),
        "HEAD" => cluster_read::get_object_cluster(be, req, key, true, &resource),
        "PUT" if req.header("x-amz-copy-source").is_some() => {
            let src = req.header("x-amz-copy-source").unwrap_or_default();
            copy_object_cluster(be, req, key, src, &resource)
        }
        "PUT" => put_object_cluster(be, req, key, sock, leftover, framing, &resource).await,
        "DELETE" => {
            be.meta_cache.remove(&(req.bucket.clone(), key.to_string()));
            match delete_object_cas_async(&be.meta, &req.bucket, key, None).await {
                Ok(_) => empty_reply(204),
                Err(e) => map_ext_err(&e, &resource),
            }
        }
        _ => method_not_allowed(&resource),
    }
}

/// Read exactly `need` bytes directly into `dst` (zero intermediate 64 KiB copy).
pub(crate) async fn read_exact_into(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    dst: &mut Vec<u8>,
    need: usize,
    deadline: tokio::time::Instant,
) -> Result<(), std::io::Error> {
    dst.resize(need, 0);
    let mut filled = leftover.len().min(need);
    if filled > 0 {
        dst[..filled].copy_from_slice(&leftover[..filled]);
        leftover.drain(..filled);
    }
    while filled < need {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"));
        }
        let n = tokio::time::timeout(rem, sock.read(&mut dst[filled..need]))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"))??;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated body"));
        }
        filled += n;
    }
    Ok(())
}

/// Read exactly `need` bytes from `(leftover, sock)` with a hard deadline.
pub(crate) async fn read_exact_bounded(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    need: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, std::io::Error> {
    let mut buf = Vec::with_capacity(need);
    read_exact_into(sock, leftover, &mut buf, need, deadline).await?;
    Ok(buf)
}

const STREAM_FRAME_PREFIX: usize = BATCH_WIRE_PREFIX_LEN + CHUNK_HEADER_LEN;
const STREAM_FRAME_OVERHEAD: usize = STREAM_FRAME_PREFIX + CHUNK_TRAILER_LEN + 4;
/// Max payload per framed slot so each slot (including 88B framing) stays `<= 256 KiB`
/// and 2 double-buffered slots strictly satisfy `<= 512 KiB/conn`.
const STREAM_SLOT_PAYLOAD_MAX: usize = DEFAULT_STREAM_CHUNK_BYTES;

async fn read_framed_slot(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    slot: &mut Vec<u8>,
    hasher: &mut Md5,
    need: usize,
    epoch: u64,
    deadline: tokio::time::Instant,
) -> Result<(u32, u32), std::io::Error> {
    let pay_end = STREAM_FRAME_PREFIX + need;
    slot.resize(pay_end + CHUNK_TRAILER_LEN, 0);
    let mut filled = leftover.len().min(need);
    if filled > 0 {
        slot[STREAM_FRAME_PREFIX..STREAM_FRAME_PREFIX + filled].copy_from_slice(&leftover[..filled]);
        leftover.drain(..filled);
    }
    while filled < need {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"));
        }
        let n = tokio::time::timeout(rem, sock.read(&mut slot[STREAM_FRAME_PREFIX + filled..pay_end]))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"))??;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated body"));
        }
        filled += n;
    }
    let payload = &slot[STREAM_FRAME_PREFIX..pay_end];
    hasher.update(payload);
    let pcrc = extent_crc32c(payload);
    let chdr = encode_chunk_header(epoch, need as u32, pcrc);
    let hcrc = extent_crc32c(&chdr);
    slot[BATCH_WIRE_PREFIX_LEN..STREAM_FRAME_PREFIX].copy_from_slice(&chdr);
    slot[pay_end..pay_end + CHUNK_TRAILER_LEN].copy_from_slice(&hcrc.to_le_bytes());
    Ok((need as u32, pcrc))
}

async fn append_framed_slot(
    be: &Arc<S3ClusterBackend>,
    tag: &str,
    ext: &mut crate::extent::meta_schema::ExtentMeta,
    unsynced_prev: &mut Vec<(u64, Vec<crate::extent::types::ReplicaTarget>)>,
    slot: Vec<u8>,
    meta: (u32, u32, bool),
) -> (Result<ChunkRef, String>, Vec<u8>) {
    let (plen, pcrc, sync) = meta;
    let epoch = current_epoch(be);
    let req_acks = required_acks(be.rf);
    let (res, mut recycled) = replicated_append_framed_stream_chunk(
        &be.extent, ext.extent_id, epoch, slot, plen, pcrc, &ext.replicas, req_acks, sync,
    ).await;
    match res {
        Ok(sl) => (
            Ok(ChunkRef {
                extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c,
                replicas: ext.replicas.clone(),
            }),
            recycled,
        ),
        Err(ExtentError::Sealed(_)) => {
            // Re-frame on a fresh open segment: `recycled` has 4B wire crc appended if present,
            // or may be empty if prepare failed before commit; fall back cleanly via copy.
            if !unsynced_prev.iter().any(|(id, _)| *id == ext.extent_id) {
                unsynced_prev.push((ext.extent_id, ext.replicas.clone()));
            }
            clear_hot_open_extent(&be.placement, tag);
            match route_or_allocate_open_extent(
                &be.meta, &be.placement, tag, be.rf, be.extent.local_node_id, epoch,
                be.extent.cfg.segment_max_bytes,
            ) {
                Ok(new_ext) => { *ext = new_ext; }
                Err(e) => return (Err(e.to_string()), recycled),
            }
            let framed_len = STREAM_FRAME_PREFIX + plen as usize + CHUNK_TRAILER_LEN;
            if recycled.len() >= framed_len {
                recycled.truncate(framed_len);
                let (r2, rec2) = replicated_append_framed_stream_chunk(
                    &be.extent, ext.extent_id, epoch, recycled, plen, pcrc, &ext.replicas, req_acks, sync,
                ).await;
                match r2 {
                    Ok(sl) => (
                        Ok(ChunkRef {
                            extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c,
                            replicas: ext.replicas.clone(),
                        }),
                        rec2,
                    ),
                    Err(e) => (Err(e.to_string()), rec2),
                }
            } else {
                (Err("segment sealed during stream write".into()), recycled)
            }
        }
        Err(e) => (Err(e.to_string()), recycled),
    }
}

/// Zero-copy 2-slot bounded double-buffered streaming pipeline (`<= 512 KiB/conn`, `24-2`, `RPO=0`):
/// reads socket chunks directly into reusable pre-framed `RDBEXT1` slots (`<= 256 KiB` each),
/// overlapping socket read of chunk `i+1` with 3-replica `OP_APPEND_BATCH_AT` of chunk `i`,
/// and issuing ONE coalesced `fdatasync` across all replicas on the final chunk.
pub(crate) async fn stream_body_to_extents(
    be: &Arc<S3ClusterBackend>,
    tag: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    total_len: u64,
    deadline: tokio::time::Instant,
) -> Result<(Vec<ChunkRef>, [u8; 16]), String> {
    let mut hasher = Md5::new();
    let step = STREAM_SLOT_PAYLOAD_MAX as u64;
    if total_len == 0 {
        return Ok((Vec::new(), hasher.finalize().into()));
    }
    let epoch = current_epoch(be);
    let req_acks = required_acks(be.rf);
    let mut ext = route_or_allocate_open_extent(
        &be.meta, &be.placement, tag, be.rf, be.extent.local_node_id, epoch,
        be.extent.cfg.segment_max_bytes,
    ).map_err(|e| e.to_string())?;
    let slot_cap = (total_len as usize).min(STREAM_SLOT_PAYLOAD_MAX) + STREAM_FRAME_OVERHEAD;
    let mut cur_slot = Vec::with_capacity(slot_cap);
    let mut nxt_slot = Vec::with_capacity(if total_len > step { slot_cap } else { 0 });
    let mut chunks = Vec::with_capacity(total_len.div_ceil(step) as usize);
    let mut unsynced_prev: Vec<(u64, Vec<crate::extent::types::ReplicaTarget>)> = Vec::new();

    let first_take = total_len.min(step) as usize;
    let mut cur_meta = read_framed_slot(sock, leftover, &mut cur_slot, &mut hasher, first_take, epoch, deadline)
        .await
        .map_err(|e| e.to_string())?;
    let mut remaining = total_len - first_take as u64;

    while remaining > 0 {
        let next_take = remaining.min(step) as usize;
        let send_buf = std::mem::take(&mut cur_slot);
        let ((rep_res, recycled), read_res) = tokio::join!(
            append_framed_slot(be, tag, &mut ext, &mut unsynced_prev, send_buf, (cur_meta.0, cur_meta.1, false)),
            read_framed_slot(sock, leftover, &mut nxt_slot, &mut hasher, next_take, epoch, deadline),
        );
        chunks.push(rep_res?);
        let next_meta = read_res.map_err(|e| e.to_string())?;
        remaining -= next_take as u64;
        cur_slot = nxt_slot;
        nxt_slot = recycled;
        cur_meta = next_meta;
    }

    let (last_res, _) = append_framed_slot(
        be, tag, &mut ext, &mut unsynced_prev, cur_slot, (cur_meta.0, cur_meta.1, true),
    ).await;
    chunks.push(last_res?);
    for (eid, reps) in unsynced_prev {
        if eid != ext.extent_id {
            replicated_sync(&be.extent, eid, epoch, &reps, req_acks)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok((chunks, hasher.finalize().into()))
}

async fn put_object_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    match bucket_exists_fast(&be.meta, &req.bucket) {
        Ok(true) => {}
        Ok(false) => return error_reply(404, "NoSuchBucket", "bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    let expected_md5 = match parse_content_md5_header(req, resource) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if req.header("if-match").is_some() || req.header("if-none-match").is_some() {
        let existing = get_object(&be.meta, &req.bucket, key).ok().flatten().map(|m| manifest_to_meta(&m));
        if let Some(cond) = check_write_preconditions(req, existing.as_ref(), resource) {
            return cond;
        }
    }
    let ct = req.header("content-type").unwrap_or("application/octet-stream").to_string();
    let tag = format!("s3:{}", req.bucket);
    let (inline_data, chunks, digest, len) = match framing {
        BodyFraming::Fixed(len) => {
            if len > MAX_BODY_BYTES {
                return error_reply(400, "EntityTooLarge", "object exceeds max body cap", resource);
            }
            let deadline = tokio::time::Instant::now() + BODY_TIMEOUT;
            if len <= INLINE_MAX_BYTES as u64 {
                let data = match read_exact_bounded(sock, leftover, len as usize, deadline).await {
                    Ok(d) => d,
                    Err(e) => return error_reply(400, "IncompleteBody", &e.to_string(), resource),
                };
                let d: [u8; 16] = Md5::digest(&data).into();
                (Some(data), Vec::new(), d, len)
            } else {
                match stream_body_to_extents(be, &tag, sock, leftover, len, deadline).await {
                    Ok((chs, d)) => (None, chs, d, len),
                    Err(e) => return error_reply(500, "InternalError", &e, resource),
                }
            }
        }
        BodyFraming::Chunked => {
            match stream_chunked_to_cluster(be, &tag, sock, leftover, MAX_BODY_BYTES, true).await {
                Ok(v) => v,
                Err((st, code, msg)) => return error_reply(st, code, &msg, resource),
            }
        }
    };
    if let Err(resp) = verify_content_md5(be, expected_md5, digest, &chunks, resource) {
        return resp;
    }
    let etag = format!("\"{}\"", hex::encode(digest));
    let manifest = ObjectManifest {
        key: key.to_string(), size: len, etag: etag.clone(), content_type: ct,
        version_id: 0, last_modified_ms: 0, inline_data, chunks,
    };
    match put_object_cas_async(&be.meta, &req.bucket, manifest.clone(), None).await {
        Ok(ver) => {
            let mut cached = manifest;
            cached.version_id = ver;
            be.meta_cache.insert((req.bucket.clone(), key.to_string()), (current_epoch(be), cached));
            Response {
                status: 200, content_type: "application/xml".into(),
                headers: vec![("ETag".into(), etag)], body: Body::Empty,
            }
        }
        Err(e) => map_ext_err(&e, resource),
    }
}
