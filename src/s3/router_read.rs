//! S3 object GET/HEAD/Range/ETag preconditions & reply helpers (`18-4` split).

use super::*;

/// GET /{bucket}/{key}: 200 full body, or 206 + Content-Range for a
/// satisfiable single `bytes=` range, or 416 when the start lies past
/// the end. Multi-range / non-bytes specs are ignored (serve 200).
pub(super) fn get_object(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    if let Some((bp, entry)) = super::super::blob_pack::lookup_entry(&ctx.store, &req.bucket, key) {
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
                    if len > super::super::stream_io::STREAM_CHUNK as u64 {
                        let seg_path = super::super::blob_pack::segment_file_path(&bp, entry.seg_id);
                        return file_reply(206, entry.meta.content_type, headers, seg_path, entry.data_off + first, len);
                    }
                    if let Ok(Some(bytes)) = super::super::blob_pack::read_entry(&bp, &entry, first, len) {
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
        if entry.data_len as u64 > super::super::stream_io::STREAM_CHUNK as u64 {
            let seg_path = super::super::blob_pack::segment_file_path(&bp, entry.seg_id);
            return file_reply(200, entry.meta.content_type, headers, seg_path, entry.data_off, entry.data_len as u64);
        }
        if let Ok(Some(bytes)) =
            super::super::blob_pack::read_entry(&bp, &entry, 0, entry.data_len as u64)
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
    let Some(path): Option<PathBuf> = object::object_path(&ctx.store, &req.bucket, key) else {
        return error_reply(400, "InvalidArgument", "invalid object key", resource);
    };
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
pub(super) fn head_object(ctx: &Ctx, req: &Req, key: &str, resource: &str) -> Response {
    match object::head(&ctx.store, &req.bucket, key) {
        Some(meta) => {
            if let Some(cond) = check_etag_preconditions(req, &meta, resource) {
                return cond;
            }
            let Some(path): Option<PathBuf> = object::object_path(&ctx.store, &req.bucket, key)
            else {
                return error_reply(400, "InvalidArgument", "invalid object key", resource);
            };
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

pub(crate) fn empty_reply(status: u16) -> Response {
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

pub(crate) fn internal(e: &std::io::Error, resource: &str) -> Response {
    error_reply(500, "InternalError", &e.to_string(), resource)
}

pub(super) fn eof(msg: &str) -> std::io::Error {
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

pub(crate) fn etag_matches(header: &str, etag: &str) -> bool {
    let bare = etag.trim().trim_matches('"');
    header.split(',').any(|cand| {
        let c = cand.trim().trim_start_matches("W/").trim();
        c == "*" || c.trim_matches('"') == bare
    })
}

pub(crate) fn decode_base64_md5(raw: &str) -> Option<[u8; 16]> {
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

