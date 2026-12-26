//! Unit tests for the Hrana HTTP v2/v3 protocol layer: codec, parameter
//! rewriter, sequence splitter, batch conditions, baton MVCC watermark cleanup,
//! fail-closed Bearer auth, and gzip body cap.

use std::time::{Duration, Instant};

use crate::conf::Config;
use crate::sql::storage::schema::Value;
use crate::sql::tx::{self, Oracle};

use super::baton::{
    checkin_session, checkout_session, create_runtime, sweep_expired, InFlightGuard,
};
use super::codec::{base64_decode, base64_encode, hrana_to_value, value_to_hrana};
use super::exec::eval_batch_cond;
use super::http::{effective_token, hrana_authorized};
use super::http_io::maybe_decompress_gzip;
use super::params::{rewrite_params, scan_param_names, split_sql_sequence};
use super::proto::{BatchCond, HranaError, HranaValue, StmtResult};

#[test]
fn base64_and_hrana_value_round_trip() {
    for raw in [
        b"".as_slice(),
        b"a",
        b"ab",
        b"abc",
        b"\x00\x01\x02\xff\xfe",
        b"hrana-v2-blob-payload",
    ] {
        let enc = base64_encode(raw);
        assert_eq!(base64_decode(&enc).unwrap(), raw);
    }
    assert!(base64_decode("a").is_err());
    assert!(base64_decode("@@@@").is_err());

    // 64-bit integer serializes as string; decodes from both string and number.
    let big = HranaValue::Integer {
        value: 9_007_199_254_740_993,
    };
    let json = serde_json::to_string(&big).unwrap();
    assert_eq!(json, r#"{"type":"integer","value":"9007199254740993"}"#);
    assert_eq!(serde_json::from_str::<HranaValue>(&json).unwrap(), big);
    let num_json = r#"{"type":"integer","value":42}"#;
    assert_eq!(
        serde_json::from_str::<HranaValue>(num_json).unwrap(),
        HranaValue::Integer { value: 42 }
    );

    // Vector encodes as raw little-endian f32 blob bytes.
    let vec_val = value_to_hrana(&Value::Vector(vec![1.0, -2.5, 0.25]));
    let HranaValue::Blob { base64 } = &vec_val else {
        panic!("expected blob for vector");
    };
    assert_eq!(base64.len(), 12);
    assert_eq!(f32::from_le_bytes(base64[0..4].try_into().unwrap()), 1.0f32);
    assert_eq!(
        f32::from_le_bytes(base64[4..8].try_into().unwrap()),
        -2.5f32
    );
    assert_eq!(
        f32::from_le_bytes(base64[8..12].try_into().unwrap()),
        0.25f32
    );
    assert_eq!(hrana_to_value(&vec_val), Value::Bytes(base64.clone()));
}

#[test]
fn rewrite_params_handles_positional_indexed_named_quotes_and_casts() {
    let args = vec![Value::Int(10), Value::Str("bob".into())];
    let named = vec![
        ("role".to_string(), Value::Str("admin".into())),
        ("$flag".to_string(), Value::Int(1)),
    ];
    let sql =
        "SELECT ?2, :role, @role, $flag, ?1, ':literal', '--?1', a::int -- :ignored\n/* ?99 */";
    let (out, bound) = rewrite_params(sql, &args, &named).unwrap();
    assert_eq!(
        out,
        "SELECT ?, ?, ?, ?, ?, ':literal', '--?1', a::int -- :ignored\n/* ?99 */"
    );
    assert_eq!(
        bound,
        vec![
            Value::Str("bob".into()),
            Value::Str("admin".into()),
            Value::Str("admin".into()),
            Value::Int(1),
            Value::Int(10),
        ]
    );
    assert_eq!(
        scan_param_names("SELECT ?, :id, $x, ?2"),
        vec![None, Some(":id".to_string()), Some("$x".to_string()), None]
    );
    assert!(rewrite_params("SELECT :missing", &[], &[]).is_err());
    assert!(rewrite_params("SELECT ?", &args, &[]).is_err());
}

#[test]
fn split_sql_sequence_respects_quotes_comments_and_triggers() {
    let script = "
        -- leading comment
        CREATE TABLE t (id INT PRIMARY KEY, v TEXT);
        INSERT INTO t VALUES (1, 'a;b;c');
        CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES (2, 'x;y'); END;
        /* trailing comment only */ ;
    ";
    let parts = split_sql_sequence(script);
    assert_eq!(parts.len(), 3);
    assert!(parts[0].contains("CREATE TABLE t"));
    assert!(parts[1].contains("'a;b;c'"));
    assert!(parts[2].contains("CREATE TRIGGER tr") && parts[2].contains("END"));
}

#[test]
fn eval_batch_cond_covers_all_hrana_v2_v3_combinators() {
    let ok_res = StmtResult {
        cols: vec![],
        rows: vec![],
        affected_row_count: 1,
        last_insert_rowid: None,
        replication_index: None,
        rows_read: 0,
        rows_written: 1,
        query_duration_ms: 0.1,
    };
    let err = HranaError {
        message: "dup".into(),
        code: "SQLITE_CONSTRAINT_UNIQUE".into(),
    };
    let results = vec![Some(ok_res), None];
    let errors = vec![None, Some(err)];

    assert!(eval_batch_cond(
        &BatchCond::Ok { step: 0 },
        &results,
        &errors,
        true
    ));
    assert!(!eval_batch_cond(
        &BatchCond::Ok { step: 1 },
        &results,
        &errors,
        true
    ));
    assert!(eval_batch_cond(
        &BatchCond::Error { step: 1 },
        &results,
        &errors,
        true
    ));
    assert!(eval_batch_cond(
        &BatchCond::Not {
            cond: Box::new(BatchCond::IsAutocommit),
        },
        &results,
        &errors,
        false
    ));
    let both = BatchCond::And {
        conds: vec![BatchCond::Ok { step: 0 }, BatchCond::Error { step: 1 }],
    };
    assert!(eval_batch_cond(&both, &results, &errors, true));
}

#[test]
fn baton_ttl_and_drop_guard_release_mvcc_snapshots() {
    let oracle = Oracle::new();
    oracle.alloc_n(10);
    assert_eq!(oracle.watermark(), 10);

    let rt = create_runtime(2, Duration::from_millis(20));
    let mut sess = checkout_session(&oracle, &rt, None, "127.0.0.1", None).unwrap();
    sess.sql_sess.txn = Some(tx::begin(&oracle));
    oracle.alloc_n(5); // advance oracle to 15 while snapshot is pinned at 10
    assert_eq!(oracle.watermark(), 10);

    // Check in, age past TTL, verify reaper releases the MVCC watermark back to 15.
    let tok = checkin_session(&oracle, &rt, sess).unwrap();
    {
        rt.sessions.get_mut(&tok).unwrap().last_used = Instant::now() - Duration::from_secs(1);
    }
    assert_eq!(sweep_expired(&oracle, &rt), 1);
    assert_eq!(oracle.watermark(), 15);
    assert!(checkout_session(&oracle, &rt, Some(&tok), "127.0.0.1", None).is_err());

    // InFlightGuard drop (simulated task cancellation) must also unpin watermark.
    let mut sess2 = checkout_session(&oracle, &rt, None, "127.0.0.1", None).unwrap();
    sess2.sql_sess.txn = Some(tx::begin(&oracle));
    oracle.alloc_n(5); // now 20, pinned at 15
    assert_eq!(oracle.watermark(), 15);
    {
        let _guard = InFlightGuard {
            oracle: &oracle,
            session: Some(sess2),
        };
    }
    assert_eq!(oracle.watermark(), 20);
}

#[test]
fn hrana_auth_is_fail_closed_and_gzip_cap_enforced() {
    let mut conf = Config::default();
    assert_eq!(effective_token(&conf), "");
    assert!(!hrana_authorized(&[], ""));
    assert!(!hrana_authorized(
        &[("authorization".into(), "Bearer anything".into())],
        ""
    ));

    conf.raft_token = "unified-secret".to_string();
    assert_eq!(effective_token(&conf), "unified-secret");
    conf.hrana_token = "dedicated-secret".to_string();
    assert_eq!(effective_token(&conf), "dedicated-secret");

    assert!(hrana_authorized(
        &[("authorization".into(), "Bearer dedicated-secret".into())],
        "dedicated-secret"
    ));
    assert!(hrana_authorized(
        &[("Authorization".into(), "bearer   dedicated-secret".into())],
        "dedicated-secret"
    ));
    assert!(!hrana_authorized(
        &[("authorization".into(), "Bearer wrong".into())],
        "dedicated-secret"
    ));
    assert!(!hrana_authorized(
        &[("authorization".into(), "Basic ZGVkaWNhdGVk".into())],
        "dedicated-secret"
    ));

    // Gzip decompression round-trip and bomb cap -> 413.
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(b"{\"requests\":[]}").unwrap();
    let gz = enc.finish().unwrap();
    let hdrs = vec![("content-encoding".into(), "gzip".into())];
    assert_eq!(
        maybe_decompress_gzip(&hdrs, gz.clone(), 1024).unwrap(),
        b"{\"requests\":[]}"
    );
    assert_eq!(maybe_decompress_gzip(&hdrs, gz, 4).unwrap_err().status, 413);
}

#[test]
fn rdbp_pinned_sessions_enforce_max_sessions_quota_and_release_on_drop() {
    use std::sync::atomic::Ordering;
    use super::baton::{checkout_pinned_session, checkout_session, checkin_session};

    let oracle = Oracle::new();
    let rt = create_runtime(2, Duration::from_secs(60));

    let g1 = checkout_pinned_session(&oracle, &rt, "unix", None).expect("pinned slot 1");
    let g2 = checkout_pinned_session(&oracle, &rt, "unix", None).expect("pinned slot 2");
    assert_eq!(rt.active_pinned.load(Ordering::Acquire), 2);

    // 3rd pinned session must be rejected with STREAM_LIMIT.
    let err_p = checkout_pinned_session(&oracle, &rt, "unix", None)
        .err()
        .expect("3rd pinned must fail");
    assert_eq!(err_p.code, "STREAM_LIMIT");

    // HTTP baton checkin must also respect active_pinned against max_sessions.
    let s3 = checkout_session(&oracle, &rt, None, "127.0.0.1", None).unwrap();
    let err_h = checkin_session(&oracle, &rt, s3).unwrap_err();
    assert_eq!(err_h.code, "STREAM_LIMIT");

    // Dropping one pinned guard immediately frees capacity for both pinned & HTTP batons.
    drop(g1);
    assert_eq!(rt.active_pinned.load(Ordering::Acquire), 1);
    let s4 = checkout_session(&oracle, &rt, None, "127.0.0.1", None).unwrap();
    let tok = checkin_session(&oracle, &rt, s4).expect("checkin succeeds after drop");
    assert!(rt.sessions.contains_key(&tok));

    // Now sessions(1) + active_pinned(1) == 2 => next pinned must fail until drop.
    let err_p2 = checkout_pinned_session(&oracle, &rt, "unix", None)
        .err()
        .expect("full with 1 HTTP + 1 pinned");
    assert_eq!(err_p2.code, "STREAM_LIMIT");

    drop(g2);
    assert_eq!(rt.active_pinned.load(Ordering::Acquire), 0);
    let g3 = checkout_pinned_session(&oracle, &rt, "unix", None).expect("slot freed");
    assert_eq!(rt.active_pinned.load(Ordering::Acquire), 1);
    drop(g3);
    assert_eq!(rt.active_pinned.load(Ordering::Acquire), 0);
}
