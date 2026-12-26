//! S3 front, process-level e2e tests.

mod client;
#[path = "../common/mod.rs"]
mod common;
mod fixture;
mod s3_multipart_e2e;

use client::{
    all_tags, ckpt_ids_on_disk, ckpt_ids_over_s3, push_unique, put, s3, split_response, xml_text,
};
use fixture::{dir_for, spawn_s3_node, spawn_s3_node_with_token, wait_accepting};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn bearer_token_gates_the_front() {
    let mut node = spawn_s3_node(&dir_for("auth"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    // No Authorization -> 401 AccessDenied.
    let mut sock = TcpStream::connect(&http).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("write");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = sock.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let (s, head, body) = split_response(&buf);
    assert_eq!(s, 401, "{head}");
    assert!(
        body.windows(b"AccessDenied".len())
            .any(|w| w == b"AccessDenied"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    // Right token -> 200 ListBuckets.
    let (s, _, body) = s3(&http, "GET", "/", &[], b"").await;
    assert_eq!(s, 200, "authed ListBuckets");
    assert!(
        body.windows(b"<ListAllMy".len())
            .any(|w| w == b"<ListAllMy"),
        "{}",
        String::from_utf8_lossy(&body)
    );
}

#[tokio::test]
async fn put_get_head_roundtrip() {
    let mut node = spawn_s3_node(&dir_for("roundtrip"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    let body = b"hello s3 e2e bytes";
    let (s, head, _) = put(&node, "obj/a", body).await;
    assert_eq!(s, 200, "{head:?}");
    assert!(
        head.contains("etag:"),
        "PUT must return an ETag header: {head:?}"
    );
    // GET returns the same bytes.
    let (s, _, got) = s3(&node.http, "GET", "/rdb/obj/a", &[], b"").await;
    assert_eq!(s, 200);
    assert_eq!(got, body, "GET bytes differ");
    // HEAD carries the size in Content-Length and no body.
    let (s, head, got) = s3(&node.http, "HEAD", "/rdb/obj/a", &[], b"").await;
    assert_eq!(s, 200);
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("content-length: {}", body.len())),
        "{head:?}"
    );
    assert!(got.is_empty(), "HEAD must not carry a body");
}

#[tokio::test]
async fn ranged_get() {
    let mut node = spawn_s3_node(&dir_for("range"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    let body = b"0123456789";
    let (s, head, _) = put(&node, "obj/r", body).await;
    assert_eq!(s, 200, "{head:?}");
    let (s, head, got) = s3(
        &node.http,
        "GET",
        "/rdb/obj/r",
        &[("Range", "bytes=0-2")],
        b"",
    )
    .await;
    assert_eq!(s, 206, "{head:?}");
    assert!(
        head.contains(&format!("Content-Range: bytes 0-2/{}", body.len())),
        "{head:?}"
    );
    assert_eq!(got, b"012");
    // Start past EOF is unsatisfiable.
    let (s, _, got) = s3(
        &node.http,
        "GET",
        "/rdb/obj/r",
        &[("Range", "bytes=20-")],
        b"",
    )
    .await;
    assert_eq!(s, 416);
    assert!(
        got.windows(12).any(|w| w == b"InvalidRange"),
        "{}",
        String::from_utf8_lossy(&got)
    );
}

#[tokio::test]
async fn list_objects_v2_folding_and_paging() {
    let mut node = spawn_s3_node(&dir_for("list"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    for k in ["d/1", "d/2", "e"] {
        let (s, head, _) = put(&node, k, b"x").await;
        assert_eq!(s, 200, "{head:?}");
    }
    // delimiter folding: one CommonPrefixes bucket "d/" + object "e".
    let (s, _, body) = s3(&node.http, "GET", "/rdb?list-type=2&delimiter=/", &[], b"").await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert!(
        doc.contains("<CommonPrefixes>") && doc.contains("<Prefix>d/</Prefix>"),
        "{doc}"
    );
    // prefix view: exactly the two objects under d/.
    let (s, _, body) = s3(
        &node.http,
        "GET",
        "/rdb?list-type=2&prefix=d/&delimiter=/",
        &[],
        b"",
    )
    .await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert_eq!(doc.matches("<Contents>").count(), 2, "{doc}");
    // paging at max-keys=1 via NextContinuationToken.
    let mut entries: Vec<String> = Vec::new();
    let mut token = String::new();
    for _ in 0..8 {
        let target = if token.is_empty() {
            "/rdb?list-type=2&delimiter=/&max-keys=1".to_string()
        } else {
            format!("/rdb?list-type=2&delimiter=/&max-keys=1&continuation-token={token}")
        };
        let (s, _, body) = s3(&node.http, "GET", &target, &[], b"").await;
        let doc = String::from_utf8_lossy(&body).to_string();
        assert_eq!(s, 200, "{doc}");
        entries.extend(all_tags(&doc, "Key")); // Contents objects
        if let Some(cpb) = doc
            .split("<CommonPrefixes>")
            .nth(1)
            .and_then(|r| r.split("</CommonPrefixes>").next())
        {
            entries.extend(all_tags(cpb, "Prefix")); // folded prefixes
        }
        match xml_text(&doc, "IsTruncated") {
            Some("true") => {
                token = xml_text(&doc, "NextContinuationToken")
                    .expect("next token")
                    .to_string();
            }
            _ => break,
        }
    }
    let mut sorted = entries.clone();
    sorted.sort();
    // With delimiter=/ every page folds d/1,d/2 into "d/".
    assert_eq!(sorted, ["d/", "e"], "paged entries: {entries:?}");
    // Same walk without folding pages the raw keys.
    let mut entries: Vec<String> = Vec::new();
    let mut token = String::new();
    for _ in 0..8 {
        let target = if token.is_empty() {
            "/rdb?list-type=2&max-keys=1".to_string()
        } else {
            format!("/rdb?list-type=2&max-keys=1&continuation-token={token}")
        };
        let (s, _, body) = s3(&node.http, "GET", &target, &[], b"").await;
        let doc = String::from_utf8_lossy(&body).to_string();
        assert_eq!(s, 200, "{doc}");
        entries.extend(all_tags(&doc, "Key"));
        match xml_text(&doc, "IsTruncated") {
            Some("true") => {
                token = xml_text(&doc, "NextContinuationToken")
                    .expect("next token")
                    .to_string();
            }
            _ => break,
        }
    }
    entries.sort();
    assert_eq!(entries, ["d/1", "d/2", "e"], "unfolded paged entries");
}

#[tokio::test]
async fn delete_semantics() {
    let mut node = spawn_s3_node(&dir_for("delete"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    for k in ["obj/a", "obj/b"] {
        let (s, head, _) = put(&node, k, b"v").await;
        assert_eq!(s, 200, "{head:?}");
    }
    let (s, head, _) = s3(&node.http, "DELETE", "/rdb/obj/a", &[], b"").await;
    assert_eq!(s, 204, "{head:?}");
    let (s, _, body) = s3(&node.http, "GET", "/rdb/obj/a", &[], b"").await;
    assert_eq!(s, 404);
    assert!(
        body.windows(9).any(|w| w == b"NoSuchKey"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    // deleting the same key again is still 204 (idempotent)
    let (s, _, _) = s3(&node.http, "DELETE", "/rdb/obj/a", &[], b"").await;
    assert_eq!(s, 204);
    // non-empty bucket refuses to delete
    let (s, _, body) = s3(&node.http, "DELETE", "/rdb", &[], b"").await;
    assert_eq!(s, 409);
    assert!(
        body.windows(14).any(|w| w == b"BucketNotEmpty"),
        "{}",
        String::from_utf8_lossy(&body)
    );
}

#[tokio::test]
async fn checkpoint_publisher_lands_real_files() {
    let mut node = spawn_s3_node(&dir_for("ckpt"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    // Poll the LOCAL filesystem: the publisher must drop a real
    // meta.json under <s3root>/rdb/rocksdb/<bind>/ckpt_*/.
    let ckpt_root = node.s3root.join("rdb/rocksdb").join(&node.bind);
    let deadline = Instant::now() + Duration::from_secs(20);
    let id = loop {
        let found = std::fs::read_dir(&ckpt_root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n.starts_with("ckpt_") && ckpt_root.join(n).join("meta.json").is_file());
        if let Some(id) = found {
            break id;
        }
        assert!(
            Instant::now() < deadline,
            "no checkpoint in 20s; stderr:\n{}",
            std::fs::read_to_string(&node.stderr_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // The same set is listable over the protocol face.
    let (s, _, body) = s3(
        &node.http,
        "GET",
        "/rdb?list-type=2&prefix=rocksdb/&delimiter=/",
        &[],
        b"",
    )
    .await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert!(
        doc.contains(&format!("<Prefix>rocksdb/{}/</Prefix>", node.bind)),
        "{doc}"
    );
    // meta.json decodes and points at files that really exist.
    let (s, _, body) = s3(
        &node.http,
        "GET",
        &format!("/rdb/rocksdb/{}/{}/meta.json", node.bind, id),
        &[],
        b"",
    )
    .await;
    assert_eq!(s, 200, "GET meta.json");
    let meta: serde_json::Value = serde_json::from_slice(&body).expect("meta.json json");
    assert_eq!(
        meta["node"].as_str(),
        Some(node.bind.as_str()),
        "{}",
        String::from_utf8_lossy(&body)
    );
    let files = meta["files"].as_array().expect("files array");
    assert!(!files.is_empty());
    // A listed data file (skip zero-byte ones like LOCK) really carries bytes.
    let key = files
        .iter()
        .find(|f| f["size"].as_u64().unwrap_or(0) > 0)
        .and_then(|f| f["key"].as_str())
        .expect("non-empty file key");
    let (s, _, got) = s3(&node.http, "GET", &format!("/rdb/{key}"), &[], b"").await;
    assert_eq!(s, 200, "GET {key}");
    assert!(!got.is_empty(), "checkpoint file must carry bytes");
}

// ---- checkpoint retention + content consistency ---------------------------

#[tokio::test]
async fn checkpoint_retention_prunes_and_content_matches() {
    // The fixture yaml sets no s3_checkpoint_retention, so the source
    // default applies: keep 2, sweep right after each NEW publish.
    const RETENTION: usize = 2;
    let mut node = spawn_s3_node(&dir_for("ckpt-retention"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    let ckpt_root = node.s3root.join("rdb/rocksdb").join(&node.bind);
    let deadline = Instant::now() + Duration::from_secs(30);
    // every id observed so far, on disk or over the protocol face
    let mut ever: Vec<String> = Vec::new();
    // Phase 1: the sweep only fires per publish, so wait until at
    // least RETENTION+2 distinct ids have existed (publisher tick is
    // 3s grace + 500ms interval, i.e. ~3.5s per checkpoint).
    while ever.len() < RETENTION + 2 {
        push_unique(&mut ever, &ckpt_ids_on_disk(&ckpt_root));
        push_unique(&mut ever, &ckpt_ids_over_s3(&node).await);
        assert!(
            Instant::now() < deadline,
            "only {} checkpoints in 30s; stderr:\n{}",
            ever.len(),
            std::fs::read_to_string(&node.stderr_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Phase 2: settle on a sample where disk and the protocol face
    // agree AND the sweep has landed (a set mid-upload shows up as a
    // third prefix for a few ms; such samples are simply retried).
    let (disk, listed) = loop {
        let disk = ckpt_ids_on_disk(&ckpt_root);
        let listed = ckpt_ids_over_s3(&node).await;
        push_unique(&mut ever, &disk);
        push_unique(&mut ever, &listed);
        if disk == listed && disk.len() == RETENTION {
            break (disk, listed);
        }
        assert!(
            Instant::now() < deadline,
            "retention never settled at {RETENTION}; disk {disk:?} s3 {listed:?}; stderr:\n{}",
            std::fs::read_to_string(&node.stderr_path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // Pruning is proven: RETENTION+2 ids existed, exactly the newest
    // RETENTION survive, on disk AND as published objects (one tree).
    assert_eq!(disk.len(), RETENTION, "on-disk sets: {disk:?}");
    assert_eq!(listed, disk, "published ids must mirror disk exactly");
    let mut newest_first = ever.clone();
    newest_first.sort();
    newest_first.reverse();
    let mut kept_desc = disk.clone();
    kept_desc.reverse(); // disk is age-ascending
    assert_eq!(
        &newest_first[..RETENTION],
        kept_desc.as_slice(),
        "newest {RETENTION} ids must survive: ever {ever:?}"
    );
    let pruned: Vec<&String> = ever.iter().filter(|id| !disk.contains(id)).collect();
    assert!(pruned.len() >= 2, "need pruned ids to check: {ever:?}");
    for id in &pruned {
        let target = format!("/rdb/rocksdb/{}/{id}/meta.json", node.bind);
        let (s, _, _) = s3(&node.http, "GET", &target, &[], b"").await;
        assert_eq!(s, 404, "pruned {id} must not stay downloadable");
    }
    // Content consistency: the newest set, downloaded over the S3
    // protocol, must be byte-identical to the local checkpoint dir.
    let id = disk.last().expect("newest id");
    let local_dir = ckpt_root.join(id);
    let target = format!("/rdb/rocksdb/{}/{id}/meta.json", node.bind);
    let (s, _, meta_s3) = s3(&node.http, "GET", &target, &[], b"").await;
    assert_eq!(s, 200, "GET meta.json of {id}");
    let meta_local = std::fs::read(local_dir.join("meta.json")).expect("local meta.json");
    assert_eq!(meta_s3, meta_local, "meta.json bytes must match disk");
    let meta: serde_json::Value = serde_json::from_slice(&meta_s3).expect("meta.json json");
    let files = meta["files"].as_array().expect("files array");
    assert!(files.len() >= 3, "want >= 3 files to compare: {files:?}");
    let prefix = format!("rocksdb/{}/{id}/", node.bind);
    for f in files {
        let key = f["key"].as_str().expect("file key");
        let rel = key.strip_prefix(&prefix).expect("key under ckpt set");
        let local = std::fs::read(local_dir.join(rel))
            .unwrap_or_else(|e| panic!("listed {key} missing locally: {e}"));
        let (s, _, got) = s3(&node.http, "GET", &format!("/rdb/{key}"), &[], b"").await;
        assert_eq!(s, 200, "GET {key}");
        assert_eq!(got, local, "{key} bytes must match disk");
    }
}

#[tokio::test]
async fn list_buckets_root() {
    let mut node = spawn_s3_node(&dir_for("buckets"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    // Bucket directories are created on demand; make one before listing.
    let (s, _, _) = s3(&node.http, "PUT", "/rdb", &[], b"").await;
    assert_eq!(s, 200, "CreateBucket rdb");
    let (s, _, body) = s3(&node.http, "GET", "/", &[], b"").await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert!(doc.contains("<ListAllMyBucketsResult"), "{doc}");
    assert!(doc.contains("<Name>rdb</Name>"), "buckets: {doc}");
}

#[tokio::test]
async fn mixed_case_token_authenticates() {
    let mut node = spawn_s3_node_with_token(&dir_for("authcase"), "Sec-ABC-xyz-Mixed-Case");
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    // verbatim mixed-case credential: the pre-fix code 401'd this forever
    let (s, _, _) = s3(
        &http,
        "GET",
        "/",
        &[("Authorization", "Bearer Sec-ABC-xyz-Mixed-Case")],
        b"",
    )
    .await;
    assert_eq!(s, 200, "verbatim mixed-case token must authenticate");
    // lowercase scheme + verbatim mixed-case token authenticates
    let (s, _, _) = s3(
        &http,
        "GET",
        "/",
        &[("Authorization", "bearer Sec-ABC-xyz-Mixed-Case")],
        b"",
    )
    .await;
    assert_eq!(
        s, 200,
        "case-insensitive scheme with exact token must authenticate"
    );
    // wrong-case token is rejected (constant-time exact comparison)
    let (s, _, _) = s3(
        &http,
        "GET",
        "/",
        &[("Authorization", "Bearer sec-abc-xyz-mixed-case")],
        b"",
    )
    .await;
    assert_eq!(s, 401, "wrong-case token must be rejected");
    // near-miss token stays rejected
    let (s, _, _) = s3(
        &http,
        "GET",
        "/",
        &[("Authorization", "Bearer sec-abc-xyz-mixed-caseX")],
        b"",
    )
    .await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn invalid_bucket_name_maps_to_400() {
    let mut node = spawn_s3_node(&dir_for("badbucket"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    for method in ["PUT", "DELETE", "GET", "HEAD"] {
        let (s, _, body) = s3(&http, method, "/Bad_Name", &[], b"").await;
        assert_eq!(s, 400, "{method} on an ill-formed bucket name");
        // HEAD suppresses the body (headers only); the status carries the verdict
        if method != "HEAD" {
            assert!(
                body.windows(17).any(|w| w == b"InvalidBucketName"),
                "{}",
                String::from_utf8_lossy(&body)
            );
        }
    }
}

#[tokio::test]
async fn emptied_bucket_deletes_after_nested_keys() {
    let mut node = spawn_s3_node(&dir_for("bucketdel"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    for k in ["deep/nested/a.bin", "deep/nested/b.bin"] {
        let (s, head, _) = put(&node, k, b"v").await;
        assert_eq!(s, 200, "{head:?}");
    }
    // objects still present -> 409
    let (s, _, _) = s3(&http, "DELETE", "/rdb", &[], b"").await;
    assert_eq!(s, 409);
    for k in ["deep/nested/a.bin", "deep/nested/b.bin"] {
        let (s, _, _) = s3(&http, "DELETE", &format!("/rdb/{k}"), &[], b"").await;
        assert_eq!(s, 204);
    }
    // all objects gone: the empty-dir leftover must NOT 500 anymore
    let (s, head, _) = s3(&http, "DELETE", "/rdb", &[], b"").await;
    assert_eq!(s, 204, "{head:?}");
    let (s, _, _) = s3(&http, "HEAD", "/rdb", &[], b"").await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn list_and_put_hardening() {
    let mut node = spawn_s3_node(&dir_for("keycount"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;
    for k in ["d/1", "d/2", "e"] {
        let (s, _, _) = put(&node, k, b"x").await;
        assert_eq!(s, 200);
    }
    // v2: KeyCount counts folded entries; no NextMarker in v2 replies
    let (s, _, body) = s3(
        &http,
        "GET",
        "/rdb?list-type=2&delimiter=/&max-keys=1",
        &[],
        b"",
    )
    .await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert!(doc.contains("<KeyCount>1</KeyCount>"), "{doc}");
    assert!(doc.contains("<IsTruncated>true</IsTruncated>"), "{doc}");
    assert!(!doc.contains("<NextMarker>"), "{doc}");
    // v1: NextMarker instead of a continuation token, and it pages
    let (s, _, body) = s3(&http, "GET", "/rdb?delimiter=/&max-keys=1", &[], b"").await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert_eq!(xml_text(&doc, "NextMarker"), Some("d/"), "{doc}");
    assert!(!doc.contains("<NextContinuationToken>"), "{doc}");
    let (s, _, body) = s3(&http, "GET", "/rdb?delimiter=/&marker=d/", &[], b"").await;
    let doc = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, 200, "{doc}");
    assert!(
        doc.contains("<KeyCount>1</KeyCount>") && doc.contains("<IsTruncated>false</IsTruncated>"),
        "{doc}"
    );
    // Content-Type with a bare LF is refused, never stored (response
    // head injection), and PUT without Content-Length is 411.
    let (s, _, _) = s3(
        &http,
        "PUT",
        "/rdb/evil",
        &[("Content-Type", "text/plain\nX-Injected: 1")],
        b"x",
    )
    .await;
    assert_eq!(s, 400);
    let (s, _, _) = s3(&http, "GET", "/rdb/evil", &[], b"").await;
    assert_eq!(s, 404, "poisoned object must not exist");
    let mut sock = TcpStream::connect(&http).await.expect("connect");
    let raw = format!(
        "PUT /rdb/nolen HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
        fixture::TOKEN
    );
    sock.write_all(raw.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = sock.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let (s, head, _) = split_response(&buf);
    assert_eq!(s, 411, "{head}");
    let (s, _, _) = s3(&http, "GET", "/rdb/nolen", &[], b"").await;
    assert_eq!(s, 404, "no silent empty object without Content-Length");
}

#[tokio::test]
async fn s3_security_sidecar_hidden_symlink_and_expect_auth() {
    let mut node = spawn_s3_node(&dir_for("wp1sec"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    // 1. Sidecar spoofing, .tmp staging names, hidden segments, traversal,
    //    and invalid bucket names are all rejected with 400.
    for path in [
        "/rdb/evil.s3meta.json",
        "/rdb/foo.1.tmp",
        "/rdb/.hidden",
        "/rdb/dir/.secret",
        "/rdb/../escape",
        "/Bad_Bucket/k",
    ] {
        let (s, _, body) = s3(&http, "PUT", path, &[], b"{}").await;
        assert_eq!(s, 400, "{path}: {}", String::from_utf8_lossy(&body));
    }

    // 2. Symlink escape inside bucket root is blocked on GET.
    #[cfg(unix)]
    {
        let bucket_dir = node.s3root.join("rdb");
        std::fs::create_dir_all(&bucket_dir).expect("mkdir bucket");
        let link = bucket_dir.join("escape");
        std::os::unix::fs::symlink("/etc/hostname", &link).expect("create symlink");
        let (s, _, body) = s3(&http, "GET", "/rdb/escape", &[], b"").await;
        assert!(
            s == 400 || s == 403 || s == 404,
            "symlink read must be denied, got {s}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    // 3. Unauthenticated PUT with `Expect: 100-continue` must return 401
    //    immediately without sending an interim `100 Continue`.
    let mut sock = TcpStream::connect(&http).await.expect("connect");
    sock.write_all(
        b"PUT /rdb/unauth HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
    )
    .await
    .expect("write");
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), sock.read_to_end(&mut raw)).await;
    let text = String::from_utf8_lossy(&raw);
    assert!(
        !text.contains("100 Continue"),
        "unauth PUT must never receive 100 Continue: {text}"
    );
    assert!(text.starts_with("HTTP/1.1 401"), "{text}");
}

#[tokio::test]
async fn content_md5_and_conditional_headers() {
    let mut node = spawn_s3_node(&dir_for("md5-cond"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    // Invalid base64 Content-MD5 -> 400 InvalidDigest
    let (st, _, body) = s3(
        &http,
        "PUT",
        "/rdb/chk/bad-b64",
        &[("Content-MD5", "not-valid-md5")],
        b"hello",
    )
    .await;
    assert_eq!(st, 400);
    assert!(String::from_utf8_lossy(&body).contains("InvalidDigest"));

    // Valid base64 length but wrong digest -> 400 BadDigest (object must not commit)
    let (st, _, body) = s3(
        &http,
        "PUT",
        "/rdb/chk/mismatch",
        &[("Content-MD5", "AAAAAAAAAAAAAAAAAAAAAA==")],
        b"hello",
    )
    .await;
    assert_eq!(st, 400);
    assert!(String::from_utf8_lossy(&body).contains("BadDigest"));
    let (st, _, _) = s3(&http, "HEAD", "/rdb/chk/mismatch", &[], b"").await;
    assert_eq!(st, 404, "failed BadDigest must not commit object");

    // Correct Content-MD5 of "hello" (XUFAKrxLKna5cZ2REBfFkg==) -> 200 OK
    let (st, head, _) = s3(
        &http,
        "PUT",
        "/rdb/chk/ok",
        &[("Content-MD5", "XUFAKrxLKna5cZ2REBfFkg==")],
        b"hello",
    )
    .await;
    assert_eq!(st, 200, "{head}");
    let etag = head
        .lines()
        .find_map(|l| l.strip_prefix("etag:").or_else(|| l.strip_prefix("ETag:")))
        .expect("etag header")
        .trim()
        .to_string();

    // If-None-Match matching ETag -> 304 Not Modified (empty body)
    let (st, _, body) = s3(
        &http,
        "GET",
        "/rdb/chk/ok",
        &[("If-None-Match", &etag)],
        b"",
    )
    .await;
    assert_eq!(st, 304);
    assert!(body.is_empty());

    // If-Match mismatch -> 412 PreconditionFailed
    let (st, _, body) = s3(
        &http,
        "GET",
        "/rdb/chk/ok",
        &[("If-Match", "\"deadbeef\"")],
        b"",
    )
    .await;
    assert_eq!(st, 412);
    assert!(String::from_utf8_lossy(&body).contains("PreconditionFailed"));

    // Unsatisfiable Range -> 416 with RFC Content-Range: bytes */5
    let (st, head, _) = s3(
        &http,
        "GET",
        "/rdb/chk/ok",
        &[("Range", "bytes=99-120")],
        b"",
    )
    .await;
    assert_eq!(st, 416);
    assert!(
        head.to_ascii_lowercase()
            .contains("content-range: bytes */5"),
        "expected Content-Range: bytes */5, got: {head}"
    );
}

#[tokio::test]
async fn s3_http11_keep_alive_reuses_single_connection() {
    let mut node = spawn_s3_node(&dir_for("keepalive"));
    let http = node.http.clone();
    wait_accepting(&mut node, &http, "s3 http").await;

    let mut sock = TcpStream::connect(&http).await.expect("connect");
    let mut buf = Vec::new();
    async fn read_one(sock: &mut TcpStream, buf: &mut Vec<u8>, is_head: bool) -> (u16, String, Vec<u8>) {
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = sock.read(&mut tmp).await.expect("read head");
            assert!(n > 0, "unexpected EOF while reading keep-alive response head");
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .expect("status");
        let clen: usize = if is_head {
            0
        } else {
            head.lines()
                .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0)
        };
        buf.drain(..head_end + 4);
        while buf.len() < clen {
            let n = sock.read(&mut tmp).await.expect("read body");
            assert!(n > 0, "unexpected EOF while reading keep-alive body");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body: Vec<u8> = buf.drain(..clen).collect();
        (status, head, body)
    }

    let payload = b"keep-alive-payload-15-3";
    let put_req = format!(
        "PUT /rdb/ka.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
        fixture::TOKEN,
        payload.len()
    );
    sock.write_all(put_req.as_bytes()).await.unwrap();
    sock.write_all(payload).await.unwrap();
    let (st, h, _) = read_one(&mut sock, &mut buf, false).await;
    assert_eq!(st, 200, "{h}");
    assert!(h.to_ascii_lowercase().contains("connection: keep-alive"), "{h}");

    let head_req = format!(
        "HEAD /rdb/ka.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\r\n",
        fixture::TOKEN
    );
    sock.write_all(head_req.as_bytes()).await.unwrap();
    let (st, h, body) = read_one(&mut sock, &mut buf, true).await;
    assert_eq!(st, 200, "{h}");
    assert!(body.is_empty());
    assert!(h.to_ascii_lowercase().contains("connection: keep-alive"), "{h}");

    let get_req = format!(
        "GET /rdb/ka.bin HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        fixture::TOKEN
    );
    sock.write_all(get_req.as_bytes()).await.unwrap();
    let (st, h, body) = read_one(&mut sock, &mut buf, false).await;
    assert_eq!(st, 200, "{h}");
    assert_eq!(body.as_slice(), payload);
    assert!(h.to_ascii_lowercase().contains("connection: close"), "{h}");
}
