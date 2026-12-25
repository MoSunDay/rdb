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
