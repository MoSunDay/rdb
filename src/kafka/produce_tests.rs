//! Unit tests for `kafka::produce`: the record->field-pair map, the
//! RecordBatch parse-error -> Kafka error-code classification, and the
//! full v2 request round against an in-process store (base_offset,
//! field pairs landing, meta len, acks=0 no-response).

use crate::store::WriteBatch;

use crate::hash;
use crate::kafka::errors;
use crate::kafka::frame::{put_array_len, put_i16, put_i32, put_string, Reader};
use crate::kafka::produce::{classify_parse_err, handle_produce, record_fields};
use crate::kafka::record::Record;
use crate::lite::model;
use crate::store::ops;

fn rec(key: Option<&[u8]>, value: Option<&[u8]>, headers: Vec<(&[u8], Option<&[u8]>)>) -> Record {
    Record {
        timestamp_delta: 0,
        offset_delta: 0,
        key: key.map(|k| k.to_vec()),
        value: value.map(|v| v.to_vec()),
        headers: headers
            .into_iter()
            .map(|(n, v)| (n.to_vec(), v.map(|b| b.to_vec())))
            .collect(),
    }
}

#[test]
fn field_pair_map() {
    let kv = record_fields(&rec(Some(b"k"), Some(b"v"), vec![]));
    assert_eq!(
        kv,
        vec![
            (b"k".to_vec(), b"k".to_vec()),
            (b"v".to_vec(), b"v".to_vec())
        ]
    );
    // key null, no headers: 1 pair
    assert_eq!(
        record_fields(&rec(None, Some(b"v"), vec![])),
        vec![(b"v".to_vec(), b"v".to_vec())]
    );
    // empty value (NOT a tombstone): ("v", b"")
    assert_eq!(
        record_fields(&rec(None, Some(b""), vec![])),
        vec![(b"v".to_vec(), Vec::new())]
    );
    // tombstone: ("__null__", b"")
    assert_eq!(
        record_fields(&rec(None, None, vec![])),
        vec![(b"__null__".to_vec(), Vec::new())]
    );
    // tombstone with a key: k pair + __null__ slot
    assert_eq!(
        record_fields(&rec(Some(b"k"), None, vec![])),
        vec![
            (b"k".to_vec(), b"k".to_vec()),
            (b"__null__".to_vec(), Vec::new())
        ]
    );
    // headers: k + v + h (2 pairs when the key is null); names are
    // hex-encoded in the stored JSON so arbitrary bytes round-trip.
    let h = record_fields(&rec(
        Some(b"k"),
        Some(b"v"),
        vec![(&b"h1"[..], Some(&b"x"[..])), (&b"h2"[..], None)],
    ));
    assert_eq!(h.len(), 3);
    assert_eq!(h[2].0, b"h".to_vec());
    assert_eq!(
        String::from_utf8_lossy(&h[2].1),
        r#"[{"x":"6831","v":"78"},{"x":"6832","v":null}]"#
    );
    let h2 = record_fields(&rec(None, Some(b"v"), vec![(&b"only"[..], None)]));
    assert_eq!(h2.len(), 2);
    assert_eq!(
        String::from_utf8_lossy(&h2[1].1),
        r#"[{"x":"6f6e6c79","v":null}]"#
    );
    // A non-UTF-8 name survives storage byte-exact (hex-encoded).
    let h3 = record_fields(&rec(
        None,
        Some(b"v"),
        vec![(&b"a\xffb"[..], Some(&b"\x00"[..]))],
    ));
    assert_eq!(
        String::from_utf8_lossy(&h3[1].1),
        r#"[{"x":"61ff62","v":"00"}]"#
    );
}

#[test]
fn parse_error_classification() {
    assert_eq!(
        classify_parse_err("unsupported magic 1 (v2 only)".into()),
        errors::UNSUPPORTED_VERSION
    );
    assert_eq!(
        classify_parse_err("compressed batches unsupported (attributes 3)".into()),
        errors::UNSUPPORTED_COMPRESSION_TYPE
    );
    assert_eq!(
        classify_parse_err("crc mismatch: ..".into()),
        errors::CORRUPT_MESSAGE
    );
    assert_eq!(
        classify_parse_err("truncated batch".into()),
        errors::CORRUPT_MESSAGE
    );
}

#[tokio::test]
async fn produce_appends_and_answers_base_offset() {
    use crate::lite::entries::scan_entries;
    use crate::lite::model::MIN_ID;
    let sh = crate::state::testutil::shared_with(crate::state::testutil::test_config());
    // RESP-born topic: partition 0 resolves to the q0 queue.
    let mut wb = WriteBatch::default();
    let prefix = hash::slot_with_prefix(b"tp").1;
    let mkey = model::meta_key(&prefix, b"tp/q0");
    let mp = model::MetaPayload {
        created_ms: 1,
        len: 1,
        last_ms: 7,
        last_seq: 0,
        ..Default::default()
    };
    wb.put(&mkey, model::encode_meta_at(&mp, 0));
    wb.put(
        model::entry_key(&prefix, b"tp/q0", model::EntryId { ms: 7, seq: 0 }),
        model::encode_entry(&[(b"f", b"v")]),
    );
    ops::batch_write(&sh.store, wb).unwrap();

    let batch = crate::kafka::record::build_batch(
        0,
        1_000,
        &[
            crate::kafka::record::BatchRecord {
                timestamp_delta: 0,
                key: Some(b"k1"),
                value: Some(b"v1"),
                headers: vec![],
            },
            crate::kafka::record::BatchRecord {
                timestamp_delta: 5,
                key: None,
                value: Some(b"v2"),
                headers: vec![],
            },
        ],
    );
    let mut req = Vec::new();
    put_i16(&mut req, 1); // acks
    put_i32(&mut req, 1000);
    put_array_len(&mut req, 1);
    put_string(&mut req, "tp");
    put_array_len(&mut req, 1);
    put_i32(&mut req, 0);
    req.extend_from_slice(&(batch.len() as i32).to_be_bytes());
    req.extend_from_slice(&batch);
    let body = handle_produce(&mut Reader::new(&req), 2, &sh)
        .await
        .unwrap()
        .expect("acks=1 answers");
    let mut r = Reader::new(&body);
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.string(), Some("tp".into()));
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(0));
    assert_eq!(r.i16(), Some(0));
    assert_eq!(r.i64(), Some(1), "base_offset = pre-append len");
    assert_eq!(r.i64(), Some(-1), "v2 log_append_time");
    assert_eq!(r.i32(), Some(0), "v1+ throttle trails the array");
    assert_eq!(r.remaining(), 0);

    // Two entries landed with the mapped field pairs; meta len -> 3.
    let entries = scan_entries(&sh.store, &prefix, b"tp/q0", MIN_ID, 10).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[1].fields,
        vec![
            (b"k".to_vec(), b"k1".to_vec()),
            (b"v".to_vec(), b"v1".to_vec())
        ]
    );
    assert_eq!(entries[2].fields, vec![(b"v".to_vec(), b"v2".to_vec())]);
    assert_eq!(
        model::read_meta(&sh.store, &prefix, b"tp/q0", None)
            .unwrap()
            .live()
            .unwrap()
            .len,
        3
    );

    // acks=0: no response frame at all.
    let mut req0 = req.clone();
    req0[1] = 0; // acks = 0 (low byte of the i16)
    assert!(handle_produce(&mut Reader::new(&req0), 2, &sh)
        .await
        .unwrap()
        .is_none());
}

/// P5b (kafka-codecs): a gzip-wrapped batch rides the ordinary append
/// path -- records decode in order (offset delta order = append order),
/// base_offset answers the pre-append len, entries land as field pairs.
#[cfg(feature = "kafka-codecs")]
#[tokio::test]
async fn compressed_produce_appends_through_the_lite_path() {
    use crate::lite::entries::scan_entries;
    use crate::lite::model::MIN_ID;
    let sh = crate::state::testutil::shared_with(crate::state::testutil::test_config());
    let wb = WriteBatch::default();
    ops::batch_write(&sh.store, wb).unwrap();
    let prefix = hash::slot_with_prefix(b"tp").1;

    // One RESP-born entry seeds partition 0 (the q0 queue) at len 1.
    let mut wb = WriteBatch::default();
    let mkey = model::meta_key(&prefix, b"tp/q0");
    let mp = model::MetaPayload {
        created_ms: 1,
        len: 1,
        last_ms: 7,
        last_seq: 0,
        ..Default::default()
    };
    wb.put(&mkey, model::encode_meta_at(&mp, 0));
    wb.put(
        model::entry_key(&prefix, b"tp/q0", model::EntryId { ms: 7, seq: 0 }),
        model::encode_entry(&[(b"f", b"v")]),
    );
    ops::batch_write(&sh.store, wb).unwrap();

    // Plain 3-record batch, resealed as gzip (attributes=1, CRC re-sealed
    // over the compressed records area).
    let plain = crate::kafka::record::build_batch(
        0,
        1_000,
        &[
            crate::kafka::record::BatchRecord {
                timestamp_delta: 0,
                key: Some(b"c0"),
                value: Some(b"v0"),
                headers: vec![],
            },
            crate::kafka::record::BatchRecord {
                timestamp_delta: 3,
                key: Some(b"c1"),
                value: Some(b"v1"),
                headers: vec![],
            },
            crate::kafka::record::BatchRecord {
                timestamp_delta: 6,
                key: Some(b"c2"),
                value: Some(b"v2"),
                headers: vec![],
            },
        ],
    );
    let area = plain[61..].to_vec();
    use std::io::Write;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&area).unwrap();
    let blob = gz.finish().unwrap();
    let mut batch = plain[..61].to_vec();
    batch[8..12].copy_from_slice(&((49 + blob.len()) as i32).to_be_bytes());
    batch[21..23].copy_from_slice(&1i16.to_be_bytes()); // attributes: gzip
    batch.extend_from_slice(&blob);
    let crc = crate::kafka::record::crc32c(&batch[21..]);
    batch[17..21].copy_from_slice(&crc.to_be_bytes());

    let mut req = Vec::new();
    put_i16(&mut req, 1); // acks
    put_i32(&mut req, 100);
    put_array_len(&mut req, 1);
    put_string(&mut req, "tp");
    put_array_len(&mut req, 1);
    put_i32(&mut req, 0);
    put_i32(&mut req, batch.len() as i32);
    req.extend_from_slice(&batch);
    let body = handle_produce(&mut Reader::new(&req), 2, &sh)
        .await
        .unwrap()
        .expect("acks=1 answers");
    let mut r = Reader::new(&body);
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.string(), Some("tp".into()));
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(0));
    assert_eq!(r.i16(), Some(0), "compressed batch accepted");
    assert_eq!(r.i64(), Some(1), "base_offset = pre-append len (1 seed)");

    // All three records landed in delta order; meta len -> 4.
    let entries = scan_entries(&sh.store, &prefix, b"tp/q0", MIN_ID, 10).unwrap();
    assert_eq!(entries.len(), 4);
    for (i, e) in entries.iter().enumerate().skip(1) {
        assert_eq!(
            e.fields,
            vec![
                (b"k".to_vec(), format!("c{}", i - 1).into_bytes()),
                (b"v".to_vec(), format!("v{}", i - 1).into_bytes())
            ]
        );
    }
    assert_eq!(
        model::read_meta(&sh.store, &prefix, b"tp/q0", None)
            .unwrap()
            .live()
            .unwrap()
            .len,
        4
    );
}

#[tokio::test]
async fn produce_acks0_corrupt_crc_and_delete_records_elr_consistency() {
    use crate::kafka::frame::put_i64;
    use crate::kafka::record::{build_batch, BatchRecord};
    use crate::state::testutil;

    let mut conf = testutil::test_config();
    conf.bind = "127.0.0.1:41219".to_string();
    let sh = testutil::shared_with(conf);
    let prefix = hash::slot_with_prefix(b"elr_tp").1;

    // Seed parent & partition 0 with 1 entry (len = 1).
    let mut wb = WriteBatch::default();
    let mkey = model::meta_key(&prefix, b"elr_tp/q0");
    let mp = model::MetaPayload {
        created_ms: 1,
        len: 1,
        last_ms: 7,
        last_seq: 0,
        ..Default::default()
    };
    wb.put(&mkey, model::encode_meta_at(&mp, 0));
    wb.put(
        model::entry_key(&prefix, b"elr_tp/q0", model::EntryId { ms: 7, seq: 0 }),
        model::encode_entry(&[(b"f", b"v")]),
    );
    ops::batch_write(&sh.store, wb).unwrap();


    let mk_req = |acks: i16, batch: &[u8]| -> Vec<u8> {
        let mut req = Vec::new();
        put_i16(&mut req, acks);
        put_i32(&mut req, 100);
        put_array_len(&mut req, 1);
        put_string(&mut req, "elr_tp");
        put_array_len(&mut req, 1);
        put_i32(&mut req, 0);
        put_i32(&mut req, batch.len() as i32);
        req.extend_from_slice(batch);
        req
    };

    // 1. Corrupted CRC32C batch must be rejected with CORRUPT_MESSAGE (2).
    let mut bad_batch = build_batch(
        0,
        1_000,
        &[BatchRecord {
            timestamp_delta: 0,
            key: Some(b"k0"),
            value: Some(b"v0"),
            headers: vec![],
        }],
    );
    let last = bad_batch.len() - 1;
    bad_batch[last] ^= 0xFF;
    let req_bad = mk_req(1, &bad_batch);
    let body_bad = handle_produce(&mut Reader::new(&req_bad), 2, &sh)
        .await
        .unwrap()
        .expect("acks=1 answers");
    let mut rb = Reader::new(&body_bad);
    assert_eq!(rb.array_len(), Some(Some(1)));
    assert_eq!(rb.string(), Some("elr_tp".into()));
    assert_eq!(rb.array_len(), Some(Some(1)));
    assert_eq!(rb.i32(), Some(0));
    assert_eq!(rb.i16(), Some(errors::CORRUPT_MESSAGE));

    // 2. acks=0 fire-and-forget returns None and stages records without error.
    let b0 = build_batch(
        0,
        2_000,
        &[
            BatchRecord {
                timestamp_delta: 0,
                key: Some(b"k1"),
                value: Some(b"v1"),
                headers: vec![],
            },
            BatchRecord {
                timestamp_delta: 1,
                key: Some(b"k2"),
                value: Some(b"v2"),
                headers: vec![],
            },
        ],
    );
    let req0 = mk_req(0, &b0);
    assert!(handle_produce(&mut Reader::new(&req0), 2, &sh)
        .await
        .unwrap()
        .is_none());

    // 3. Follow with acks=1 + DeleteRecords(21) up to offset 2; verify LWM + len == HWM (5).
    let b1 = build_batch(
        0,
        3_000,
        &[
            BatchRecord {
                timestamp_delta: 0,
                key: Some(b"k3"),
                value: Some(b"v3"),
                headers: vec![],
            },
            BatchRecord {
                timestamp_delta: 1,
                key: Some(b"k4"),
                value: Some(b"v4"),
                headers: vec![],
            },
        ],
    );
    let req1 = mk_req(1, &b1);
    assert!(handle_produce(&mut Reader::new(&req1), 2, &sh)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        model::read_meta_published(&sh.store, &prefix, b"elr_tp/q0", None)
            .unwrap()
            .live()
            .unwrap()
            .len,
        5
    );

    let mut dreq = Vec::new();
    put_array_len(&mut dreq, 1);
    put_string(&mut dreq, "elr_tp");
    put_array_len(&mut dreq, 1);
    put_i32(&mut dreq, 0);
    put_i64(&mut dreq, 2);
    put_i32(&mut dreq, 5_000);
    let dbody = crate::kafka::log_adapter::handle_delete_records(&mut Reader::new(&dreq), 0, &sh)
        .await
        .unwrap();
    let mut rd = Reader::new(&dbody);
    assert_eq!(rd.i32(), Some(0)); // throttle_time_ms
    assert_eq!(rd.array_len(), Some(Some(1)));
    assert_eq!(rd.string(), Some("elr_tp".into()));
    assert_eq!(rd.array_len(), Some(Some(1)));
    assert_eq!(rd.i32(), Some(0));
    let new_lwm = rd.i64().unwrap();
    assert_eq!(rd.i16(), Some(errors::NONE));
    let rem_len = model::read_meta_published(&sh.store, &prefix, b"elr_tp/q0", None)
        .unwrap()
        .live()
        .unwrap()
        .len;
    assert_eq!(new_lwm as u64 + rem_len, 5);
}
