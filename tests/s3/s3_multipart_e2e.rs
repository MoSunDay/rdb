//! S3 Multipart Upload full-protocol end-to-end tests (`13-4`):
//! CreateMultipartUpload -> ListMultipartUploads -> UploadPart (with Content-MD5
//! valid + BadDigest rejection) -> ListParts -> CompleteMultipartUpload ->
//! GET byte-for-byte + composite ETag verification -> staging cleanup ->
//! AbortMultipartUpload -> path-traversal uploadId rejection.

use md5::{Digest, Md5};

use crate::client::{s3, xml_text};
use crate::fixture::{dir_for, spawn_s3_node, wait_accepting};

fn b64_encode_16(b: [u8; 16]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(24);
    for chunk in b.chunks(3) {
        let a = chunk[0] as usize;
        let x = if chunk.len() > 1 { chunk[1] as usize } else { 0 };
        let y = if chunk.len() > 2 { chunk[2] as usize } else { 0 };
        out.push(T[a >> 2] as char);
        out.push(T[((a & 3) << 4) | (x >> 4)] as char);
        out.push(if chunk.len() > 1 { T[((x & 0xf) << 2) | (y >> 6)] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[y & 0x3f] as char } else { '=' });
    }
    out
}

fn header_val(head: &str, name: &str) -> Option<String> {
    let needle = format!("{}:", name.to_ascii_lowercase());
    head.lines().find_map(|line| {
        let lower = line.to_ascii_lowercase();
        lower
            .starts_with(&needle)
            .then(|| line[needle.len()..].trim().to_string())
    })
}

#[tokio::test]
async fn s3_multipart_full_lifecycle_and_security() {
    let dir = dir_for("multipart");
    let mut node = spawn_s3_node(&dir);
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    // 0. CreateMultipartUpload on missing bucket -> 404 NoSuchBucket, then create bucket /rdb
    let (st, _, body) = s3(&http, "POST", "/no-such-bkt/k?uploads", &[], b"").await;
    assert_eq!(st, 404, "missing bucket: {}", String::from_utf8_lossy(&body));
    let (st, _, _) = s3(&http, "PUT", "/rdb", &[], b"").await;
    assert!(st == 200 || st == 409, "create bucket /rdb failed: {st}");

    // 1. CreateMultipartUpload
    let (st, _, body) = s3(
        &http,
        "POST",
        "/rdb/mp/assembled.bin?uploads",
        &[("Content-Type", "application/octet-stream")],
        b"",
    )
    .await;
    assert_eq!(st, 200, "create multipart: {}", String::from_utf8_lossy(&body));
    let xml_str = String::from_utf8_lossy(&body);
    let upload_id = xml_text(&xml_str, "UploadId").expect("UploadId in XML");
    assert!(upload_id.starts_with("mp-"), "unexpected uploadId: {upload_id}");

    // 2. ListMultipartUploads shows active upload
    let (st, _, body) = s3(&http, "GET", "/rdb?uploads&prefix=mp/", &[], b"").await;
    assert_eq!(st, 200);
    let list_xml = String::from_utf8_lossy(&body);
    assert!(list_xml.contains(upload_id), "{list_xml}");
    assert!(list_xml.contains("mp/assembled.bin"), "{list_xml}");

    // 3. UploadPart with bad Content-MD5 is rejected (400 BadDigest)
    let bad_md5 = b64_encode_16([0u8; 16]);
    let (st, _, body) = s3(
        &http,
        "PUT",
        &format!("/rdb/mp/assembled.bin?partNumber=1&uploadId={upload_id}"),
        &[("Content-MD5", &bad_md5)],
        b"bad-digest-payload",
    )
    .await;
    assert_eq!(st, 400, "expected BadDigest: {}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("BadDigest"));

    // 4. Upload 2 x 1 MiB parts with valid Content-MD5
    let p1 = vec![b'A'; 1024 * 1024];
    let p2 = vec![b'B'; 1024 * 1024];
    let p1_md5 = b64_encode_16(Md5::digest(&p1).into());
    let p2_md5 = b64_encode_16(Md5::digest(&p2).into());

    let (st, h1, _) = s3(
        &http,
        "PUT",
        &format!("/rdb/mp/assembled.bin?partNumber=1&uploadId={upload_id}"),
        &[("Content-MD5", &p1_md5)],
        &p1,
    )
    .await;
    assert_eq!(st, 200, "part 1 failed: {h1}");
    let etag1 = header_val(&h1, "etag").expect("part 1 etag");

    let (st, h2, _) = s3(
        &http,
        "PUT",
        &format!("/rdb/mp/assembled.bin?partNumber=2&uploadId={upload_id}"),
        &[("Content-MD5", &p2_md5)],
        &p2,
    )
    .await;
    assert_eq!(st, 200, "part 2 failed: {h2}");
    let etag2 = header_val(&h2, "etag").expect("part 2 etag");

    // 5. ListParts returns both parts in ascending order
    let (st, _, body) = s3(
        &http,
        "GET",
        &format!("/rdb/mp/assembled.bin?uploadId={upload_id}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let lp_xml = String::from_utf8_lossy(&body);
    assert!(lp_xml.contains("<PartNumber>1</PartNumber>"), "{lp_xml}");
    assert!(lp_xml.contains("<PartNumber>2</PartNumber>"), "{lp_xml}");

    // 6. CompleteMultipartUpload
    let comp_xml = format!(
        "<CompleteMultipartUpload>\
         <Part><PartNumber>1</PartNumber><ETag>{etag1}</ETag></Part>\
         <Part><PartNumber>2</PartNumber><ETag>{etag2}</ETag></Part>\
         </CompleteMultipartUpload>"
    );
    let (st, hc, body) = s3(
        &http,
        "POST",
        &format!("/rdb/mp/assembled.bin?uploadId={upload_id}"),
        &[("Content-Type", "application/xml")],
        comp_xml.as_bytes(),
    )
    .await;
    assert_eq!(st, 200, "complete failed: {}", String::from_utf8_lossy(&body));
    let comp_etag = header_val(&hc, "etag").expect("composite etag");
    assert!(comp_etag.ends_with("-2\""), "expected S3 -2 etag, got {comp_etag}");

    // 7. GET verifies full 2 MiB exact bytes
    let (st, _, got) = s3(&http, "GET", "/rdb/mp/assembled.bin", &[], b"").await;
    assert_eq!(st, 200);
    assert_eq!(got.len(), 2 * 1024 * 1024);
    assert!(got[..1024 * 1024].iter().all(|&b| b == b'A'));
    assert!(got[1024 * 1024..].iter().all(|&b| b == b'B'));

    // 8. Staging cleaned up: ListParts now 404 NoSuchUpload
    let (st, _, _) = s3(
        &http,
        "GET",
        &format!("/rdb/mp/assembled.bin?uploadId={upload_id}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 404, "completed upload staging must be cleaned up");

    // 9. AbortMultipartUpload cleans up staging and returns 204
    let (st, _, body) = s3(&http, "POST", "/rdb/mp/abort.bin?uploads", &[], b"").await;
    assert_eq!(st, 200);
    let abort_xml = String::from_utf8_lossy(&body);
    let abort_id = xml_text(&abort_xml, "UploadId").expect("abort id").to_string();
    let (st, _, _) = s3(
        &http,
        "DELETE",
        &format!("/rdb/mp/abort.bin?uploadId={abort_id}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 204);
    let (st, _, _) = s3(
        &http,
        "GET",
        &format!("/rdb/mp/abort.bin?uploadId={abort_id}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 404);

    // 10. Path traversal uploadId must be rejected cleanly (404 NoSuchUpload, no 500)
    let (st, _, body) = s3(
        &http,
        "GET",
        "/rdb/mp/assembled.bin?uploadId=..%2F..%2Fetc%2Fpasswd",
        &[],
        b"",
    )
    .await;
    assert_eq!(st, 404, "traversal must be rejected: {}", String::from_utf8_lossy(&body));
}


async fn send_chunked(http: &str, method: &str, path: &str, chunks: &[&[u8]]) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let mut sock = TcpStream::connect(http).await.expect("connect s3");
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
        crate::fixture::TOKEN
    )
    .into_bytes();
    for c in chunks {
        raw.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        raw.extend_from_slice(c);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"0\r\n\r\n");
    sock.write_all(&raw).await.expect("write chunked");
    let mut resp = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = sock.read(&mut buf).await {
        if n == 0 {
            break;
        }
        resp.extend_from_slice(&buf[..n]);
    }
    crate::client::split_response(&resp)
}

#[tokio::test]
async fn s3_chunked_put_multipart_sdk_xml_and_delete_bucket_cleanup() {
    let dir = dir_for("s3_hardening_14_2");
    let mut node = spawn_s3_node(&dir);
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    let (st, _, _) = s3(&http, "PUT", "/chunkbkt", &[], b"").await;
    assert_eq!(st, 200);

    // 1. Chunked PUT object
    let (st, h, body) = send_chunked(&http, "PUT", "/chunkbkt/stream.bin", &[b"hello ", b"chunked ", b"s3!"]).await;
    assert_eq!(st, 200, "chunked put: {h} {}", String::from_utf8_lossy(&body));
    let (st, _, got) = s3(&http, "GET", "/chunkbkt/stream.bin", &[], b"").await;
    assert_eq!(st, 200);
    assert_eq!(got, b"hello chunked s3!");

    // 2. Chunked UploadPart + SDK namespaced/attributed CompleteMultipartUpload XML
    let (st, _, body) = s3(&http, "POST", "/chunkbkt/mp.bin?uploads", &[], b"").await;
    assert_eq!(st, 200);
    let init_xml = String::from_utf8_lossy(&body);
    let uid = xml_text(&init_xml, "UploadId").expect("uid").to_string();

    let (st, hp, _) = send_chunked(
        &http,
        "PUT",
        &format!("/chunkbkt/mp.bin?partNumber=1&uploadId={uid}"),
        &[b"PART1-", b"CHUNKED"],
    )
    .await;
    assert_eq!(st, 200, "chunked part: {hp}");
    let etag1 = header_val(&hp, "etag").expect("part1 etag");

    let sdk_xml = format!(
        "<s3:CompleteMultipartUpload xmlns:s3=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <s3:Part xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
         <s3:PartNumber> 1 </s3:PartNumber><s3:ETag>{etag1}</s3:ETag>\
         </s3:Part></s3:CompleteMultipartUpload>"
    );
    let (st, _, cbody) = send_chunked(
        &http,
        "POST",
        &format!("/chunkbkt/mp.bin?uploadId={uid}"),
        &[sdk_xml.as_bytes()],
    )
    .await;
    assert_eq!(st, 200, "sdk xml complete: {}", String::from_utf8_lossy(&cbody));
    let (st, _, got) = s3(&http, "GET", "/chunkbkt/mp.bin", &[], b"").await;
    assert_eq!(st, 200);
    assert_eq!(got, b"PART1-CHUNKED");

    // 3. Delete bucket cleans up orphaned .multipart/<bucket> directory
    let (st, _, _) = s3(&http, "POST", "/chunkbkt/abandoned.bin?uploads", &[], b"").await;
    assert_eq!(st, 200);
    let mp_dir = std::path::Path::new(&dir).join("s3data").join(".multipart").join("chunkbkt");
    assert!(mp_dir.exists(), "expected staging dir before bucket delete");

    let (st, _, _) = s3(&http, "DELETE", "/chunkbkt/stream.bin", &[], b"").await;
    assert_eq!(st, 204);
    let (st, _, _) = s3(&http, "DELETE", "/chunkbkt/mp.bin", &[], b"").await;
    assert_eq!(st, 204);
    let (st, _, _) = s3(&http, "DELETE", "/chunkbkt", &[], b"").await;
    assert_eq!(st, 204);
    assert!(!mp_dir.exists(), "delete_bucket must clean .multipart/<bucket>");
}

#[tokio::test]
async fn s3_copy_object_delete_objects_preconditions_and_bad_digest_cleanup_e2e() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = dir_for("s3_ops_ext_16_2");
    let mut node = spawn_s3_node(&dir);
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    let (st, _, _) = s3(&http, "PUT", "/srcbkt", &[], b"").await;
    assert_eq!(st, 200);
    let (st, _, _) = s3(&http, "PUT", "/dstbkt", &[], b"").await;
    assert_eq!(st, 200);

    // 1. PUT object + conditional write If-None-Match: * must fail with 412.
    let (st, h1, _) = s3(
        &http,
        "PUT",
        "/srcbkt/orig.txt",
        &[("Content-Type", "text/plain")],
        b"hello-copy-source",
    )
    .await;
    assert_eq!(st, 200);
    let etag = header_val(&h1, "etag").expect("etag");

    let (st, _, _) = s3(
        &http,
        "PUT",
        "/srcbkt/orig.txt",
        &[("If-None-Match", "*")],
        b"overwrite-blocked",
    )
    .await;
    assert_eq!(st, 412, "PUT If-None-Match: * on existing object must return 412");

    // 2. HEAD preconditions: If-None-Match match -> 304, If-Match mismatch -> 412.
    let (st, _, _) = s3(
        &http,
        "HEAD",
        "/srcbkt/orig.txt",
        &[("If-None-Match", etag.as_str())],
        b"",
    )
    .await;
    assert_eq!(st, 304, "HEAD If-None-Match matching ETag must return 304");
    let (st, _, _) = s3(
        &http,
        "HEAD",
        "/srcbkt/orig.txt",
        &[("If-Match", "\"deadbeef\"")],
        b"",
    )
    .await;
    assert_eq!(st, 412, "HEAD If-Match mismatch must return 412");

    // 3. CopyObject WITHOUT Content-Length header (raw HTTP/1.1 PUT with x-amz-copy-source).
    {
        let mut s = tokio::net::TcpStream::connect(&http).await.unwrap();
        let req = format!(
            "PUT /dstbkt/copied.txt HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nx-amz-copy-source: /srcbkt/orig.txt\r\nx-amz-metadata-directive: REPLACE\r\nContent-Type: text/csv\r\nConnection: close\r\n\r\n",
            crate::fixture::TOKEN
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let txt = String::from_utf8_lossy(&raw);
        assert!(txt.starts_with("HTTP/1.1 200"), "CopyObject response: {txt}");
        assert!(txt.contains("<CopyObjectResult"), "expected CopyObjectResult XML: {txt}");
    }
    let (st, h_cp, body_cp) = s3(&http, "GET", "/dstbkt/copied.txt", &[], b"").await;
    assert_eq!(st, 200);
    assert_eq!(body_cp, b"hello-copy-source");
    assert_eq!(header_val(&h_cp, "content-type").as_deref(), Some("text/csv"));

    // 3b. CopyObject self-copy: without REPLACE -> 400 InvalidRequest; with REPLACE -> 200 & updated Content-Type.
    let (st, _, err_self) = s3(
        &http,
        "PUT",
        "/dstbkt/copied.txt",
        &[("x-amz-copy-source", "/dstbkt/copied.txt")],
        b"",
    )
    .await;
    assert_eq!(st, 400, "self-copy without REPLACE must return 400: {}", String::from_utf8_lossy(&err_self));
    assert!(String::from_utf8_lossy(&err_self).contains("InvalidRequest"));

    let (st, _, ok_self) = s3(
        &http,
        "PUT",
        "/dstbkt/copied.txt",
        &[
            ("x-amz-copy-source", "/dstbkt/copied.txt"),
            ("x-amz-metadata-directive", "REPLACE"),
            ("Content-Type", "application/json"),
        ],
        b"",
    )
    .await;
    assert_eq!(st, 200, "self-copy with REPLACE must succeed: {}", String::from_utf8_lossy(&ok_self));
    let (st, h_self, _) = s3(&http, "HEAD", "/dstbkt/copied.txt", &[], b"").await;
    assert_eq!(st, 200);
    assert_eq!(header_val(&h_self, "content-type").as_deref(), Some("application/json"));

    // 4. DeleteObjects batch XML delete + meta_cache invalidation check.
    let (st, _, _) = s3(&http, "PUT", "/srcbkt/second.txt", &[], b"two").await;
    assert_eq!(st, 200);
    let del_xml = br#"<?xml version="1.0" encoding="UTF-8"?><Delete><Object><Key>orig.txt</Key></Object><Object><Key>second.txt</Key></Object></Delete>"#;
    let (st, _, del_body) = s3(&http, "POST", "/srcbkt?delete", &[], del_xml).await;
    assert_eq!(st, 200, "DeleteObjects: {}", String::from_utf8_lossy(&del_body));
    let del_txt = String::from_utf8_lossy(&del_body);
    assert!(del_txt.contains("<Deleted><Key>orig.txt</Key></Deleted>"));
    assert!(del_txt.contains("<Deleted><Key>second.txt</Key></Deleted>"));
    let (st, _, _) = s3(&http, "HEAD", "/srcbkt/orig.txt", &[], b"").await;
    assert_eq!(st, 404, "deleted object must be evicted from meta_cache");
    let (st, _, _) = s3(&http, "GET", "/srcbkt/second.txt", &[], b"").await;
    assert_eq!(st, 404);

    // 5. Streaming PUT (> 256KB) with mismatched Content-MD5 -> 400 BadDigest and ZERO .tmp left.
    let big = vec![b'X'; 300 * 1024];
    let (st, _, err_body) = s3(
        &http,
        "PUT",
        "/dstbkt/big_bad.bin",
        &[("Content-MD5", "AAAAAAAAAAAAAAAAAAAAAA==")],
        &big,
    )
    .await;
    assert_eq!(st, 400, "BadDigest: {}", String::from_utf8_lossy(&err_body));
    let bkt_dir = std::path::Path::new(&dir).join("s3data").join("dstbkt");
    let leftover_tmps: Vec<_> = std::fs::read_dir(&bkt_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty(), "BadDigest leaked tmp files: {leftover_tmps:?}");
}
