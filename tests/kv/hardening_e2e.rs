//! WP2 production-readiness E2E: real-process wire tests for same-slot
//! duplicate key latch dedup (no self-deadlock), KV/JSON/ZSET edge cases,
//! and strict SQL (0x20..0x26) vs Lite stream offset (0x1E) keyspace
//! isolation on one dual-plane node.

use mysql_async::prelude::Queryable;

use crate::common;
use common::lite::{cmd_full_reply, text};
use common::mysql::{ddl, one, run, spawn_node_mysql_yaml, PASS};
use common::{
    cluster_init, cmd_one_shot, mysql_root_conn, spawn_node, wait_leader, wait_mysql_ready,
    wait_resp_ready, TOKEN,
};

#[tokio::test]
async fn same_slot_duplicate_keys_and_edge_commands_do_not_deadlock_or_oom() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut node = spawn_node(dir.path(), 0, true, None);
    wait_resp_ready(&mut node, 15).await;
    let nodes = [node];
    wait_leader(&nodes, 15).await;
    cluster_init(&nodes[0], &[nodes[0].resp.clone()]).await;
    let a = nodes[0].resp.clone();

    // 1. Same-slot duplicate keys in MSET / MGET / DEL must never deadlock
    //    `lock_key_latches`.
    assert_eq!(
        cmd_one_shot(
            &a,
            TOKEN,
            &[b"MSET", b"{wp2}k1", b"a", b"{wp2}k1", b"b", b"{wp2}k2", b"c"]
        )
        .await,
        b"+OK"
    );
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"GET", b"{wp2}k1"]).await,
        b"$1\r\nb"
    );
    let mget = text(
        &cmd_full_reply(
            &a,
            TOKEN,
            &[b"MGET", b"{wp2}k1", b"{wp2}k1", b"{wp2}k2"],
            80,
        )
        .await,
    );
    assert_eq!(mget, "*3\r\n$1\r\nb\r\n$1\r\nb\r\n$1\r\nc\r\n");
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"DEL", b"{wp2}k1", b"{wp2}k1", b"{wp2}k2"]).await,
        b":2"
    );

    // 2. SMOVE same src/dst preserves membership without deadlock.
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"SADD", b"{wp2}set", b"m1"]).await,
        b":1"
    );
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"SMOVE", b"{wp2}set", b"{wp2}set", b"m1"]).await,
        b":1"
    );
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"SISMEMBER", b"{wp2}set", b"m1"]).await,
        b":1"
    );

    // 3. SETRANGE empty existing/missing key with "" deletes empty key.
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"SETRANGE", b"{wp2}empty", b"0", b""]).await,
        b":0"
    );
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"EXISTS", b"{wp2}empty"]).await,
        b":0"
    );

    // 4. Negative COUNT on HSCAN returns -ERR without OOM.
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"HSET", b"{wp2}h", b"f", b"v"]).await,
        b":1"
    );
    let hscan_neg =
        text(&cmd_one_shot(&a, TOKEN, &[b"HSCAN", b"{wp2}h", b"0", b"COUNT", b"-5"]).await);
    assert!(hscan_neg.starts_with("-ERR"), "{hscan_neg}");

    // 5. Deeply nested JSON.SET rejects cleanly (no stack overflow).
    let deep = format!("{}1{}", "[".repeat(160), "]".repeat(160));
    let jset = text(
        &cmd_one_shot(
            &a,
            TOKEN,
            &[b"JSON.SET", b"{wp2}deep", b"$", deep.as_bytes()],
        )
        .await,
    );
    assert!(jset.starts_with("-ERR"), "deep JSON must error: {jset}");

    // 6. ZRANGE ... BYLEX REV matches ZREVRANGEBYLEX (Redis 6.2+).
    assert_eq!(
        cmd_one_shot(
            &a,
            TOKEN,
            &[b"ZADD", b"{wp2}z", b"0", b"a", b"0", b"b", b"0", b"c", b"0", b"d"]
        )
        .await,
        b":4"
    );
    let z_unified = cmd_full_reply(
        &a,
        TOKEN,
        &[b"ZRANGE", b"{wp2}z", b"[d", b"[b", b"BYLEX", b"REV"],
        80,
    )
    .await;
    let z_legacy =
        cmd_full_reply(&a, TOKEN, &[b"ZREVRANGEBYLEX", b"{wp2}z", b"[d", b"[b"], 80).await;
    assert_eq!(z_unified, z_legacy);
    assert_eq!(text(&z_unified), "*3\r\n$1\r\nd\r\n$1\r\nc\r\n$1\r\nb\r\n");
}

#[tokio::test]
async fn sql_and_lite_stream_keyspaces_are_isolated_on_same_node() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut node = spawn_node_mysql_yaml(dir.path(), 0, true, None, "");
    wait_resp_ready(&mut node, 15).await;
    wait_mysql_ready(&node, 15).await;
    let nodes = [node];
    wait_leader(&nodes, 15).await;
    cluster_init(&nodes[0], &[nodes[0].resp.clone()]).await;
    let a = nodes[0].resp.clone();
    let mut mc = mysql_root_conn(&nodes[0], PASS).await;

    // 1. Seed SQL table + secondary & unique indexes (writes 0x20/0x21/0x22).
    ddl(
        &mut mc,
        "CREATE TABLE iso_t (id BIGINT PRIMARY KEY, code VARCHAR(32) UNIQUE, tag VARCHAR(32))",
    )
    .await;
    ddl(&mut mc, "CREATE INDEX idx_tag ON iso_t (tag)").await;
    run(
        &mut mc,
        "INSERT INTO iso_t VALUES (1, 'c1', 't1'), (2, 'c2', 't2')",
    )
    .await;

    // 2. Seed two Lite streams with consumer groups + committed offsets
    //    (writes KIND_STREAM_OFFSET = 0x1E, never colliding with 0x20).
    for stream in ["orders/q0", "events/q0"] {
        let id =
            text(&cmd_one_shot(&a, TOKEN, &[b"XADD", stream.as_bytes(), b"*", b"k", b"v"]).await);
        assert!(id.starts_with('$'), "xadd {stream}: {id}");
        let entry_id = id.lines().nth(1).expect("entry id").to_string();
        assert_eq!(
            cmd_one_shot(
                &a,
                TOKEN,
                &[b"XGROUP", b"CREATE", stream.as_bytes(), b"g1", b"0-0"]
            )
            .await,
            b"+OK"
        );
        let _ = cmd_full_reply(
            &a,
            TOKEN,
            &[
                b"XREADGROUP",
                b"GROUP",
                b"g1",
                b"c1",
                b"STREAMS",
                stream.as_bytes(),
                b">",
            ],
            80,
        )
        .await;
        assert_eq!(
            cmd_one_shot(
                &a,
                TOKEN,
                &[b"XACK", stream.as_bytes(), b"g1", entry_id.as_bytes()]
            )
            .await,
            b":1"
        );
    }

    // 3. RESP KEYS * must NOT expose SQL internal keys (0x20/0x21/0x22).
    let keys_reply = text(&cmd_full_reply(&a, TOKEN, &[b"KEYS", b"*"], 80).await);
    assert!(keys_reply.contains("orders/q0"), "{keys_reply}");
    assert!(keys_reply.contains("events/q0"), "{keys_reply}");
    assert!(
        !keys_reply.contains("iso_t"),
        "SQL table keys leaked into RESP KEYS *: {keys_reply}"
    );

    // 4. Destroying a Lite group & stream must NOT damage SQL table or indexes.
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"XGROUP", b"DESTROY", b"orders/q0", b"g1"]).await,
        b":1"
    );
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"DEL", b"orders/q0"]).await,
        b":1"
    );
    assert_eq!(
        one(&mut mc, "SELECT COUNT(*) FROM iso_t").await,
        common::mysql::s("2")
    );
    assert_eq!(
        one(&mut mc, "SELECT code FROM iso_t WHERE tag = 't2'").await,
        common::mysql::s("c2")
    );

    // 5. Dropping the SQL table must NOT damage the remaining Lite stream or its offset.
    mc.query_drop("DROP TABLE iso_t").await.expect("drop table");
    assert_eq!(
        cmd_one_shot(&a, TOKEN, &[b"XLEN", b"events/q0"]).await,
        b":1"
    );
    let groups = text(&cmd_full_reply(&a, TOKEN, &[b"XINFO", b"GROUPS", b"events/q0"], 80).await);
    assert!(
        groups.contains("g1"),
        "Lite group wiped by SQL DROP TABLE: {groups}"
    );
}
