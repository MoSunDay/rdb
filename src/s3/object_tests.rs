use super::*;

fn store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = open(dir.path()).expect("open");
    (dir, s)
}

fn put(store: &ObjectStore, bucket: &str, key: &str, bytes: &[u8]) -> PutResult {
    let src = store.root.join("src.tmp");
    fs::write(&src, bytes).expect("src");
    let r = put_file(store, bucket, key, &src, "text/plain").expect("put");
    let _ = fs::remove_file(&src);
    r
}

#[test]
fn bucket_and_key_validation() {
    assert!(valid_bucket_name("a") && valid_bucket_name("rdb.check-1"));
    for bad in [
        "",
        "-a",
        "a-",
        ".a",
        "a.",
        "A",
        "a_b",
        "a/b",
        &"x".repeat(64),
    ] {
        assert!(!valid_bucket_name(bad), "{bad:?}");
    }
    assert!(valid_key("a/b/c.txt"));
    for bad in [
        "",
        "/a",
        "a/",
        "a//b",
        "a/./b",
        "a/../b",
        "a\0b",
        "a\\b",
        ".hidden",
        "dir/.hidden",
        "foo.s3meta.json",
        "dir/foo.1.tmp",
        &"k".repeat(1025),
    ] {
        assert!(!valid_key(bad), "{bad:?}");
    }
    assert!(object_path(&store().1, "b", "../x").is_none());
}

#[test]
fn list_folds_delimiters_and_truncates() {
    let (_dir, s) = store();
    put(&s, "b", "a.txt", b"a");
    put(&s, "b", "dir/1.txt", b"1");
    put(&s, "b", "dir/2.txt", b"22");
    put(&s, "b", "dirx/3.txt", b"3");
    put(&s, "b", "z.txt", b"z");
    let page = list(&s, "b", "", "/", 100).expect("list");
    let keys: Vec<&str> = page.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["a.txt", "z.txt"]);
    assert_eq!(page.common_prefixes, ["dir/", "dirx/"]);
    assert!(!page.truncated);
    // next_after = the LAST entry; z.txt sorts after the prefixes.
    assert_eq!(page.next_after.as_deref(), Some("z.txt"));
    let p1 = list(&s, "b", "", "/", 1).expect("list");
    assert_eq!(p1.objects[0].key, "a.txt");
    assert!(p1.truncated);
    assert_eq!(p1.next_after.as_deref(), Some("a.txt"));
    let p2 = list(&s, "b", "", "/", 3).expect("list");
    assert!(p2.truncated);
    assert_eq!(p2.next_after.as_deref(), Some("dirx/"));
    let p3 = list(&s, "b", "dir/", "", 100).expect("list");
    let keys: Vec<&str> = p3.objects.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["dir/1.txt", "dir/2.txt"]);
    assert!(p3.common_prefixes.is_empty());
    let p0 = list(&s, "b", "", "/", 0).expect("list");
    assert!(p0.objects.is_empty() && !p0.truncated);
}

#[test]
fn put_is_atomic_and_leaves_sidecar() {
    let (dir, s) = store();
    let r = put(&s, "b", "nested/obj.bin", b"hello");
    assert_eq!(r.size, 5);
    let mut hasher = Md5::new();
    hasher.update(b"hello");
    assert_eq!(r.etag, format!("\"{}\"", hex::encode(hasher.finalize())));
    let obj = dir.path().join("b/nested/obj.bin");
    assert!(obj.is_file() && dir.path().join("b/nested/obj.bin.s3meta.json").is_file());
    let meta = head(&s, "b", "nested/obj.bin").expect("head");
    assert_eq!(meta.etag, r.etag);
    assert_eq!(meta.content_type, "text/plain");
    assert!(delete(&s, "b", "nested/obj.bin"));
    assert!(!obj.is_file() && !dir.path().join("b/nested/obj.bin.s3meta.json").exists());
    assert!(head(&s, "b", "nested/obj.bin").is_none());
    // object without any sidecar degrades to the size-mtime etag
    fs::write(dir.path().join("b/raw.bin"), b"xyz").expect("raw");
    let meta = head(&s, "b", "raw.bin").expect("fallback head");
    assert_eq!(meta.content_type, "application/octet-stream");
    assert!(meta.etag.starts_with("\"3-"));
}

#[test]
fn emptied_bucket_deletes_despite_dir_leftovers() {
    let (dir, s) = store();
    create_bucket(&s, "b").expect("create");
    put(&s, "b", "x/y/z.bin", b"v");
    assert!(delete(&s, "b", "x/y/z.bin"));
    // empty parents were pruned: only the bucket dir remains
    assert!(!dir.path().join("b/x").exists());
    delete_bucket(&s, "b").expect("emptied bucket deletes");
    assert!(!dir.path().join("b").exists());
    // crash-style leftovers (empty dir tree + stray sidecar, no
    // objects) are swept away with the tree
    create_bucket(&s, "b").expect("recreate");
    fs::create_dir_all(dir.path().join("b/orphan/dir")).expect("orphan dirs");
    fs::write(dir.path().join("b/stray.s3meta.json"), "{}").expect("stray sidecar");
    delete_bucket(&s, "b").expect("leftovers swept");
    // a real object still refuses the delete
    create_bucket(&s, "b").expect("recreate");
    put(&s, "b", "keep.bin", b"v");
    assert_eq!(
        delete_bucket(&s, "b").unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
}
