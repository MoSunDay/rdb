//! Extended S3 object & bucket operations (`16-2`):
//! - `CopyObject` (`PUT /{bucket}/{key}` with `x-amz-copy-source`)
//! - `DeleteObjects` (`POST /{bucket}?delete` XML batch delete with `meta_cache` sync)
//! - Conditional write preconditions (`If-Match` / `If-None-Match` -> `412 PreconditionFailed`)

use md5::{Digest, Md5};
use tokio::net::TcpStream;

use super::http::{error_reply, valid_header_value, xml_reply, Ctx, Req, Response};
use super::http_chunked::{read_chunked_to_file, BodyFraming};
use super::object::{self, ObjectMeta};
use super::router::{etag_matches, internal, read_body_to_vec};
use super::xml;

const MAX_DELETE_OBJECTS_BODY: usize = 4 * 1024 * 1024;
const MAX_DELETE_OBJECTS_KEYS: usize = 1000;
const NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const XML_DECL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

/// Enforce S3 conditional write headers (`If-Match` / `If-None-Match`) on `PUT`.
pub(crate) fn check_write_preconditions(
    req: &Req,
    existing: Option<&ObjectMeta>,
    resource: &str,
) -> Option<Response> {
    if let Some(im) = req.header("if-match") {
        let ok = existing.is_some_and(|m| etag_matches(im, &m.etag));
        if !ok {
            return Some(error_reply(
                412,
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
                resource,
            ));
        }
    }
    if let Some(inm) = req.header("if-none-match") {
        let hit = existing.is_some_and(|m| etag_matches(inm, &m.etag));
        if hit {
            return Some(error_reply(
                412,
                "PreconditionFailed",
                "At least one of the pre-conditions you specified did not hold",
                resource,
            ));
        }
    }
    None
}

/// Percent-decode a URL path segment (UTF-8 lossy fallback on invalid escapes).
pub(crate) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse `x-amz-copy-source` (`/src-bucket/src-key[?versionId=...]`) into `(bucket, key)`.
pub(crate) fn parse_copy_source(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_start_matches('/');
    let without_q = trimmed.split('?').next()?;
    let (raw_b, raw_k) = without_q.split_once('/')?;
    let bucket = percent_decode(raw_b);
    let key = percent_decode(raw_k);
    if !object::valid_bucket_name(&bucket) || !object::valid_key(&key) {
        return None;
    }
    Some((bucket, key))
}

/// Handle `PUT /{bucket}/{key}` with `x-amz-copy-source` (`CopyObject`).
pub(super) async fn copy_object(
    ctx: &Ctx,
    req: &Req,
    dest_key: &str,
    raw_source: &str,
    resource: &str,
) -> Response {
    let Some((src_bucket, src_key)) = parse_copy_source(raw_source) else {
        return error_reply(
            400,
            "InvalidArgument",
            "x-amz-copy-source must be a valid /bucket/key path",
            resource,
        );
    };
    let directive_hdr = req.header("x-amz-metadata-directive");
    let directive_replace = match directive_hdr {
        None => false,
        Some(v) if v.eq_ignore_ascii_case("COPY") => false,
        Some(v) if v.eq_ignore_ascii_case("REPLACE") => true,
        Some(_) => {
            return error_reply(
                400,
                "InvalidArgument",
                "x-amz-metadata-directive must be COPY or REPLACE",
                resource,
            );
        }
    };
    if src_bucket == req.bucket && src_key == dest_key && !directive_replace {
        return error_reply(
            400,
            "InvalidRequest",
            "This copy request is illegal because it is trying to copy an object to itself without changing the object's metadata",
            resource,
        );
    }
    let req_ct = req
        .header("content-type")
        .unwrap_or("application/octet-stream")
        .to_string();
    if directive_replace && !valid_header_value(&req_ct) {
        return error_reply(
            400,
            "InvalidArgument",
            "content-type must not contain control characters",
            resource,
        );
    }
    let src_if_match = req.header("x-amz-copy-source-if-match").map(str::to_string);
    let src_if_none_match = req
        .header("x-amz-copy-source-if-none-match")
        .map(str::to_string);
    let dest_existing = object::head(&ctx.store, &req.bucket, dest_key);
    if let Some(cond) = check_write_preconditions(req, dest_existing.as_ref(), resource) {
        return cond;
    }

    let store = ctx.store.clone();
    let dst_bucket = req.bucket.clone();
    let dst_key = dest_key.to_string();
    let res = tokio::task::spawn_blocking(
        move || -> Result<ObjectMeta, (u16, &'static str, String)> {
            if !object::bucket_exists(&store, &src_bucket) {
                return Err((404, "NoSuchBucket", "source bucket does not exist".into()));
            }
            if !object::bucket_exists(&store, &dst_bucket) {
                return Err((404, "NoSuchBucket", "destination bucket does not exist".into()));
            }
            let Some(src_meta) = object::head(&store, &src_bucket, &src_key) else {
                return Err((404, "NoSuchKey", "source key does not exist".into()));
            };
            if let Some(im) = &src_if_match {
                if !etag_matches(im, &src_meta.etag) {
                    return Err((412, "PreconditionFailed", "copy source If-Match failed".into()));
                }
            }
            if let Some(inm) = &src_if_none_match {
                if etag_matches(inm, &src_meta.etag) {
                    return Err((
                        412,
                        "PreconditionFailed",
                        "copy source If-None-Match failed".into(),
                    ));
                }
            }
            let src_path = object::object_path(&store, &src_bucket, &src_key)
                .ok_or_else(|| (400, "InvalidArgument", "invalid source path".into()))?;
            let ct = if directive_replace {
                req_ct
            } else {
                src_meta.content_type.clone()
            };
            if src_meta.size <= 256 * 1024 {
                let data = match super::blob_pack::read_all(&store, &src_bucket, &src_key)
                    .map_err(|e| (500, "InternalError", e.to_string()))?
                {
                    Some(b) => b,
                    None => std::fs::read(&src_path)
                        .map_err(|e| (500, "InternalError", e.to_string()))?,
                };
                let digest: [u8; 16] = Md5::digest(&data).into();
                let etag = format!("\"{}\"", hex::encode(digest));
                let res = if super::blob_pack::is_pack_eligible(data.len()) {
                    super::blob_pack::put_sync(&store, &dst_bucket, &dst_key, &data, &etag, &ct)
                        .map_err(|e| (500, "InternalError", e.to_string()))
                } else {
                    object::put_bytes_fast(&store, &dst_bucket, &dst_key, &data, &etag, &ct)
                        .map_err(|e| (500, "InternalError", e.to_string()))
                };
                if res.is_ok() {
                    super::meta_cache::invalidate(&store, &dst_bucket, &dst_key);
                }
                res
            } else {
                let (tmp, final_path) = object::stage_paths(&store, &dst_bucket, &dst_key)
                    .map_err(|e| (500, "InternalError", e.to_string()))?;
                if let Err(e) = std::fs::copy(&src_path, &tmp) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err((500, "InternalError", e.to_string()));
                }
                if let Err(e) = object::commit(&final_path, &tmp, &src_meta.etag, &ct) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err((500, "InternalError", e.to_string()));
                }
                super::meta_cache::refresh_from_dst(&store, &dst_bucket, &dst_key, &final_path);
                object::head(&store, &dst_bucket, &dst_key)
                    .ok_or_else(|| (500, "InternalError", "copied object disappeared".into()))
            }
        },
    )
    .await;

    match res {
        Ok(Ok(meta)) => {
            let body = format!(
                "{XML_DECL}<CopyObjectResult xmlns=\"{NS}\">\
                 <LastModified>{}</LastModified><ETag>{}</ETag></CopyObjectResult>",
                super::iso8601_millis(meta.last_modified_ms),
                xml::escape(&meta.etag),
            );
            xml_reply(200, body)
        }
        Ok(Err((status, code, msg))) => error_reply(status, code, &msg, resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

/// Handle `POST /{bucket}?delete` (`DeleteObjects` XML multi-object delete).
pub(super) async fn delete_objects(
    ctx: &Ctx,
    req: &Req,
    sock: &mut TcpStream,
    leftover: &mut Vec<u8>,
    framing: BodyFraming,
    resource: &str,
) -> Response {
    let raw_body = match framing {
        BodyFraming::Fixed(len) => {
            if len as usize > MAX_DELETE_OBJECTS_BODY {
                return error_reply(413, "EntityTooLarge", "delete request body too large", resource);
            }
            match read_body_to_vec(sock, leftover, len as usize).await {
                Ok(b) => b,
                Err(e) => {
                    return error_reply(
                        400,
                        "IncompleteBody",
                        &format!("body read failed: {e}"),
                        resource,
                    )
                }
            }
        }
        BodyFraming::Chunked => {
            let tmp = ctx
                .store
                .root
                .join(format!(".delreq-{}.tmp", super::request_id()));
            let read_res =
                read_chunked_to_file(sock, leftover, &tmp, MAX_DELETE_OBJECTS_BODY as u64).await;
            let bytes = match read_res {
                Ok(_) => std::fs::read(&tmp),
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return error_reply(
                        400,
                        "IncompleteBody",
                        &format!("chunked read failed: {e}"),
                        resource,
                    );
                }
            };
            let _ = std::fs::remove_file(&tmp);
            match bytes {
                Ok(b) => b,
                Err(e) => return internal(&e, resource),
            }
        }
    };
    let Ok(xml_str) = std::str::from_utf8(&raw_body) else {
        return error_reply(400, "MalformedXML", "delete XML must be valid UTF-8", resource);
    };
    let Some((quiet, keys)) = parse_delete_objects_xml(xml_str) else {
        return error_reply(400, "MalformedXML", "malformed DeleteObjects XML payload", resource);
    };
    let store = ctx.store.clone();
    let bucket = req.bucket.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        if !object::bucket_exists(&store, &bucket) {
            return Err(404u16);
        }
        let mut deleted = Vec::new();
        let mut errors: Vec<(String, &'static str, String)> = Vec::new();
        let mut valid_keys = Vec::with_capacity(keys.len());
        for key in keys {
            if !object::valid_key(&key) {
                errors.push((key, "InvalidArgument", "invalid object key".to_string()));
            } else {
                valid_keys.push(key);
            }
        }
        let outcomes = object::delete_batch_checked(&store, &bucket, &valid_keys);
        for (key, res) in valid_keys.into_iter().zip(outcomes) {
            match res {
                Ok(_) => deleted.push(key),
                Err(e) => errors.push((key, "InternalError", e.to_string())),
            }
        }
        Ok((deleted, errors))
    })
    .await;

    match outcome {
        Ok(Ok((deleted, errors))) => {
            let mut out = format!("{XML_DECL}<DeleteResult xmlns=\"{NS}\">");
            if !quiet {
                for k in deleted {
                    out.push_str(&format!("<Deleted><Key>{}</Key></Deleted>", xml::escape(&k)));
                }
            }
            for (k, code, msg) in errors {
                out.push_str(&format!(
                    "<Error><Key>{}</Key><Code>{code}</Code><Message>{}</Message></Error>",
                    xml::escape(&k),
                    xml::escape(&msg)
                ));
            }
            out.push_str("</DeleteResult>");
            xml_reply(200, out)
        }
        Ok(Err(404)) => error_reply(
            404,
            "NoSuchBucket",
            "the specified bucket does not exist",
            resource,
        ),
        Ok(Err(_)) => error_reply(500, "InternalError", "delete failed", resource),
        Err(e) => error_reply(500, "InternalError", &e.to_string(), resource),
    }
}

/// Extract `(quiet, keys)` from S3 `<Delete>` XML payload.
pub(crate) fn parse_delete_objects_xml(xml: &str) -> Option<(bool, Vec<String>)> {
    if !xml.contains("<Delete") {
        return None;
    }
    let quiet = extract_tag_inner(xml, "Quiet")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    let mut keys = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Key>") {
        let after = &rest[start + 5..];
        let end = after.find("</Key>")?;
        let raw_key = &after[..end];
        keys.push(unescape_xml(raw_key));
        if keys.len() > MAX_DELETE_OBJECTS_KEYS {
            return None;
        }
        rest = &after[end + 6..];
    }
    if keys.is_empty() {
        return None;
    }
    Some((quiet, keys))
}

fn extract_tag_inner<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(&xml[s..s + e])
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_copy_source_and_delete_xml_roundtrip() {
        assert_eq!(
            parse_copy_source("/src-b/dir/a%20b.txt?versionId=1"),
            Some(("src-b".into(), "dir/a b.txt".into()))
        );
        assert_eq!(parse_copy_source("bad"), None);
        let xml = r#"<Delete><Quiet>true</Quiet><Object><Key>a&amp;b.txt</Key></Object><Object><Key>c.txt</Key></Object></Delete>"#;
        let (quiet, keys) = parse_delete_objects_xml(xml).unwrap();
        assert!(quiet);
        assert_eq!(keys, vec!["a&b.txt".to_string(), "c.txt".to_string()]);
        assert!(parse_delete_objects_xml("<Delete></Delete>").is_none());
    }

    #[test]
    fn delete_checked_propagates_io_error_and_ignores_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::s3::object::open(dir.path()).unwrap();
        crate::s3::object::create_bucket(&store, "bkt").unwrap();
        // Missing object is Ok(false), never an error
        assert!(!crate::s3::object::delete_checked(&store, "bkt", "absent.txt").unwrap());
        // Directory placed at object path triggers real OS IsADirectory/EPERM error from remove_file
        std::fs::create_dir_all(dir.path().join("bkt/stuck_dir")).unwrap();
        assert!(crate::s3::object::delete_checked(&store, "bkt", "stuck_dir").is_err());
    }

    #[test]
    fn delete_batch_checked_1000_packed_keys_survives_cold_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::s3::object::open(dir.path()).unwrap();
        crate::s3::object::create_bucket(&store, "packb").unwrap();
        let mut keys = Vec::with_capacity(1000);
        for i in 0..1000usize {
            let k = format!("obj/k{i:04}.bin");
            crate::s3::object::put_packed(&store, "packb", &k, b"payload", "\"e\"", "application/octet-stream")
                .unwrap();
            keys.push(k);
        }
        let mut req = keys.clone();
        req.push("obj/missing.bin".to_string());
        let res = crate::s3::object::delete_batch_checked(&store, "packb", &req);
        assert_eq!(res.len(), 1001);
        assert!(res[..1000].iter().all(|r| matches!(r, Ok(true))));
        assert!(matches!(res[1000], Ok(false)));
        crate::s3::blob_pack::evict_registry_for_test(&store);
        drop(store);
        let reopened = crate::s3::object::open(dir.path()).unwrap();
        for k in &keys {
            assert!(crate::s3::object::head(&reopened, "packb", k).is_none());
        }
    }
}
