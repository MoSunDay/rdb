//! 04-3 Kafka Wire conformance e2e tests against the real `rdb` binary:
//! 1. Monotonic physical offsets + `DeleteRecords(21)` + `ListOffsets`/`Fetch` `log_start_offset` + restart;
//! 2. Default pure-Rust compression codecs (`gzip`/`snappy`/`lz4` Produce + negotiated Fetch, `zstd` -> 76);
//! 3. `InitProducerId(22)` + idempotent sequence dedup & out-of-order rejection across restart;
//! 4. Durable consumer group metadata across restart + slot-free `OrderedNative` Kafka.

use crate::kafka_front_common;

use kafka_front_common::conformance::{
    call_classic, create_topic_with_compression, delete_records, fetch_v5, init_producer_id,
    list_offset_v1, mk_rec, produce_raw,
};
use kafka_front_common::groups::{describe_v0, join_v1, list_groups, sync_v1};
use kafka_front_common::topics::create_topics;
use kafka_front_common::{spawn_kafka_node, spawn_kafka_node_bind, wait_accepting};
use rdb::kafka::errors;
use rdb::kafka::frame::{put_array_len, put_bool, put_i32, put_i8, put_string, Reader};
use rdb::kafka::record::{
    build_batch_with_codec, build_idempotent_batch, compression_of, parse_batch, BatchRecord,
};
use rdb::kafka::{API_KEY_DESCRIBE_CONFIGS, API_KEY_OFFSET_FOR_LEADER_EPOCH};
use tokio::net::TcpStream;

#[tokio::test]
async fn monotonic_physical_offsets_and_delete_records_conformance() {
    let dir = std::env::temp_dir().join(format!("rdb-kafka-mono-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut node = spawn_kafka_node(&dir);
    let kafka = node.kafka.clone();
    wait_accepting(&kafka, &mut node, "kafka").await;
    let mut sock = TcpStream::connect(&kafka).await.unwrap();

    assert_eq!(
        create_topics(&mut sock, 1, "mono", 1, 1, false).await,
        errors::NONE
    );

    let vals: [&[u8]; 5] = [b"m0", b"m1", b"m2", b"m3", b"m4"];
    let recs: Vec<BatchRecord<'_>> = vals
        .iter()
        .enumerate()
        .map(|(i, v)| mk_rec(i as i64, None, Some(v)))
        .collect();
    let batch = build_batch_with_codec(0, 1000, &recs, 0);
    assert_eq!(
        produce_raw(&mut sock, 2, -1, "mono", 0, &batch).await,
        (errors::NONE, 0)
    );

    // DeleteRecords up to offset 3 -> low_watermark advances to 3.
    assert_eq!(
        delete_records(&mut sock, 3, "mono", 0, 3).await,
        (3, errors::NONE)
    );
    assert_eq!(
        list_offset_v1(&mut sock, 4, "mono", 0, -2).await,
        (errors::NONE, 3)
    );
    assert_eq!(
        list_offset_v1(&mut sock, 5, "mono", 0, -1).await,
        (errors::NONE, 5)
    );

    // Fetch below low_watermark -> OFFSET_OUT_OF_RANGE with log_start_offset=3.
    let (err, hwm, lso, raw) = fetch_v5(&mut sock, 6, "mono", 0, 1).await;
    assert_eq!((err, hwm, lso), (errors::OFFSET_OUT_OF_RANGE, 5, 3));
    assert!(raw.is_empty());

    // Fetch at physical offset 3 returns m3, m4 stamped with base_offset=3.
    let (err, hwm, lso, raw) = fetch_v5(&mut sock, 7, "mono", 0, 3).await;
    assert_eq!((err, hwm, lso), (errors::NONE, 5, 3));
    let decoded = parse_batch(&raw).unwrap();
    assert_eq!(decoded.base_offset, 3);
    assert_eq!(decoded.records.len(), 2);
    assert_eq!(decoded.records[0].value.as_deref(), Some(&b"m3"[..]));
    assert_eq!(decoded.records[1].value.as_deref(), Some(&b"m4"[..]));

    // Next produce gets monotonic physical base_offset=5 (never reuses 2!).
    let b2 = build_batch_with_codec(0, 2000, &[mk_rec(0, None, Some(b"m5"))], 0);
    assert_eq!(
        produce_raw(&mut sock, 8, -1, "mono", 0, &b2).await,
        (errors::NONE, 5)
    );

    // OffsetForLeaderEpoch reports physical end_offset = 6.
    let mut er = Vec::new();
    put_array_len(&mut er, 1);
    put_string(&mut er, "mono");
    put_array_len(&mut er, 1);
    put_i32(&mut er, 0);
    put_i32(&mut er, 0);
    let eresp = call_classic(&mut sock, API_KEY_OFFSET_FOR_LEADER_EPOCH, 1, 9, &er).await;
    let mut rr = Reader::new(&eresp);
    assert_eq!(rr.array_len(), Some(Some(1)));
    let _ = rr.string().unwrap();
    assert_eq!(rr.array_len(), Some(Some(1)));
    assert_eq!(rr.i16(), Some(errors::NONE));
    assert_eq!(rr.i32(), Some(0));
    let _ep = rr.i32().unwrap();
    assert_eq!(rr.i64(), Some(6));

    // Restart durability of monotonic low_watermark + hwm.
    node.respawn();
    wait_accepting(&kafka, &mut node, "kafka").await;
    let mut sock = TcpStream::connect(&kafka).await.unwrap();
    assert_eq!(
        list_offset_v1(&mut sock, 10, "mono", 0, -2).await,
        (errors::NONE, 3)
    );
    assert_eq!(
        list_offset_v1(&mut sock, 11, "mono", 0, -1).await,
        (errors::NONE, 6)
    );
    let (err, hwm, lso, raw) = fetch_v5(&mut sock, 12, "mono", 0, 5).await;
    assert_eq!((err, hwm, lso), (errors::NONE, 6, 3));
    assert_eq!(parse_batch(&raw).unwrap().base_offset, 5);
}

#[tokio::test]
async fn default_codecs_and_negotiated_fetch_compression() {
    let dir = std::env::temp_dir().join(format!("rdb-kafka-comp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut node = spawn_kafka_node(&dir);
    let kafka = node.kafka.clone();
    wait_accepting(&kafka, &mut node, "kafka").await;
    let mut sock = TcpStream::connect(&kafka).await.unwrap();

    for (i, (topic, cfg, codec)) in [
        ("c-gzip", "gzip", 1u8),
        ("c-snap", "snappy", 2u8),
        ("c-lz4", "lz4", 3u8),
        ("c-prod", "producer", 1u8),
    ]
    .iter()
    .enumerate()
    {
        let corr = (i as i32) * 10 + 1;
        assert_eq!(
            create_topic_with_compression(&mut sock, corr, topic, cfg).await,
            errors::NONE
        );
        let rec = [mk_rec(
            0,
            Some(b"ck"),
            Some(b"compressed-payload-data-04-3"),
        )];
        let batch = build_batch_with_codec(0, 1000, &rec, *codec);
        assert_eq!(
            produce_raw(&mut sock, corr + 1, 1, topic, 0, &batch).await,
            (errors::NONE, 0)
        );
        let (err, hwm, _, raw) = fetch_v5(&mut sock, corr + 2, topic, 0, 0).await;
        assert_eq!((err, hwm), (errors::NONE, 1));
        let parsed = parse_batch(&raw).unwrap();
        assert_eq!(
            compression_of(parsed.attributes),
            *codec,
            "fetch codec for {topic}"
        );
        assert_eq!(
            parsed.records[0].value.as_deref(),
            Some(&b"compressed-payload-data-04-3"[..])
        );
    }

    // DescribeConfigs exposes stored compression.type.
    let mut dc = Vec::new();
    put_array_len(&mut dc, 1);
    put_i8(&mut dc, 2); // TOPIC
    put_string(&mut dc, "c-lz4");
    put_array_len(&mut dc, 1);
    put_string(&mut dc, "compression.type");
    put_bool(&mut dc, false);
    let dresp = call_classic(&mut sock, API_KEY_DESCRIBE_CONFIGS, 1, 99, &dc).await;
    assert!(String::from_utf8_lossy(&dresp).contains("lz4"));

    // zstd (codec 4) stays rejected with 76 UNSUPPORTED_COMPRESSION_TYPE.
    let mut zstd = build_batch_with_codec(0, 1000, &[mk_rec(0, None, Some(b"z"))], 0);
    zstd[21..23].copy_from_slice(&4i16.to_be_bytes());
    let crc = rdb::kafka::record::crc32c(&zstd[21..]);
    zstd[17..21].copy_from_slice(&crc.to_be_bytes());
    assert_eq!(
        produce_raw(&mut sock, 100, 1, "c-gzip", 0, &zstd).await.0,
        errors::UNSUPPORTED_COMPRESSION_TYPE
    );
}

#[tokio::test]
async fn idempotent_producer_and_durable_groups_ordered_native() {
    let dir = std::env::temp_dir().join(format!("rdb-kafka-idem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut node = spawn_kafka_node_bind(&dir, "", "keyspace_layout: ordered_native\n");
    let kafka = node.kafka.clone();
    wait_accepting(&kafka, &mut node, "kafka").await;
    let mut sock = TcpStream::connect(&kafka).await.unwrap();

    assert_eq!(
        create_topics(&mut sock, 1, "idem-t", 1, 1, false).await,
        errors::NONE
    );

    // InitProducerId allocates monotonic PIDs; transactional_id bumps epoch.
    let (e1, pid1, ep1) = init_producer_id(&mut sock, 2, None, -1).await;
    let (e2, pid2, ep2) = init_producer_id(&mut sock, 3, None, -1).await;
    assert_eq!((e1, ep1, e2, ep2), (errors::NONE, 0, errors::NONE, 0));
    assert!(pid1 >= 1 && pid2 > pid1);
    let (te1, tpid1, tep1) = init_producer_id(&mut sock, 4, Some("tx-a"), 5000).await;
    let (te2, tpid2, tep2) = init_producer_id(&mut sock, 5, Some("tx-a"), 5000).await;
    assert_eq!(
        (te1, te2, tpid1, tep1, tep2),
        (errors::NONE, errors::NONE, tpid2, 0, 1)
    );

    // Idempotent produce seq=0 (2 records) -> base=0; duplicate replay -> base=0 (no dup write).
    let recs0 = [mk_rec(0, None, Some(b"a")), mk_rec(1, None, Some(b"b"))];
    let b0 = build_idempotent_batch(0, 1000, pid1, 0, 0, 0, &recs0);
    assert_eq!(
        produce_raw(&mut sock, 6, -1, "idem-t", 0, &b0).await,
        (errors::NONE, 0)
    );
    assert_eq!(
        produce_raw(&mut sock, 7, -1, "idem-t", 0, &b0).await,
        (errors::NONE, 0)
    );
    assert_eq!(
        list_offset_v1(&mut sock, 8, "idem-t", 0, -1).await,
        (errors::NONE, 2)
    );

    // Gap seq=5 -> OUT_OF_ORDER_SEQUENCE_NUMBER(45); valid seq=2 -> base=2.
    let rec1 = [mk_rec(0, None, Some(b"c"))];
    let gap = build_idempotent_batch(0, 1001, pid1, 0, 5, 0, &rec1);
    assert_eq!(
        produce_raw(&mut sock, 9, -1, "idem-t", 0, &gap).await.0,
        errors::OUT_OF_ORDER_SEQUENCE_NUMBER
    );
    let b2 = build_idempotent_batch(0, 1002, pid1, 0, 2, 0, &rec1);
    assert_eq!(
        produce_raw(&mut sock, 10, -1, "idem-t", 0, &b2).await,
        (errors::NONE, 2)
    );

    // Join & sync group WITHOUT committing offsets (pure coordinator metadata persistence).
    let j0 = join_v1(&mut sock, 11, "g-meta-only", 30_000, 60_000, "", b"sub").await;
    assert_eq!(j0.error, errors::MEMBER_ID_REQUIRED);
    let j1 = join_v1(
        &mut sock,
        12,
        "g-meta-only",
        30_000,
        60_000,
        &j0.member_id,
        b"sub",
    )
    .await;
    assert_eq!((j1.error, j1.generation), (errors::NONE, 1));
    let (se, _) = sync_v1(
        &mut sock,
        13,
        "g-meta-only",
        &j0.member_id,
        1,
        &[(j0.member_id.as_str(), b"a0")],
    )
    .await;
    assert_eq!(se, errors::NONE);

    // Restart: group survives in ListGroups & DescribeGroups ("Empty") and resumes at gen 2;
    // PID sequence remains durable and deduplicates b2 cleanly!
    node.respawn();
    wait_accepting(&kafka, &mut node, "kafka").await;
    let mut sock = TcpStream::connect(&kafka).await.unwrap();
    let (_, pid3, _) = init_producer_id(&mut sock, 14, None, -1).await;
    assert!(pid3 > pid2, "PID sequence monotonic across restart");
    assert_eq!(
        produce_raw(&mut sock, 15, -1, "idem-t", 0, &b2).await,
        (errors::NONE, 2)
    );
    assert_eq!(
        list_offset_v1(&mut sock, 16, "idem-t", 0, -1).await,
        (errors::NONE, 3)
    );
    let listed = list_groups(&mut sock, 17, 1, &[]).await;
    assert!(
        listed
            .iter()
            .any(|(id, ty, st)| id == "g-meta-only" && ty == "consumer" && st == "Empty"),
        "{listed:?}"
    );
    assert_eq!(
        describe_v0(&mut sock, 18, "g-meta-only").await.state,
        "Empty"
    );
    let j2 = join_v1(&mut sock, 19, "g-meta-only", 30_000, 60_000, "", b"sub").await;
    let j3 = join_v1(
        &mut sock,
        20,
        "g-meta-only",
        30_000,
        60_000,
        &j2.member_id,
        b"sub",
    )
    .await;
    assert_eq!((j3.error, j3.generation), (errors::NONE, 2));
}
