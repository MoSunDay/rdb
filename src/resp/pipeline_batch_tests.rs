//! Unit tests for `resp::pipeline_batch` (split from `pipeline_batch.rs` in `20-4`).

use super::*;
use crate::state::testutil;
use crate::tx::watch::value_hash;

fn cmd(parts: &[&[u8]]) -> Vec<Vec<u8>> {
    parts.iter().map(|p| p.to_vec()).collect()
}

#[tokio::test]
async fn pipeline_writes_invalidate_cross_conn_watch_and_preserve_watches_on_noop() {
    let mut conf = testutil::test_config();
    conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let sh = testutil::shared_with(conf);
    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;

    // 1. Cross-connection WATCH hash must change after pipelined SET / INCR / HSET / DEL.
    let h_before = value_hash(&sh.store, prefix, b"wk");
    let mut conn_b = ConnState::default();
    let mut out = Vec::new();
    let n = try_exec_write_run(
        &sh,
        &[cmd(&[b"SET", b"wk", b"10"]), cmd(&[b"SET", b"wk2", b"20"])],
        &mut conn_b,
        &mut out,
    )
    .await;
    assert_eq!(n, 2);
    assert_eq!(out, b"+OK\r\n+OK\r\n");
    let h_after_set = value_hash(&sh.store, prefix, b"wk");
    assert_ne!(h_before, h_after_set, "WATCH must detect pipelined SET");

    out.clear();
    let n = try_exec_write_run(
        &sh,
        &[cmd(&[b"INCR", b"wk"]), cmd(&[b"INCRBY", b"wk", b"5"])],
        &mut conn_b,
        &mut out,
    )
    .await;
    assert_eq!(n, 2);
    assert_eq!(out, b":11\r\n:16\r\n");
    let h_after_incr = value_hash(&sh.store, prefix, b"wk");
    assert_ne!(h_after_set, h_after_incr, "WATCH must detect pipelined INCR");

    // 2. Failing/no-op pipelined INCR on non-int must NOT spuriously clear conn.watches.
    let mut conn_a = ConnState::default();
    conn_a.watches.push(crate::tx::session::WatchEntry { prefix: prefix.to_vec(), key: b"wk".to_vec(), hash: h_after_incr });
    out.clear();
    let _ = try_exec_write_run(
        &sh,
        &[cmd(&[b"SET", b"nan1", b"abc"]), cmd(&[b"SET", b"nan2", b"def"])],
        &mut conn_b,
        &mut out,
    )
    .await;
    out.clear();
    let n = try_exec_write_run(
        &sh,
        &[cmd(&[b"INCR", b"nan1"]), cmd(&[b"INCR", b"nan2"])],
        &mut conn_a,
        &mut out,
    )
    .await;
    assert_eq!(n, 2);
    assert!(
        conn_a.watches.iter().any(|w| w.key == b"wk"),
        "no-op/error pipeline run must not clear connection watches"
    );

    // 3. Pipelined SET with past EXAT must be immediately expired on read.
    out.clear();
    let n = try_exec_write_run(
        &sh,
        &[
            cmd(&[b"SET", b"past1", b"v1", b"EXAT", b"1"]),
            cmd(&[b"SET", b"past2", b"v2", b"EXAT", b"1"]),
        ],
        &mut conn_b,
        &mut out,
    )
    .await;
    assert_eq!(n, 2);
    assert_eq!(out, b"+OK\r\n+OK\r\n");
    let mut rout = Vec::new();
    let rn = crate::resp::pipeline_read::try_exec_read_run(
        &sh,
        &[cmd(&[b"GET", b"past1"]), cmd(&[b"GET", b"past2"])],
        2,
        &mut rout,
    );
    assert_eq!(rn, 2);
    assert_eq!(rout, b"$-1\r\n$-1\r\n");
    rout.clear();
    let rn2 = crate::resp::pipeline_read::try_exec_read_run(
        &sh,
        &[cmd(&[b"EXISTS", b"past1"]), cmd(&[b"EXISTS", b"past2"])],
        2,
        &mut rout,
    );
    assert_eq!(rn2, 2);
    assert_eq!(rout, b":0\r\n:0\r\n");
}

#[tokio::test]
async fn pipeline_struct_zset_list_xadd_pfadd_wrongtype_watch_and_pubsub() {
    let mut conf = crate::state::testutil::test_config();
    conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = crate::state::testutil::shared_with(conf);
    let mut conn = ConnState::default();
    let mut out = Vec::new();

    let cmds_seed = vec![
        vec![b"SET".to_vec(), b"strk".to_vec(), b"hello".to_vec()],
        vec![b"SET".to_vec(), b"strk2".to_vec(), b"world".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &cmds_seed, &mut conn, &mut out).await, 2);

    out.clear();
    let zcmds = vec![
        vec![b"ZADD".to_vec(), b"zk".to_vec(), b"1.5".to_vec(), b"a".to_vec(), b"2.5".to_vec(), b"b".to_vec()],
        vec![b"ZADD".to_vec(), b"strk".to_vec(), b"1".to_vec(), b"x".to_vec()],
        vec![b"ZREM".to_vec(), b"zk".to_vec(), b"a".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &zcmds, &mut conn, &mut out).await, 3);
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains(":2\r\n") && s.contains("WRONGTYPE") && s.contains(":1\r\n"), "got {s:?}");

    out.clear();
    let lcmds = vec![
        vec![b"LPUSH".to_vec(), b"lk".to_vec(), b"v1".to_vec(), b"v2".to_vec()],
        vec![b"LPOP".to_vec(), b"lk".to_vec()],
        vec![b"LPUSH".to_vec(), b"strk".to_vec(), b"v3".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &lcmds, &mut conn, &mut out).await, 3);
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains(":2\r\n") && s.contains("$2\r\nv2\r\n") && s.contains("WRONGTYPE"), "got {s:?}");

    out.clear();
    let xcmds = vec![
        vec![b"XADD".to_vec(), b"s/0".to_vec(), b"*".to_vec(), b"k".to_vec(), b"1".to_vec()],
        vec![b"XADD".to_vec(), b"s/0".to_vec(), b"*".to_vec(), b"k".to_vec(), b"2".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &xcmds, &mut conn, &mut out).await, 2);
    assert!(out.starts_with(b"$"), "expected bulk ID replies, got {:?}", String::from_utf8_lossy(&out));

    let prefix = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    conn.watches.push(crate::tx::session::WatchEntry { prefix: prefix.to_vec(), key: b"hk".to_vec(), hash: 1 });
    out.clear();
    let pcmds = vec![
        vec![b"PFADD".to_vec(), b"hk".to_vec(), b"a".to_vec(), b"b".to_vec()],
        vec![b"PFADD".to_vec(), b"hk".to_vec(), b"a".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &pcmds, &mut conn, &mut out).await, 2);
    assert_eq!(out, b":1\r\n:0\r\n");
    assert!(conn.watches.is_empty(), "PFADD mutation must clear conn.watches");

    let mut sub = crate::resp::pubsub::new_session(99, Arc::clone(&shared.wait_hub.pubsub));
    let mut sub_out = Vec::new();
    let mut close = false;
    assert!(crate::resp::pubsub::try_handle_conn_cmd(
        &mut sub,
        &[b"SUBSCRIBE".to_vec(), b"ch1".to_vec()],
        2,
        &mut sub_out,
        &mut close,
    ));
    out.clear();
    let pub_cmds = vec![
        vec![b"PUBLISH".to_vec(), b"ch1".to_vec(), b"m1".to_vec()],
        vec![b"PUBLISH".to_vec(), b"ch1".to_vec(), b"m2".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &pub_cmds, &mut conn, &mut out).await, 2);
    assert_eq!(out, b":1\r\n:1\r\n");
    let p1 = crate::resp::pubsub::try_recv_push(&mut sub).expect("push 1");
    let p2 = crate::resp::pubsub::try_recv_push(&mut sub).expect("push 2");
    let mut wire2 = Vec::new();
    let mut wire3 = Vec::new();
    crate::resp::pubsub::append_push_msg(&mut wire2, &p1, 2);
    crate::resp::pubsub::append_push_msg(&mut wire3, &p2, 3);
    assert_eq!(wire2, b"*3\r\n$7\r\nmessage\r\n$3\r\nch1\r\n$2\r\nm1\r\n");
    assert_eq!(wire3, b">3\r\n$7\r\nmessage\r\n$3\r\nch1\r\n$2\r\nm2\r\n");
}

#[tokio::test]
async fn pipeline_struct_xadd_wrongtype_and_typed_filter_regression() {
    let mut conf = crate::state::testutil::test_config();
    conf.keyspace_layout = crate::storage_port::keyspace::KeyspaceLayout::OrderedNative;
    let shared = crate::state::testutil::shared_with(conf);
    let mut conn = ConnState::default();
    let mut out = Vec::new();
    let zrun = vec![
        vec![b"ZADD".to_vec(), b"zk".to_vec(), b"1".to_vec(), b"a".to_vec()],
        vec![b"ZADD".to_vec(), b"zk".to_vec(), b"2".to_vec(), b"b".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &zrun, &mut conn, &mut out).await, 2);
    let lrun = vec![
        vec![b"LPUSH".to_vec(), b"lk".to_vec(), b"x".to_vec()],
        vec![b"RPUSH".to_vec(), b"lk".to_vec(), b"y".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &lrun, &mut conn, &mut out).await, 2);
    let xrun = vec![
        vec![b"XADD".to_vec(), b"sk/0".to_vec(), b"*".to_vec(), b"f".to_vec(), b"1".to_vec()],
        vec![b"XADD".to_vec(), b"sk/0".to_vec(), b"*".to_vec(), b"f".to_vec(), b"2".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &xrun, &mut conn, &mut out).await, 2);
    let pfx = crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
    assert!(typed_key_filter::might_be_typed(&shared.store, pfx, b"zk"));
    assert!(typed_key_filter::might_be_typed(&shared.store, pfx, b"lk"));
    assert!(typed_key_filter::might_be_typed(&shared.store, pfx, b"sk/0"));

    let srun = vec![
        vec![b"SET".to_vec(), b"str_stream/0".to_vec(), b"v1".to_vec()],
        vec![b"SET".to_vec(), b"other_k".to_vec(), b"v2".to_vec()],
    ];
    out.clear();
    assert_eq!(try_exec_write_run(&shared, &srun, &mut conn, &mut out).await, 2);
    out.clear();
    let bad_xadd = vec![
        vec![b"XADD".to_vec(), b"str_stream/0".to_vec(), b"*".to_vec(), b"f".to_vec(), b"1".to_vec()],
        vec![b"XADD".to_vec(), b"str_stream/0".to_vec(), b"*".to_vec(), b"f".to_vec(), b"2".to_vec()],
    ];
    assert_eq!(try_exec_write_run(&shared, &bad_xadd, &mut conn, &mut out).await, 2);
    let reply = String::from_utf8_lossy(&out);
    assert!(reply.contains("WRONGTYPE"), "expected WRONGTYPE, got: {reply}");
}
