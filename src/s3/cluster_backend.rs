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
    delete_bucket, delete_object_cas, get_bucket, get_object, list_buckets, list_objects_ordered,
    put_bucket, put_object_cas, ExtentMetaPlane,
};
use crate::extent::meta_schema::{ChunkRef, ObjectManifest, INLINE_MAX_BYTES};
use crate::extent::placement::{route_or_allocate_open_extent, PlacementRegistry};
use crate::extent::repl_client::{replicated_append, ReplicatedExtentCluster};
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
            match delete_object_cas(&be.meta, &req.bucket, key, None) {
                Ok(_) => empty_reply(204),
                Err(e) => map_ext_err(&e, &resource),
            }
        }
        _ => method_not_allowed(&resource),
    }
}

/// Read exactly `need` bytes from `(leftover, sock)` into `dst` with a hard deadline.
pub(crate) async fn read_exact_bounded(
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    need: usize,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, std::io::Error> {
    let mut buf = Vec::with_capacity(need);
    let take_l = leftover.len().min(need);
    if take_l > 0 {
        buf.extend_from_slice(&leftover[..take_l]);
        leftover.drain(..take_l);
    }
    while buf.len() < need {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"));
        }
        let mut tmp = [0u8; 65_536];
        let want = (need - buf.len()).min(tmp.len());
        let n = tokio::time::timeout(rem, sock.read(&mut tmp[..want]))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"))??;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated body"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(buf)
}

/// Stream a fixed-length body directly to 3-replica Extent Store in `256 KiB` chunks (`<= 512 KiB/conn`).
pub(crate) async fn stream_body_to_extents(
    be: &Arc<S3ClusterBackend>,
    tag: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    total_len: u64,
    deadline: tokio::time::Instant,
) -> Result<(Vec<ChunkRef>, [u8; 16]), String> {
    let mut hasher = Md5::new();
    let mut chunks = Vec::new();
    let mut remaining = total_len;
    let step = DEFAULT_STREAM_CHUNK_BYTES as u64;
    let epoch = current_epoch(be);
    let req_acks = required_acks(be.rf);
    while remaining > 0 {
        let take = remaining.min(step) as usize;
        let part = read_exact_bounded(sock, leftover, take, deadline)
            .await
            .map_err(|e| e.to_string())?;
        hasher.update(&part);
        let ext = route_or_allocate_open_extent(
            &be.meta, &be.placement, tag, be.rf, be.extent.local_node_id, epoch,
            be.extent.cfg.segment_max_bytes,
        ).map_err(|e| e.to_string())?;
        let sl = replicated_append(&be.extent, ext.extent_id, epoch, &part, &ext.replicas, req_acks)
            .await
            .map_err(|e| e.to_string())?;
        chunks.push(ChunkRef {
            extent_id: sl.extent_id, offset: sl.offset, len: sl.len, crc32c: sl.crc32c,
            replicas: ext.replicas,
        });
        remaining -= take as u64;
    }
    let digest: [u8; 16] = hasher.finalize().into();
    Ok((chunks, digest))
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
    match get_bucket(&be.meta, &req.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    let expected_md5 = match parse_content_md5_header(req, resource) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let existing = get_object(&be.meta, &req.bucket, key).ok().flatten().map(|m| manifest_to_meta(&m));
    if let Some(cond) = check_write_preconditions(req, existing.as_ref(), resource) {
        return cond;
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
    match put_object_cas(&be.meta, &req.bucket, manifest.clone(), None) {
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
