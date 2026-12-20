//! 02-2 slot-free `KeyspaceLayout::OrderedNative` end-to-end verification:
//! 1) Real RESP2 TCP server (`rdb::resp::serve`): multi-key commands (`MSET`/`MGET`/
//!    `DEL`/`EXISTS`/`SINTER`/`SUNIONSTORE`/`RENAME`) and cross-key `MULTI`/`EXEC`
//!    succeed across arbitrary untagged keys with ZERO `CROSSSLOT` / `MOVED` errors
//!    and ZERO `"<slot>/"` physical keys written;
//! 2) SQL tables (`CREATE TABLE`, `INSERT`, `CREATE INDEX`, `CREATE UNIQUE INDEX`,
//!    `SELECT`, `UPDATE`, `BEGIN/COMMIT`, `DROP INDEX`, `floor::scan_max_ts`,
//!    `gc::sweep`) run strictly over contiguous `0x1F`/`0x1E` keys with ZERO
//!    16,384-slot scatter.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use rdb::sql::exec::{self, SqlSession};
use rdb::sql::parse::parse_statement;
use rdb::sql::storage::gc;
use rdb::sql::tx::floor;
use rdb::storage_port::keyspace::{
    KeyspaceLayout, KV_SLOT_FREE_PREFIX, NAMESPACE_SQL_IDX, NAMESPACE_SQL_ROW,
};
use rdb::{conf, monitor, resp, state, store, topology};

fn ordered_shared(tag: &str) -> state::Shared {
    let dir = std::env::temp_dir().join(format!("rdb-slotfree-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conf = conf::Config {
        bind: format!("127.0.0.1:{tag}"),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("127.0.0.1:{}", tag.parse::<u16>().unwrap() + 100),
        raft_token: "test-token".to_string(),
        keyspace_layout: KeyspaceLayout::OrderedNative,
        ..Default::default()
    };
    let path = store::data_path(&conf.store_path, &conf.bind);
    let st = store::open(path.to_str().unwrap()).unwrap();
    state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    }
}

fn encode_resp(args: &[&[u8]]) -> Vec<u8> {
    let mut buf = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        buf.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        buf.extend_from_slice(a);
        buf.extend_from_slice(b"\r\n");
    }
    buf
}

async fn send_cmd(stream: &mut TcpStream, args: &[&[u8]]) -> Vec<u8> {
    stream.write_all(&encode_resp(args)).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("resp read timeout")
        .unwrap();
    buf.truncate(n);
    buf
}

fn has_legacy_slot_key(store: &store::Store) -> bool {
    let mut found = false;
    let _ = store::ops::for_each_from(store, b"0/", false, &mut |k, _| {
        let digits = k.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && digits <= 5 && k.get(digits) == Some(&b'/') {
            found = true;
            return false;
        }
        true
    });
    found
}

#[tokio::test]
async fn ordered_native_redis_multikey_has_zero_crossslot_and_zero_slot_keys() {
    let sh = Arc::new(ordered_shared("41101"));
    assert!(!rdb::ds::setops::same_slot(&[
        b"alpha".to_vec(),
        b"beta".to_vec()
    ]));

    let listener = resp::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(resp::serve(listener, Arc::clone(&sh)));
    let mut conn = TcpStream::connect(addr).await.unwrap();
    assert_eq!(
        send_cmd(&mut conn, &[b"AUTH", b"test-token"]).await,
        b"+OK\r\n"
    );

    assert_eq!(
        send_cmd(&mut conn, &[b"MSET", b"alpha", b"1", b"beta", b"2"]).await,
        b"+OK\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"MGET", b"alpha", b"beta"]).await,
        b"*2\r\n$1\r\n1\r\n$1\r\n2\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"EXISTS", b"alpha", b"beta"]).await,
        b":2\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"RENAME", b"alpha", b"gamma"]).await,
        b"+OK\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"GET", b"gamma"]).await,
        b"$1\r\n1\r\n"
    );

    assert_eq!(
        send_cmd(&mut conn, &[b"SADD", b"set_one", b"x", b"y"]).await,
        b":2\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"SADD", b"set_two", b"y", b"z"]).await,
        b":2\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"SINTER", b"set_one", b"set_two"]).await,
        b"*1\r\n$1\r\ny\r\n"
    );
    assert_eq!(
        send_cmd(
            &mut conn,
            &[b"SUNIONSTORE", b"set_dst", b"set_one", b"set_two"]
        )
        .await,
        b":3\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"DEL", b"gamma", b"beta"]).await,
        b":2\r\n"
    );

    // Cross-slot MULTI/EXEC across arbitrary untagged keys must succeed without CROSSSLOT.
    assert_eq!(send_cmd(&mut conn, &[b"MULTI"]).await, b"+OK\r\n");
    assert_eq!(
        send_cmd(&mut conn, &[b"SET", b"tx_alpha", b"10"]).await,
        b"+QUEUED\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"SET", b"tx_beta", b"20"]).await,
        b"+QUEUED\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"EXEC"]).await,
        b"*2\r\n+OK\r\n+OK\r\n"
    );
    assert_eq!(
        send_cmd(&mut conn, &[b"MGET", b"tx_alpha", b"tx_beta"]).await,
        b"*2\r\n$2\r\n10\r\n$2\r\n20\r\n"
    );

    srv.abort();

    assert!(
        !has_legacy_slot_key(&sh.store),
        "OrderedNative must write zero legacy slot keys"
    );
    let mut saw_kv = false;
    store::ops::for_each_prefix(&sh.store, &[KV_SLOT_FREE_PREFIX.to_vec()], &mut |_, _| {
        saw_kv = true;
        false
    })
    .unwrap();
    assert!(saw_kv, "OrderedNative KV keys must reside under `kv/`");
}

#[tokio::test]
async fn ordered_native_sql_uses_contiguous_0x1f_0x1e_keys_with_zero_slot_scatter() {
    let sh = ordered_shared("41102");
    let mut sess = SqlSession::default();

    for sql in [
        "CREATE TABLE items (id BIGINT PRIMARY KEY, code VARCHAR(32) UNIQUE, cat VARCHAR(32))",
        "CREATE INDEX idx_cat ON items (cat)",
        "INSERT INTO items VALUES (1, 'c1', 'book'), (2, 'c2', 'book'), (3, 'c3', 'game')",
        "UPDATE items SET cat = 'novel' WHERE id = 2",
        "BEGIN",
        "UPDATE items SET code = 'c3_new' WHERE id = 3",
        "COMMIT",
    ] {
        exec::execute(&sh, &mut sess, parse_statement(sql).unwrap())
            .await
            .unwrap_or_else(|e| panic!("sql failed ({sql}): {e:?}"));
    }

    let out = exec::execute(
        &sh,
        &mut sess,
        parse_statement("SELECT id, code, cat FROM items ORDER BY id").unwrap(),
    )
    .await
    .unwrap();
    let exec::ExecOutcome::Rows { rows, .. } = out else {
        panic!("expected rows");
    };
    assert_eq!(rows.len(), 3);

    assert!(
        !has_legacy_slot_key(&sh.store),
        "OrderedNative SQL must write zero legacy slot keys"
    );
    let mut saw_row = false;
    let mut saw_idx = false;
    store::ops::for_each_from(&sh.store, &[NAMESPACE_SQL_IDX], false, &mut |k, _| {
        if k.first() == Some(&NAMESPACE_SQL_IDX) {
            saw_idx = true;
        } else if k.first() == Some(&NAMESPACE_SQL_ROW) {
            saw_row = true;
        } else {
            return false;
        }
        true
    })
    .unwrap();
    assert!(
        saw_row && saw_idx,
        "expected contiguous 0x1F rows and 0x1E indexes"
    );

    let max_ts = floor::scan_max_ts(&sh.store);
    assert!(
        max_ts >= 3,
        "scan_max_ts must observe 0x1F versions (got {max_ts})"
    );
    let swept = gc::sweep(&sh.store, max_ts + 1, &HashSet::new());
    assert!(
        swept >= 1,
        "gc::sweep must reclaim shadowed 0x1F MVCC versions"
    );

    exec::execute(
        &sh,
        &mut sess,
        parse_statement("DROP INDEX idx_cat ON items").unwrap(),
    )
    .await
    .unwrap();
}
