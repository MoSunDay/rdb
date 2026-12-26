//! S3 REST routing: the method x (bucket, key) dispatch table over
//! `object::`. `http.rs` owns the wire (framing, auth, serialization);
//! this file decides WHAT to do: bucket CRUD + ListObjectsV2 (v1
//! `marker` rides the same path), object GET/HEAD/PUT/DELETE and
//! single-range GET. Unknown method on a known shape is 405.

use std::path::{Path, PathBuf};

use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::http::{
    error_reply, method_not_allowed, valid_header_value, xml_reply, Body, Ctx, Req, Response,
    BODY_TIMEOUT, CHUNK, MAX_BODY_BYTES,
};
use super::http_chunked::{read_chunked_to_file, BodyFraming};
use super::object::{self, ObjectMeta};
use super::{http_date, parse_range, xml, Range};

/// Entry point from `http::handle_conn`: `len` is the (already
/// capped) PUT body length, `leftover` any body bytes the head read
/// swallowed. An empty key (`/<bucket>/`) counts as bucket level.
pub(crate) async fn route(
    ctx: &Ctx,
    req: Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    match req.key.as_deref() {
        None | Some("") => bucket_route(ctx, &req, sock, leftover, framing).await,
        Some(key) => object_route(ctx, &req, key, sock, leftover, framing).await,
    }
}

// ---- bucket level --------------------------------------------------------

async fn bucket_route(
    ctx: &Ctx,
    req: &Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    let resource = format!("/{}", req.bucket);
    if req.bucket.is_empty() {
        // "/" without a bucket: only ListAllMyBuckets exists.
        if req.method == "GET" {
            return xml_reply(
                200,
                xml::list_all_my_buckets(&object::list_buckets(&ctx.store)),
            );
        }
        return method_not_allowed(&resource);
    }
    // Malformed bucket names never reach the filesystem layer (which
    // would surface as a 500): 400 `InvalidBucketName`, like S3.
    if !object::valid_bucket_name(&req.bucket) {
        return error_reply(
            400,
            "InvalidBucketName",
            "the specified bucket name is ill-formed",
            &resource,
        );
    }
    match req.method.as_str() {
        "GET" if req.q("uploads").is_some() => super::multipart::list_uploads(ctx, req, &resource).await,
        "GET" => list_objects(ctx, req, &resource).await,
        "PUT" => match object::create_bucket(&ctx.store, &req.bucket) {
            Ok(true) => empty_reply(200),
            Ok(false) => error_reply(
                409,
                "BucketAlreadyOwnedByYou",
                "the bucket already exists in this object store",
                &resource,
            ),
            Err(e) => internal(&e, &resource),
        },
        "HEAD" => {
            if object::bucket_exists(&ctx.store, &req.bucket) {
                empty_reply(200)
            } else {
                error_reply(
                    404,
                    "NoSuchBucket",
                    "the specified bucket does not exist",
                    &resource,
                )
            }
        }
        "POST" if req.q("delete").is_some() => {
            super::ops_ext::delete_objects(ctx, req, sock, leftover, framing, &resource).await
        }
        "DELETE" => delete_bucket(ctx, req, &resource).await,
        _ => method_not_allowed(&resource),
    }
}

/// DELETE /{bucket}: 404 unknown, 409 non-empty, 204 on success.
async fn delete_bucket(ctx: &Ctx, req: &Req, resource: &str) -> Response {
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        if !object::bucket_exists(&store, &bucket) {
            return Ok(Err(404u16));
        }
        let page = object::list(&store, &bucket, "", "", 1)?;
        if !page.objects.is_empty() || !page.common_prefixes.is_empty() {
            return Ok(Err(409u16));
        }
        match object::delete_bucket(&store, &bucket) {
            Ok(()) => Ok(Ok(())),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(Err(409u16)),
            Err(e) => Err(e),
        }
    })
    .await;
    match outcome {
        Ok(Ok(Ok(()))) => empty_reply(204),
        Ok(Ok(Err(404))) => error_reply(404, "NoSuchBucket", "the specified bucket does not exist", resource),
        Ok(Ok(Err(_))) => error_reply(409, "BucketNotEmpty", "the bucket contains objects", resource),
        Ok(Err(e)) => internal(&e, resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

/// GET /{bucket}[?list-type=2]: ListObjectsV2 (and the v1 marker
/// flavor, which rides the identical path).
async fn list_objects(ctx: &Ctx, req: &Req, resource: &str) -> Response {
    if !object::bucket_exists(&ctx.store, &req.bucket) {
        return error_reply(
            404,
            "NoSuchBucket",
            "the specified bucket does not exist",
            resource,
        );
    }
    let prefix = req.q("prefix").unwrap_or("").to_string();
    let delimiter = req.q("delimiter").unwrap_or("").to_string();
    let max_keys = match max_keys_of(req) {
        Ok(n) => n,
        Err(rep) => return rep,
    };
    let after = req
        .q("continuation-token")
        .or_else(|| req.q("start-after"))
        .or_else(|| req.q("marker"))
        .unwrap_or("")
        .to_string();
    let encoded = req.q("encoding-type").is_some_and(|v| v == "url");
    let v1 = req.q("list-type") != Some("2");
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let pfx = prefix.clone();
    let delim = delimiter.clone();
    let page = match tokio::task::spawn_blocking(move || {
        object::list(&store, &bucket, &pfx, &delim, usize::MAX)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return internal(&e, resource),
        Err(e) => return internal(&std::io::Error::other(e.to_string()), resource),
    };
    let mut entries = merge_entries(page.objects, page.common_prefixes);
    entries.retain(|(k, _)| k.as_str() > after.as_str());
    // S3: max-keys=0 answers an empty, NOT truncated page.
    let truncated = max_keys > 0 && entries.len() > max_keys;
    entries.truncate(max_keys);
    let next_after = entries.last().map(|(k, _)| k.clone());
    let mut objects = Vec::new();
    let mut prefixes = Vec::new();
    for (k, meta) in entries {
        match meta {
            Some(m) => objects.push(m),
            None => prefixes.push(k),
        }
    }
    xml_reply(
        200,
        xml::list_bucket_result(&xml::ListArgs {
            bucket: &req.bucket,
            prefix: &prefix,
            delimiter: &delimiter,
            max_keys,
            is_truncated: truncated,
            objects: &objects,
            common_prefixes: &prefixes,
            next_token: next_after.as_deref(),
            encoded,
            v1,
        }),
    )
}

/// `max-keys`: default 1000, clamped to 1000; negative/garbage ->
/// 400 InvalidArgument.
fn max_keys_of(req: &Req) -> Result<usize, Response> {
    let Some(raw) = req.q("max-keys") else {
        return Ok(1000);
    };
    match raw.parse::<i64>() {
        Ok(n) if n >= 0 => Ok(n.min(1000) as usize),
        _ => Err(error_reply(
            400,
            "InvalidArgument",
            "max-keys must be a non-negative integer",
            &format!("/{}", req.bucket),
        )),
    }
}

/// Merge the walker's two sorted streams into one key-ordered entry
/// list: a folded prefix `d/` occupies exactly the sort slot of its
/// first folded key (`d/1` etc. sort right after `d/`, before `d0`),
/// so plain byte comparison interleaves correctly.
fn merge_entries(
    objects: Vec<ObjectMeta>,
    common_prefixes: Vec<String>,
) -> Vec<(String, Option<ObjectMeta>)> {
    let mut objs: std::collections::VecDeque<_> = objects
        .into_iter()
        .map(|m| (m.key.clone(), Some(m)))
        .collect();
    let mut pfxs: std::collections::VecDeque<_> =
        common_prefixes.into_iter().map(|p| (p, None)).collect();
    let mut merged = Vec::with_capacity(objs.len() + pfxs.len());
    while !objs.is_empty() || !pfxs.is_empty() {
        let from_obj = match (objs.front(), pfxs.front()) {
            (Some(o), Some(p)) => o.0 <= p.0,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let next = if from_obj {
            objs.pop_front()
        } else {
            pfxs.pop_front()
        };
        if let Some(item) = next {
            merged.push(item);
        }
    }
    merged
}

// ---- object level --------------------------------------------------------

async fn object_route(
    ctx: &Ctx,
    req: &Req,
    key: &str,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
) -> Response {
    let resource = format!("/{}/{}", req.bucket, key);
    if !object::valid_bucket_name(&req.bucket) || !object::valid_key(key) {
        return error_reply(
            400,
            "InvalidArgument",
            "invalid bucket name or object key",
            &resource,
        );
    }
    if req.q("uploads").is_some() || req.q("uploadId").is_some() {
        return super::multipart::route_object(ctx, req, key, sock, leftover, framing, &resource).await;
    }
    match req.method.as_str() {
        "PUT" if req.header("x-amz-copy-source").is_some() => {
            let copy_src = req.header("x-amz-copy-source").unwrap_or("");
            super::ops_ext::copy_object(ctx, req, key, copy_src, &resource).await
        }
        "PUT" => put_object(ctx, req, key, sock, leftover, framing, &resource).await,
        "GET" => get_object(ctx, req, key, &resource),
        "HEAD" => head_object(ctx, req, key, &resource),
        // S3 DELETE is idempotent: a missing object still answers 204.
        "DELETE" => {
            let store = ctx.store.clone();
            let bucket = req.bucket.clone();
            let key = key.to_string();
            let _ = tokio::task::spawn_blocking(move || object::delete(&store, &bucket, &key)).await;
            empty_reply(204)
        }
        _ => method_not_allowed(&resource),
    }
}

/// PUT /{bucket}/{key}: stream the (length-capped) body into the
/// staged tmp file with a running md5, then `object::commit` renames
/// it into place with its sidecar. Replies 200 + ETag.
async fn put_object(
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
            super::ops_ext::check_write_preconditions(req, existing_meta.as_ref(), resource)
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
            if super::blob_pack::is_pack_eligible(data.len()) {
                return match super::blob_pack::put_async(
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
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let key_s = key.to_string();
    let (tmp, final_path) = match tokio::task::spawn_blocking(move || object::stage_paths(&store, &bucket, &key_s)).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return internal(&e, resource),
        Err(e) => return error_reply(500, "InternalError", &e.to_string(), resource),
    };
    let read_res = match framing {
        BodyFraming::Fixed(len) => read_body_to_file(sock, leftover, len, &tmp).await,
        BodyFraming::Chunked => read_chunked_to_file(sock, leftover, &tmp, MAX_BODY_BYTES)
            .await
            .map(|(etag, digest, _)| (etag, digest)),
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
                object::commit(&dst_c, &tmp_c, &etag_c, &ct_c)?;
                super::blob_pack::delete_if_present(&store_c, &bucket_c, &key_c);
                super::meta_cache::refresh_from_dst(&store_c, &bucket_c, &key_c, &dst_c);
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
pub(super) async fn read_body_to_file(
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

pub(super) async fn read_body_to_vec(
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

/// GET /{bucket}/{key}: 200 full body, or 206 + Content-Range for a
/// satisfiable single `bytes=` range, or 416 when the start lies past
/// the end. Multi-range / non-bytes specs are ignored (serve 200).
fn get_object(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    if let Some((bp, entry)) = super::blob_pack::lookup_entry(&ctx.store, &req.bucket, key) {
        if let Some(cond) = check_etag_preconditions(req, &entry.meta, resource) {
            return cond;
        }
        let mut headers = base_object_headers(&entry.meta);
        if let Some(spec) = req.header("range") {
            match parse_range(spec, entry.meta.size) {
                Range::Full => {}
                Range::Part(first, last) => {
                    let len = last - first + 1;
                    headers.push((
                        "Content-Range".to_string(),
                        format!("bytes {first}-{last}/{}", entry.meta.size),
                    ));
                    if let Ok(Some(bytes)) = super::blob_pack::read_entry(&bp, &entry, first, len) {
                        return Response {
                            status: 206,
                            content_type: entry.meta.content_type,
                            headers,
                            body: Body::Bytes(bytes),
                        };
                    }
                }
                Range::Unsatisfiable => {
                    let mut rep = error_reply(
                        416,
                        "InvalidRange",
                        "the requested range is not satisfiable",
                        resource,
                    );
                    rep.headers
                        .push(("Content-Range".to_string(), format!("bytes */{}", entry.meta.size)));
                    return rep;
                }
            }
        }
        if let Ok(Some(bytes)) =
            super::blob_pack::read_entry(&bp, &entry, 0, entry.data_len as u64)
        {
            return Response {
                status: 200,
                content_type: entry.meta.content_type,
                headers,
                body: Body::Bytes(bytes),
            };
        }
    }
    let Some(meta) = object::head(&ctx.store, &req.bucket, key) else {
        return error_reply(404, "NoSuchKey", "the specified key does not exist", resource);
    };
    if let Some(cond) = check_etag_preconditions(req, &meta, resource) {
        return cond;
    }
    let path: PathBuf = object::object_path(&ctx.store, &req.bucket, key).expect("validated key");
    let mut headers = base_object_headers(&meta);
    if let Some(spec) = req.header("range") {
        match parse_range(spec, meta.size) {
            Range::Full => {}
            Range::Part(first, last) => {
                let len = last - first + 1;
                headers.push((
                    "Content-Range".to_string(),
                    format!("bytes {first}-{last}/{}", meta.size),
                ));
                return file_reply(206, meta.content_type, headers, path, first, len);
            }
            Range::Unsatisfiable => {
                let mut rep = error_reply(
                    416,
                    "InvalidRange",
                    "the requested range is not satisfiable",
                    resource,
                );
                rep.headers
                    .push(("Content-Range".to_string(), format!("bytes */{}", meta.size)));
                return rep;
            }
        }
    }
    if meta.size <= CHUNK as u64 {
        if let Ok(bytes) = std::fs::read(&path) {
            return Response {
                status: 200,
                content_type: meta.content_type,
                headers,
                body: Body::Bytes(bytes),
            };
        }
    }
    file_reply(200, meta.content_type, headers, path, 0, meta.size)
}

/// HEAD /{bucket}/{key}: 200 with the GET headers and Content-Length
/// (the body itself is suppressed by the wire layer).
fn head_object(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    match object::head(&ctx.store, &req.bucket, key) {
        Some(meta) => {
            if let Some(cond) = check_etag_preconditions(req, &meta, resource) {
                return cond;
            }
            let path: PathBuf =
                object::object_path(&ctx.store, &req.bucket, key).expect("validated key");
            file_reply(
                200,
                meta.content_type.clone(),
                base_object_headers(&meta),
                path,
                0,
                meta.size,
            )
        }
        None => error_reply(
            404,
            "NoSuchKey",
            "the specified key does not exist",
            resource,
        ),
    }
}

fn base_object_headers(meta: &ObjectMeta) -> Vec<(String, String)> {
    vec![
        ("ETag".to_string(), meta.etag.clone()),
        (
            "Last-Modified".to_string(),
            http_date(meta.last_modified_ms / 1000),
        ),
        ("Accept-Ranges".to_string(), "bytes".to_string()),
    ]
}

// Range-header parsing (`parse_range`) lives in `super` next to the
// other wire utilities; the GET arm above just carries it out.

// ---- reply helpers -------------------------------------------------------

pub(super) fn empty_reply(status: u16) -> Response {
    Response {
        status,
        content_type: "application/xml".to_string(),
        headers: Vec::new(),
        body: Body::Empty,
    }
}

fn file_reply(
    status: u16,
    content_type: String,
    headers: Vec<(String, String)>,
    path: PathBuf,
    offset: u64,
    len: u64,
) -> Response {
    Response {
        status,
        content_type,
        headers,
        body: Body::File(path, offset, len),
    }
}

pub(super) fn internal(e: &std::io::Error, resource: &str) -> Response {
    error_reply(500, "InternalError", &e.to_string(), resource)
}

fn eof(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, msg)
}

fn check_etag_preconditions(req: &Req, meta: &ObjectMeta, resource: &str) -> Option<Response> {
    if let Some(im) = req.header("if-match") {
        if !etag_matches(im, &meta.etag) {
            return Some(error_reply(
                412,
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
                resource,
            ));
        }
    }
    if let Some(inm) = req.header("if-none-match") {
        if etag_matches(inm, &meta.etag) {
            return Some(Response {
                status: 304,
                content_type: "application/xml".into(),
                headers: vec![("ETag".into(), meta.etag.clone())],
                body: Body::Empty,
            });
        }
    }
    None
}

pub(super) fn etag_matches(header: &str, etag: &str) -> bool {
    let bare = etag.trim().trim_matches('"');
    header.split(',').any(|cand| {
        let c = cand.trim().trim_start_matches("W/").trim();
        c == "*" || c.trim_matches('"') == bare
    })
}

pub(super) fn decode_base64_md5(raw: &str) -> Option<[u8; 16]> {
    let bytes = raw.trim().as_bytes();
    if bytes.len() != 24 || bytes[22] != b'=' || bytes[23] != b'=' {
        return None;
    }
    let mut out = [0u8; 16];
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let a = b64_val(bytes[i])?;
        let b = b64_val(bytes[i + 1])?;
        out[pos] = (a << 2) | (b >> 4);
        pos += 1;
        if bytes[i + 2] != b'=' {
            let c = b64_val(bytes[i + 2])?;
            out[pos] = (b << 4) | (c >> 2);
            pos += 1;
            if bytes[i + 3] != b'=' {
                let d = b64_val(bytes[i + 3])?;
                out[pos] = (c << 6) | d;
                pos += 1;
            }
        }
        i += 4;
    }
    (pos == 16).then_some(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_entries_interleave_prefixes_and_objects() {
        let meta = |k: &str| ObjectMeta {
            key: k.to_string(),
            size: 1,
            etag: "\"e\"".to_string(),
            last_modified_ms: 0,
            content_type: "application/octet-stream".to_string(),
        };
        let merged = merge_entries(
            vec![meta("a.txt"), meta("e")],
            vec!["d/".to_string(), "dirx/".to_string()],
        );
        let keys: Vec<&str> = merged.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["a.txt", "d/", "dirx/", "e"]);
        assert!(merged[0].1.is_some() && merged[1].1.is_none() && merged[3].1.is_some());
    }
}
