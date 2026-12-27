//! Cluster S3 read path: ORkv ordered `ListObjectsV2`, Inline fast GET, and `256 KiB` Extent Range GET (`22-3`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use crate::extent::meta_plane::{get_bucket, get_object, list_objects_ordered, ExtentMetaPlane};
use crate::extent::meta_schema::{ChunkRef, ObjectManifest};
use crate::extent::read_router::smart_read_stream;
use crate::extent::repl_client::ReplicatedExtentCluster;

use super::cluster_backend::{current_epoch, map_ext_err, S3ClusterBackend};
use super::http::{error_reply, xml_reply, Body, Req, Response};
use super::object::ObjectMeta;
use super::router::etag_matches;
use super::{http_date, parse_range, xml, Range};

fn manifest_to_obj_meta(m: &ObjectManifest) -> ObjectMeta {
    ObjectMeta {
        key: m.key.clone(),
        size: m.size,
        etag: m.etag.clone(),
        last_modified_ms: m.last_modified_ms as i64,
        content_type: m.content_type.clone(),
    }
}

/// Cluster-wide `O(log N + K)` `ListObjectsV2` / v1 list directly over ORkv Meta Plane.
pub(crate) fn list_objects_cluster(be: &Arc<S3ClusterBackend>, req: &Req, resource: &str) -> Response {
    match get_bucket(&be.meta, &req.bucket) {
        Ok(Some(_)) => {}
        Ok(None) => return error_reply(404, "NoSuchBucket", "bucket does not exist", resource),
        Err(e) => return map_ext_err(&e, resource),
    }
    let v1 = req.q("list-type") != Some("2");
    let prefix = req.q("prefix").unwrap_or("");
    let delimiter = req.q("delimiter").unwrap_or("");
    let after = if v1 {
        req.q("marker").unwrap_or("")
    } else {
        req.q("continuation-token").or_else(|| req.q("start-after")).unwrap_or("")
    };
    let max_keys: usize = req.q("max-keys").and_then(|v| v.parse().ok()).unwrap_or(1000).clamp(1, 1000);
    let encoded = req.q("encoding-type") == Some("url");
    let page = match list_objects_ordered(&be.meta, &req.bucket, prefix, delimiter, after, max_keys) {
        Ok(p) => p,
        Err(e) => return map_ext_err(&e, resource),
    };
    let objs: Vec<ObjectMeta> = page.objects.iter().map(manifest_to_obj_meta).collect();
    xml_reply(
        200,
        xml::list_bucket_result(&xml::ListArgs {
            bucket: &req.bucket,
            prefix,
            delimiter,
            max_keys,
            is_truncated: page.truncated,
            objects: &objs,
            common_prefixes: &page.common_prefixes,
            next_token: page.next_after.as_deref(),
            encoded,
            v1,
        }),
    )
}

/// Cluster `GET`/`HEAD` with epoch-invalidated `meta_cache`, Inline direct return, and `206 Partial Content`.
pub(crate) fn get_object_cluster(
    be: &Arc<S3ClusterBackend>,
    req: &Req,
    key: &str,
    is_head: bool,
    resource: &str,
) -> Response {
    let ep = current_epoch(be);
    let manifest = match get_object(&be.meta, &req.bucket, key) {
        Ok(Some(m)) => {
            be.meta_cache.insert((req.bucket.clone(), key.to_string()), (ep, m.clone()));
            m
        }
        Ok(None) => {
            be.meta_cache.remove(&(req.bucket.clone(), key.to_string()));
            return error_reply(404, "NoSuchKey", "key does not exist", resource);
        }
        Err(e) => return map_ext_err(&e, resource),
    };
    if let Some(im) = req.header("if-match") {
        if !etag_matches(im, &manifest.etag) {
            return error_reply(412, "PreconditionFailed", "If-Match did not hold", resource);
        }
    }
    if let Some(inm) = req.header("if-none-match") {
        if etag_matches(inm, &manifest.etag) {
            return Response {
                status: 304,
                content_type: String::new(),
                headers: vec![
                    ("ETag".into(), manifest.etag),
                    ("Last-Modified".into(), http_date(manifest.last_modified_ms as i64)),
                ],
                body: Body::Empty,
            };
        }
    }
    let mut headers = vec![
        ("ETag".into(), manifest.etag.clone()),
        ("Last-Modified".into(), http_date(manifest.last_modified_ms as i64)),
        ("Accept-Ranges".into(), "bytes".into()),
    ];
    let (status, start, span) = match req.header("range") {
        Some(hdr) => match parse_range(hdr, manifest.size) {
            Range::Full => (200u16, 0u64, manifest.size),
            Range::Unsatisfiable => {
                return Response {
                    status: 416,
                    content_type: "application/xml".into(),
                    headers: vec![("Content-Range".into(), format!("bytes */{}", manifest.size))],
                    body: Body::Bytes(
                        xml::error("InvalidRange", "range not satisfiable", resource).into_bytes(),
                    ),
                };
            }
            Range::Part(s, e) => {
                headers.push(("Content-Range".into(), format!("bytes {s}-{e}/{}", manifest.size)));
                (206u16, s, e - s + 1)
            }
        },
        None => (200u16, 0u64, manifest.size),
    };
    let body = if is_head {
        Body::Empty
    } else if let Some(inline) = manifest.inline_data {
        let s = start as usize;
        let e = (start + span) as usize;
        Body::Bytes(inline.get(s..e).unwrap_or_default().to_vec())
    } else {
        Body::ExtentStream {
            cluster: Arc::clone(&be.extent),
            meta: Arc::clone(&be.meta),
            chunks: manifest.chunks,
            start_offset: start,
            total_len: span,
        }
    };
    Response { status, content_type: manifest.content_type, headers, body }
}

/// Stream `[start_offset..start_offset+total_len)` across ordered `ChunkRef`s in `256 KiB` chunks.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_extent_body_to_sock(
    sock: &mut TcpStream,
    head: &[u8],
    cluster: &ReplicatedExtentCluster,
    meta: &ExtentMetaPlane,
    chunks: &[ChunkRef],
    start_offset: u64,
    total_len: u64,
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    let rem = || deadline.saturating_duration_since(Instant::now());
    tokio::time::timeout(rem(), sock.write_all(head))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write head timeout"))??;
    let mut logical_pos = 0u64;
    let req_end = start_offset.saturating_add(total_len);
    for ch in chunks {
        let ch_len = u64::from(ch.len);
        let ch_end = logical_pos.saturating_add(ch_len);
        if ch_end <= start_offset {
            logical_pos = ch_end;
            continue;
        }
        if logical_pos >= req_end {
            break;
        }
        let sub_start = start_offset.saturating_sub(logical_pos);
        let sub_end = req_end.min(ch_end) - logical_pos;
        let sub_len = sub_end - sub_start;
        let mut buf_chunks: Vec<Vec<u8>> = Vec::new();
        smart_read_stream(
            cluster,
            meta,
            ch.extent_id,
            ch.offset + sub_start,
            sub_len,
            &ch.replicas,
            |slice| {
                buf_chunks.push(slice.to_vec());
                Ok(())
            },
        )
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;
        for b in buf_chunks {
            tokio::time::timeout(rem(), sock.write_all(&b))
                .await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "stream write timeout"))??;
        }
        logical_pos = ch_end;
    }
    Ok(())
}
