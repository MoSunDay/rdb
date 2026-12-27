//! Byte-identical parity tests for RocksMQ atomic `/produce_batch` & `/ack_batch` (`30-2`).

use serde_json::{json, Value as J};

use crate::lite::delay;
use crate::rocksmq::api;
use crate::rocksmq::batch::{ack_batch, ack_batch_serial, produce_batch, produce_batch_serial};
use crate::rocksmq::consume_wait::{base64, consume};
use crate::rocksmq::pending::pending;
use crate::rocksmq::query::Query;
use crate::rocksmq::range::range;
use crate::state::{testutil, Mode};

fn parse_results(body: &[u8]) -> Vec<(u16, String)> {
    serde_json::from_slice::<Vec<J>>(body)
        .expect("json array")
        .into_iter()
        .map(|v| {
            (
                v["status"].as_u64().expect("status") as u16,
                v["body"].as_str().expect("body").to_string(),
            )
        })
        .collect()
}

fn build_mixed_produce_items() -> Vec<J> {
    vec![
        json!({"channel": "ch1", "body": base64(b"p0")}),
        json!({"channel": "ch1/q1", "body": base64(b"p1"), "delay_ms": 0}),
        json!({"channel": "ch1", "body": base64(b"p2"), "delay_ms": ""}),
        json!({"channel": "ch1", "body": base64(b"p3"), "delay_ms": null}),
        json!({"channel": "ch1", "body": base64(b"delayed"), "delay_ms": 60_000}),
        json!({"channel": "ch1", "body": base64(b"p4")}),
        json!({"body": base64(b"missing-ch")}),
        json!({"channel": "", "body": base64(b"empty-ch")}),
        json!({"channel": "ch1"}),
        json!({"channel": "ch1", "body": null}),
        json!({"channel": "ch1", "body": "!!!bad-b64!!!"}),
        json!({"channel": "ch1", "body": 123}),
        json!({"channel": 99, "body": base64(b"x")}),
        json!({"channel": "bad name", "body": base64(b"x")}),
        json!({"channel": "a/b/c", "body": base64(b"x")}),
        json!({"channel": "ch1", "body": base64(b"x"), "delay_ms": "nope"}),
        json!({"channel": "ch1", "body": base64(b"x"), "delay_ms": api::MAX_DELAY_MS + 1}),
        json!({"channel": "ch1", "body": base64(b"x"), "delay_ms": true}),
        json!("not-an-object"),
        json!({"channel": "ch1/q1", "body": base64(b"p5")}),
    ]
}

#[tokio::test]
async fn produce_batch_fast_matches_serial_byte_for_byte() {
    let sh_serial = testutil::shared_with(testutil::test_config());
    let sh_fast = testutil::shared_with(testutil::test_config());
    let items = build_mixed_produce_items();
    let raw = serde_json::to_vec(&items).unwrap();

    let r_ser = produce_batch_serial(&sh_serial, &items).await;
    let r_fst = produce_batch(&sh_fast, &raw).await;
    assert_eq!(r_ser.status, 200);
    assert_eq!(r_fst.status, 200);

    let res_ser = parse_results(&r_ser.body);
    let res_fst = parse_results(&r_fst.body);
    assert_eq!(res_ser.len(), res_fst.len());

    let mut ch1_fast_ids = Vec::new();
    for (i, ((ss, bs), (sf, bf))) in res_ser.iter().zip(res_fst.iter()).enumerate() {
        assert_eq!(ss, sf, "item {i} status mismatch: ser={bs:?} fast={bf:?}");
        if *ss != 200 {
            assert_eq!(bs, bf, "item {i} error body mismatch");
        } else {
            assert!(bf.contains('-'), "item {i} valid stream id: {bf}");
            if matches!(i, 0 | 2 | 3 | 4 | 5) {
                ch1_fast_ids.push(bf.clone());
            }
        }
    }
    for w in ch1_fast_ids.windows(2) {
        let a = crate::lite::model::parse_id(w[0].as_bytes()).unwrap();
        let b = crate::lite::model::parse_id(w[1].as_bytes()).unwrap();
        assert!(a < b, "ids must strictly ascend: {a:?} < {b:?}");
    }

    // Immediate entries match byte-for-byte on both streams; delayed entry is hidden until sweep.
    for ch in ["ch1", "ch1/q1"] {
        let q = Query::of(vec![("channel".into(), ch.into())]);
        let a = range(&sh_serial, &q).await;
        let b = range(&sh_fast, &q).await;
        let va: Vec<String> = serde_json::from_slice::<J>(&a.body)
            .unwrap()["msgs"].as_array().unwrap()
            .iter()
            .map(|m| m["body"].as_str().unwrap().to_string())
            .collect();
        let vb: Vec<String> = serde_json::from_slice::<J>(&b.body)
            .unwrap()["msgs"].as_array().unwrap()
            .iter()
            .map(|m| m["body"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(va, vb, "range payloads mismatch for {ch}");
    }

    // Sweep due with future clock exchanges the 1 delayed message identically on both stores.
    let future_now = crate::ds::expire::now_ms() + 120_000;
    assert_eq!(delay::sweep_due(&sh_serial, future_now), (1, 0));
    assert_eq!(delay::sweep_due(&sh_fast, future_now), (1, 0));
    let q = Query::of(vec![("channel".into(), "ch1".into())]);
    let b = range(&sh_fast, &q).await;
    let payloads: Vec<String> = serde_json::from_slice::<J>(&b.body)
        .unwrap()["msgs"].as_array().unwrap()
        .iter()
        .map(|m| m["body"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(payloads.len(), 5);
    assert_eq!(payloads[4], base64(b"delayed"));
}

#[tokio::test]
async fn ack_batch_fast_matches_serial_byte_for_byte() {
    let sh_ser = testutil::shared_with(testutil::test_config());
    let sh_fst = testutil::shared_with(testutil::test_config());

    let mut prod = Vec::new();
    for i in 0..6 {
        prod.push(json!({"channel": "ac1", "body": base64(format!("m{i}").as_bytes())}));
    }
    for i in 0..2 {
        prod.push(json!({"channel": "ac2/q1", "body": base64(format!("x{i}").as_bytes())}));
    }
    let raw_p = serde_json::to_vec(&prod).unwrap();
    let _ = produce_batch_serial(&sh_ser, &prod).await;
    let _ = produce_batch(&sh_fst, &raw_p).await;

    let consume_ids = |body: &[u8]| -> Vec<String> {
        serde_json::from_slice::<J>(body)
            .unwrap()["msgs"].as_array().unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect()
    };
    let q1 = Query::of(vec![
        ("channel".into(), "ac1".into()),
        ("group".into(), "g1".into()),
        ("n".into(), "6".into()),
    ]);
    let q2 = Query::of(vec![
        ("channel".into(), "ac2/q1".into()),
        ("group".into(), "g1".into()),
        ("n".into(), "2".into()),
    ]);
    let ids_ser1 = consume_ids(&consume(&sh_ser, &q1).await.body);
    let ids_ser2 = consume_ids(&consume(&sh_ser, &q2).await.body);
    let ids_fst1 = consume_ids(&consume(&sh_fst, &q1).await.body);
    let ids_fst2 = consume_ids(&consume(&sh_fst, &q2).await.body);

    let build_acks = |c1: &[String], c2: &[String]| -> Vec<J> {
        let long_group = "g".repeat(300);
        vec![
            json!({"channel": "ac1", "group": "g1", "id": c1[0]}),
            json!({"channel": "ac1", "group": "g1", "id": c1[0]}), // duplicate in same batch
            json!({"channel": "ac1", "group": "g1", "id": c1[2]}),
            json!({"channel": "ac2/q1", "group": "g1", "id": c2[0]}),
            json!({"channel": "ac1", "group": "g1", "id": "garbage-id"}), // 400
            json!({"channel": "ac1", "group": "no-group", "id": c1[3]}),  // 404
            json!({"channel": "ac1", "group": "no-group", "id": "garbage-id"}), // 404 beats 400
            json!({"channel": "ac1", "group": "g1"}), // missing id
            json!({"channel": "", "group": "g1", "id": c1[1]}), // empty channel
            json!({"channel": "ac1", "group": long_group, "id": c1[1]}), // too long
            json!({"channel": "bad name", "group": "g1", "id": c1[1]}), // invalid channel
            json!(42), // non-object
            json!({"channel": "ac1", "group": "g1", "id": "9999999999999-0"}), // idempotent 200
        ]
    };

    let acks_ser = build_acks(&ids_ser1, &ids_ser2);
    let acks_fst = build_acks(&ids_fst1, &ids_fst2);
    let r_ser = ack_batch_serial(&sh_ser, &acks_ser).await;
    let r_fst = ack_batch(&sh_fst, &serde_json::to_vec(&acks_fst).unwrap()).await;
    assert_eq!(r_ser.status, 200);
    assert_eq!(r_fst.status, 200);
    assert_eq!(
        parse_results(&r_ser.body),
        parse_results(&r_fst.body),
        "ack_batch results must be 100% byte-identical"
    );

    // Pending counts match identically after batch ack (ac1: 6-2=4, ac2/q1: 2-1=1).
    for (ch, exp) in [("ac1", 4u64), ("ac2/q1", 1u64)] {
        let pq = Query::of(vec![("channel".into(), ch.into()), ("group".into(), "g1".into())]);
        let ps: J = serde_json::from_slice(&pending(&sh_ser, &pq).await.body).unwrap();
        let pf: J = serde_json::from_slice(&pending(&sh_fst, &pq).await.body).unwrap();
        assert_eq!(ps["pending"].as_u64(), Some(exp));
        assert_eq!(pf["pending"].as_u64(), Some(exp));
    }

    // Backup read-only mode delegates cleanly with identical 500 READONLY replies.
    let mut sh_bak = testutil::shared_with(testutil::test_config());
    sh_bak.mode = Mode::Backup;
    let b_items = vec![json!({"channel": "bk1", "body": base64(b"x")})];
    let rb = produce_batch(&sh_bak, &serde_json::to_vec(&b_items).unwrap()).await;
    let rb_res = parse_results(&rb.body);
    assert_eq!(rb_res[0].0, 500);
    assert!(rb_res[0].1.contains("READONLY"), "backup reply: {:?}", rb_res[0]);
}

