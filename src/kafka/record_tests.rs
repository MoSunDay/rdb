use super::*;

#[test]
fn crc32c_reference_vectors() {
    // RFC 3720 / iSCSI check value.
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0x0000_0000);
    assert_eq!(crc32c(b"a"), 0xC1D0_4330);
    assert_eq!(crc32c(b"abcdefgh"), 0x0A94_21B7);
}

/// Simple string/string convenience over [`build_batch`].
fn simple(records: &[(&str, &str)]) -> Vec<u8> {
    build_batch(
        7,
        1000,
        &records
            .iter()
            .map(|(k, v)| BatchRecord {
                timestamp_delta: 0,
                key: Some(k.as_bytes()),
                value: Some(v.as_bytes()),
                headers: vec![],
            })
            .collect::<Vec<_>>(),
    )
}

#[test]
fn parses_and_verifies_a_v2_batch() {
    let buf = simple(&[("k0", "hello"), ("k1", "world")]);
    let batch = parse_batch(&buf).expect("batch parses");
    assert_eq!(batch.base_offset, 7);
    assert_eq!(batch.partition_leader_epoch, 0);
    assert_eq!(batch.records.len(), 2);
    assert_eq!(batch.records[0].key.as_deref(), Some(&b"k0"[..]));
    assert_eq!(batch.records[1].value.as_deref(), Some(&b"world"[..]));
    assert_eq!(batch.records[1].offset_delta, 1);
}

#[test]
fn rejects_corrupt_crc_and_bad_magic() {
    let mut buf = simple(&[("k", "v")]);
    buf[17] ^= 1; // CRC byte 0 (after baseOffset+length+epoch+magic)
    assert!(parse_batch(&buf).unwrap_err().contains("crc mismatch"));
    let mut bad_magic = simple(&[]);
    bad_magic[16] = 1; // magic byte position: 8+4+4 = 16
    assert!(parse_batch(&bad_magic).unwrap_err().contains("magic"));
    let truncated = &simple(&[("k", "v")])[..10];
    assert!(parse_batch(truncated).unwrap_err().contains("truncated"));
}

#[test]
fn build_batch_roundtrip_full_shape() {
    // Multi record, null key, tombstone value, headers incl. null.
    let buf = build_batch(
        42,
        5_000,
        &[
            BatchRecord {
                timestamp_delta: 0,
                key: Some(b"kk"),
                value: Some(b"vv"),
                headers: vec![],
            },
            BatchRecord {
                timestamp_delta: 7,
                key: None,
                value: None,
                headers: vec![(&b"h1"[..], Some(&b"x"[..])), (&b"h2"[..], None)],
            },
        ],
    );
    let b = parse_batch(&buf).expect("roundtrip parses");
    assert_eq!(b.base_offset, 42);
    assert_eq!(b.last_offset_delta, 1);
    assert_eq!(b.first_timestamp, 5_000);
    assert_eq!(b.max_timestamp, 5_007);
    assert_eq!(b.records.len(), 2);
    assert_eq!(b.records[0].key.as_deref(), Some(&b"kk"[..]));
    assert_eq!(b.records[1].key, None);
    assert_eq!(b.records[1].value, None, "tombstone survives");
    assert_eq!(
        b.records[1].headers,
        vec![
            (b"h1".to_vec(), Some(b"x".to_vec())),
            (b"h2".to_vec(), None)
        ]
    );
    // An empty batch is legal on the wire.
    let empty = build_batch(0, 1, &[]);
    assert_eq!(parse_batch(&empty).unwrap().records.len(), 0);
}

#[test]
fn header_names_round_trip_as_raw_bytes() {
    // A name the protocol calls UTF-8 but the wire never checks:
    // invalid-UTF-8 bytes must survive encode -> parse exactly
    // (no lossy transcoding, no U+FFFD substitution). The third
    // name is a valid multi-byte UTF-8 sequence (kept as bytes).
    let names: Vec<Vec<u8>> = vec![
        b"\xffname".to_vec(),
        b"a\xffb".to_vec(),
        b"\xe8\xb7\x9f".to_vec(),
    ];
    let headers: Vec<(&[u8], Option<&[u8]>)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                n.as_slice(),
                if i == 1 { None } else { Some(&b"\x00\xff"[..]) },
            )
        })
        .collect();
    let buf = build_batch(
        0,
        1,
        &[BatchRecord {
            timestamp_delta: 0,
            key: None,
            value: Some(b"v"),
            headers: headers.clone(),
        }],
    );
    let b = parse_batch(&buf).expect("batch parses");
    let back: Vec<(Vec<u8>, Option<Vec<u8>>)> = b.records[0]
        .headers
        .iter()
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect();
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> = headers
        .into_iter()
        .map(|(n, v)| (n.to_vec(), v.map(|b| b.to_vec())))
        .collect();
    assert_eq!(back, want, "header names byte-exact, order kept");
}
