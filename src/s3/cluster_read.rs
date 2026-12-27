//! Cluster S3 read path: ORkv ordered `ListObjectsV2`, Inline fast GET, and `256 KiB` Extent Range GET (`22-3`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::extent::local_store::local_read_into_slice;
use crate::extent::meta_plane::{
    get_bucket, get_extent_meta, get_object, list_objects_ordered, ExtentMetaPlane,
};
use crate::extent::meta_schema::{ChunkRef, ExtentMeta, ObjectManifest};
use crate::extent::read_router::smart_read_range;
use crate::extent::repl_client::ReplicatedExtentCluster;
use crate::extent::tiering::ec_read_range;
use crate::extent::types::{ExtentError, ExtentId, ReplicaTarget};

/// Hard per-slice cap (256 KiB): paired with a 1-slot bounded channel, total in-flight
/// bytes per connection are mathematically bounded to `<= 2 * 256 KiB = 512 KiB/conn`.
const MAX_STREAM_SLICE_BYTES: usize = 256 * 1024;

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

/// Stream `[start_offset..start_offset+total_len)` across ordered `ChunkRef`s with a
/// bounded 2-slot (`<= 512 KiB/conn`) overlapped reader/writer pipeline (`29-1`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_extent_body_to_sock(
    sock: &mut TcpStream,
    head: &[u8],
    cluster: &Arc<ReplicatedExtentCluster>,
    meta: &Arc<ExtentMetaPlane>,
    chunks: &[ChunkRef],
    start_offset: u64,
    total_len: u64,
    timeout: Duration,
) -> std::io::Result<()> {
    stream_extent_body_to_writer(sock, head, cluster, meta, chunks, start_offset, total_len, timeout, None).await
}

/// Core bounded-memory incremental streamer (`<= 512 KiB/conn` hard cap), generic over
/// [`AsyncWrite`] so unit tests can directly assert peak in-flight memory and disconnect abort.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_extent_body_to_writer<W: AsyncWrite + Unpin>(
    writer: &mut W,
    head: &[u8],
    cluster: &Arc<ReplicatedExtentCluster>,
    meta: &Arc<ExtentMetaPlane>,
    chunks: &[ChunkRef],
    start_offset: u64,
    total_len: u64,
    timeout: Duration,
    peak_in_flight: Option<Arc<AtomicUsize>>,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    let rem = || deadline.saturating_duration_since(Instant::now());
    if !head.is_empty() {
        tokio::time::timeout(rem(), writer.write_all(head))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write head timeout"))??;
    }
    if total_len == 0 {
        return Ok(());
    }
    let mut plan: Vec<(ExtentId, u64, u64, Vec<ReplicaTarget>)> = Vec::new();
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
        if sub_len > 0 {
            plan.push((ch.extent_id, ch.offset + sub_start, sub_len, ch.replicas.clone()));
        }
        logical_pos = ch_end;
    }
    let step_usize = cluster.cfg.stream_chunk_bytes.clamp(4096, MAX_STREAM_SLICE_BYTES);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<(Vec<u8>, usize), String>>(1);
    let (rec_tx, mut rec_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(2);
    let _ = rec_tx.try_send(vec![0u8; step_usize]);
    let _ = rec_tx.try_send(vec![0u8; step_usize]);
    let cur_bytes = Arc::new(AtomicUsize::new(0));
    let cur_c = Arc::clone(&cur_bytes);
    let peak_c = peak_in_flight;
    let cluster_c = Arc::clone(cluster);
    let meta_c = Arc::clone(meta);
    let reader_task = tokio::spawn(async move {
        let step = step_usize as u64;
        let mut cached_em: Option<(ExtentId, Option<ExtentMeta>)> = None;
        for (eid, base_off, sub_len, replicas) in plan {
            let em_opt = match &cached_em {
                Some((cid, em)) if *cid == eid => em.clone(),
                _ => {
                    let loaded = match get_extent_meta(&meta_c, eid) {
                        Ok(m) => m,
                        Err(e) => {
                            let _ = tx.send(Err(e.to_string())).await;
                            return;
                        }
                    };
                    cached_em = Some((eid, loaded.clone()));
                    loaded
                }
            };
            let is_local = replicas.iter().any(|r| r.node_id == cluster_c.local_node_id);
            let mut pos = 0u64;
            while pos < sub_len {
                let Ok(permit) = tx.reserve().await else { return; };
                let Some(mut buf) = rec_rx.recv().await else { return; };
                let take = (sub_len - pos).min(step) as usize;
                let off = base_off + pos;
                let fill_res: Result<usize, String> = if let Some(ref em) = em_opt {
                    if em.ec_stripe.is_some() {
                        ec_read_range(&cluster_c, em, off, take)
                            .await
                            .map(|v| {
                                let n = v.len();
                                buf[..n].copy_from_slice(&v);
                                n
                            })
                            .map_err(|e| e.to_string())
                    } else if is_local {
                        match local_read_into_slice(&cluster_c.local_store, eid, off, &mut buf[..take], None) {
                            Ok(()) => Ok(take),
                            Err(ExtentError::NotFound(_)) => {
                                smart_read_range(&cluster_c, &meta_c, eid, off, take, None, &replicas)
                                    .await
                                    .map(|v| {
                                        let n = v.len();
                                        buf[..n].copy_from_slice(&v);
                                        n
                                    })
                                    .map_err(|e| e.to_string())
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    } else {
                        smart_read_range(&cluster_c, &meta_c, eid, off, take, None, &replicas)
                            .await
                            .map(|v| {
                                let n = v.len();
                                buf[..n].copy_from_slice(&v);
                                n
                            })
                            .map_err(|e| e.to_string())
                    }
                } else if is_local {
                    match local_read_into_slice(&cluster_c.local_store, eid, off, &mut buf[..take], None) {
                        Ok(()) => Ok(take),
                        Err(_) => smart_read_range(&cluster_c, &meta_c, eid, off, take, None, &replicas)
                            .await
                            .map(|v| {
                                let n = v.len();
                                buf[..n].copy_from_slice(&v);
                                n
                            })
                            .map_err(|e| e.to_string()),
                    }
                } else {
                    smart_read_range(&cluster_c, &meta_c, eid, off, take, None, &replicas)
                        .await
                        .map(|v| {
                            let n = v.len();
                            buf[..n].copy_from_slice(&v);
                            n
                        })
                        .map_err(|e| e.to_string())
                };
                match fill_res {
                    Ok(0) => {
                        permit.send(Err("unexpected short read on extent stream".into()));
                        return;
                    }
                    Ok(n) => {
                        pos += n as u64;
                        let now = cur_c.fetch_add(n, Ordering::AcqRel) + n;
                        if let Some(ref p) = peak_c {
                            p.fetch_max(now, Ordering::AcqRel);
                        }
                        permit.send(Ok((buf, n)));
                    }
                    Err(msg) => {
                        permit.send(Err(msg));
                        return;
                    }
                }
            }
        }
    });
    let mut write_err: Option<std::io::Error> = None;
    while let Some(item) = rx.recv().await {
        match item {
            Ok((buf, n)) => {
                let res = tokio::time::timeout(rem(), writer.write_all(&buf[..n])).await;
                cur_bytes.fetch_sub(n, Ordering::AcqRel);
                let _ = rec_tx.try_send(buf);
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        write_err = Some(e);
                        break;
                    }
                    Err(_) => {
                        write_err = Some(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "stream write timeout",
                        ));
                        break;
                    }
                }
            }
            Err(msg) => {
                write_err = Some(std::io::Error::other(msg));
                break;
            }
        }
    }
    drop(rx);
    if let Some(err) = write_err {
        reader_task.abort();
        let _ = reader_task.await;
        return Err(err);
    }
    let _ = reader_task.await;
    Ok(())
}
