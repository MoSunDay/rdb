//! Unit & loopback TCP tests for `RDB2PC1` binary codec, persistent pre-authed
//! `conn_pool`, legacy JSON backward compatibility, and striped ELR 2PC (`21-1`).

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::sql::dist::bin_codec::{decode_req, decode_resp, encode_req, encode_resp, is_bin_frame};
use crate::sql::dist::client;
use crate::sql::dist::conn_pool::{clear_pool, pool_stats};
use crate::sql::dist::proto::{Entry, EntryKind, Outcome, Req, Resp};
use crate::sql::dist::pushdown::PushFilter;
use crate::sql::dist::server;
use crate::sql::storage::schema::Value;
use crate::state::{stub_raft, Mode, Shared};

fn test_shared(dir: &std::path::Path, bind: &str, token: &str) -> Arc<Shared> {
    let conf = crate::conf::Config {
        bind: bind.to_string(),
        store_path: dir.to_string_lossy().into_owned(),
        raft_tcp_address: format!("{bind}-raft"),
        raft_token: token.to_string(),
        ..Default::default()
    };
    let path = crate::store::data_path(&conf.store_path, &conf.bind);
    let st = crate::store::open(path.to_str().expect("path")).expect("open store");
    Arc::new(Shared {
        mode: Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(crate::topology::empty())),
        raft: Arc::new(RwLock::new(stub_raft(&conf))),
        monitor: Arc::new(crate::monitor::new_collector()),
        latch: crate::ds::latch::Latch::new(),
        wait_hub: crate::ds::wait::WaitHub::new(),
        lite: Arc::new(crate::lite::new_runtime()),
        sql_ts: Arc::new(crate::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(HashMap::new())),
        importing: Arc::new(RwLock::new(HashMap::new())),
        migrate_busy: Arc::new(AtomicBool::new(false)),
        conf,
    })
}

#[test]
fn bin_codec_roundtrips_all_req_resp_filter_and_value_variants() {
    let filter = PushFilter::And(vec![
        PushFilter::Eq { col: 0, val: Value::Int(42) },
        PushFilter::Ne { col: 1, val: Value::Bool(true) },
        PushFilter::Gt { col: 2, val: Value::Double(3.5) },
        PushFilter::Ge { col: 3, val: Value::Decimal(12345, 2) },
        PushFilter::Lt { col: 4, val: Value::Date(20_000) },
        PushFilter::Le { col: 5, val: Value::DateTime(1_700_000_000_000_000) },
        PushFilter::Between { col: 6, lo: Value::Str("a".into()), hi: Value::Str("z".into()) },
        PushFilter::IsNull { col: 7, negated: true },
        PushFilter::Eq { col: 8, val: Value::Bytes(vec![0, 1, 255]) },
        PushFilter::Eq { col: 9, val: Value::Vector(vec![0.25, -0.5, 1.0]) },
    ]);
    let reqs = vec![
        Req::Auth { token: "tok-secret".into() },
        Req::Ping,
        Req::Prepare {
            txn_id: "tx-1".into(),
            coordinator: "127.0.0.1:8080".into(),
            commit_ts: 99,
            read_ts: 88,
            entries: vec![
                Entry { key: vec![1, 2, 3, 255], value: vec![2, 9, 8, 7], kind: EntryKind::RowPrepared },
                Entry { key: vec![0x22, 1], value: vec![5, 6], kind: EntryKind::UniquePut },
                Entry { key: vec![0x22, 2], value: vec![], kind: EntryKind::UniqueDel },
            ],
        },
        Req::Decide {
            txn_id: "tx-1".into(),
            commit: true,
            watermark: 120,
            index_ops: vec![(vec![0x21, 1], Some(vec![7, 8])), (vec![0x21, 2], None)],
        },
        Req::TxnStatus { txn_id: "tx-1".into(), node: "127.0.0.1:6379".into() },
        Req::ScanBand {
            table_id: 7,
            slot_lo: 0,
            slot_hi: 4095,
            read_ts: 55,
            projected_cols: Some(vec![0, 2]),
            push_filter: Some(filter.clone()),
        },
        Req::ScanRegion {
            table_id: 7,
            region_ids: vec![1, 2, 3],
            read_ts: 55,
            projected_cols: None,
            push_filter: Some(filter),
        },
        Req::ScanColumnar { table_id: 9, read_ts: 77 },
    ];
    for req in &reqs {
        let enc = encode_req(req);
        assert!(is_bin_frame(&enc));
        assert_eq!(decode_req(&enc).expect("decode req"), *req);
    }

    let big_rows: Vec<(Vec<u8>, Vec<u8>)> = (0..64u8)
        .map(|i| (vec![0x1f, i, 0, 1, 2, 3], (0..64u8).map(|j| j.wrapping_mul(37).wrapping_add(100)).collect()))
        .collect();
    let resps = vec![
        Resp::Pong,
        Resp::Vote { yes: true, reason: String::new() },
        Resp::Vote { yes: false, reason: "conflict: committed at ts 5".into() },
        Resp::Ack,
        Resp::Status { outcome: Outcome::Committed { index_ops: vec![(vec![1], Some(vec![2]))] } },
        Resp::Status { outcome: Outcome::Aborted },
        Resp::Status { outcome: Outcome::Unknown },
        Resp::BandRows { rows: big_rows.clone(), error: String::new() },
        Resp::ColumnarRows {
            rows: vec![vec![Value::Null, Value::Int(7), Value::Str("ok".into()), Value::Vector(vec![1.0, 2.0])]],
            error: String::new(),
        },
    ];
    for resp in &resps {
        let enc = encode_resp(resp);
        assert!(is_bin_frame(&enc));
        assert_eq!(decode_resp(&enc).expect("decode resp"), *resp);
    }

    let sample = Resp::BandRows { rows: big_rows, error: String::new() };
    let bin_len = encode_resp(&sample).len();
    let json_len = serde_json::to_vec(&sample).expect("json").len();
    assert!(
        bin_len * 2 < json_len,
        "expected RDB2PC1 ({bin_len}B) < 50% of JSON ({json_len}B)"
    );

    assert!(decode_req(b"not-bin").is_err());
    assert!(decode_req(b"RDB2PC1\x02\x05\x00").is_err());
    assert!(decode_resp(b"RDB2PC1\xff").is_err());
}

#[tokio::test]
async fn conn_pool_reuses_preauthed_binary_conns_and_server_accepts_legacy_json() {
    clear_pool();
    let dir = tempfile::tempdir().expect("tempdir");
    let shared = test_shared(dir.path(), "127.0.0.1:37901", "pool-test-token");
    let listener = server::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let srv = tokio::spawn(server::serve_on(listener, Arc::clone(&shared)));
    tokio::time::sleep(Duration::from_millis(15)).await;

    let (h0, m0) = pool_stats();
    for _ in 0..16 {
        let resp = client::request_authed(&addr, "pool-test-token", &Req::Ping)
            .await
            .expect("pooled ping");
        assert_eq!(resp, Resp::Pong);
    }
    let (h1, m1) = pool_stats();
    assert!(h1 - h0 >= 15, "expected >=15 pool hits, got {}", h1 - h0);
    assert_eq!(m1 - m0, 1, "expected 1 initial connect+auth miss");

    // Legacy single-shot JSON client still works against the exact same server.
    let legacy = client::request_authed_json(&addr, "pool-test-token", &Req::Ping)
        .await
        .expect("legacy json ping");
    assert_eq!(legacy, Resp::Pong);

    srv.abort();
    clear_pool();
}
