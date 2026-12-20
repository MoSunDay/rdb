//! 04-1 OrderedNative zero-CROSSSLOT multi-key/tx/Streams/HyperLogLog/SCAN-expiry/
//! JSON/FT/VSIM-nil & StoragePort multi-model alignment end-to-end suite.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;

use rdb::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
use rdb::storage_port::redis_port;
use rdb::storage_port::types::{LogAppendInput, SearchDoc};
use rdb::{resp, store};

use crate::redis_protocol_conformance_e2e::{cmd, ordered_shared};

fn has_legacy_slot_keys(st: &store::Store) -> bool {
    let mut found = false;
    let _ = store::ops::for_each_from(st, b"0/", false, &mut |k, _| {
        if k.first().is_some_and(u8::is_ascii_digit) {
            if let Some(pos) = k.iter().position(|&b| b == b'/') {
                if pos > 0 && pos <= 5 && k[..pos].iter().all(u8::is_ascii_digit) {
                    found = true;
                    return false;
                }
            }
            true
        } else {
            false
        }
    });
    found
}

#[tokio::test]
async fn ordered_native_zero_crossslot_all_families_scan_streams_hll_json_ft_vsim() {
    let sh = ordered_shared("41402");
    let listener = resp::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(resp::serve(listener, Arc::clone(&sh)));

    let mut c = TcpStream::connect(addr).await.unwrap();
    assert_eq!(
        cmd(&mut c, &[b"AUTH", b"default", b"test-token"]).await,
        b"+OK\r\n"
    );

    // 1) Cross-key multi-key commands across untagged keys (zero CROSSSLOT!)
    assert_eq!(
        cmd(&mut c, &[b"MSET", b"k_alpha", b"1", b"k_beta", b"2"]).await,
        b"+OK\r\n"
    );
    let mg = cmd(&mut c, &[b"MGET", b"k_alpha", b"k_beta", b"k_missing"]).await;
    assert_eq!(mg, b"*3\r\n$1\r\n1\r\n$1\r\n2\r\n$-1\r\n");
    assert_eq!(
        cmd(&mut c, &[b"RENAME", b"k_alpha", b"k_gamma"]).await,
        b"+OK\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"EXISTS", b"k_gamma", b"k_beta"]).await,
        b":2\r\n"
    );

    // Set + ZSet + Bitmap + HyperLogLog multi-key without hash tags
    let _ = cmd(&mut c, &[b"SADD", b"set_a", b"1", b"2"]).await;
    let _ = cmd(&mut c, &[b"SADD", b"set_b", b"2", b"3"]).await;
    assert_eq!(
        cmd(&mut c, &[b"SUNIONSTORE", b"set_u", b"set_a", b"set_b"]).await,
        b":3\r\n"
    );
    let _ = cmd(&mut c, &[b"ZADD", b"z_a", b"1", b"x"]).await;
    let _ = cmd(&mut c, &[b"ZADD", b"z_b", b"2", b"y"]).await;
    assert_eq!(
        cmd(&mut c, &[b"ZUNIONSTORE", b"z_u", b"2", b"z_a", b"z_b"]).await,
        b":2\r\n"
    );
    let _ = cmd(&mut c, &[b"SETBIT", b"bm_a", b"3", b"1"]).await;
    let _ = cmd(&mut c, &[b"SETBIT", b"bm_b", b"5", b"1"]).await;
    assert_eq!(
        cmd(&mut c, &[b"BITOP", b"OR", b"bm_or", b"bm_a", b"bm_b"]).await,
        b":1\r\n"
    );
    assert_eq!(cmd(&mut c, &[b"BITCOUNT", b"bm_or"]).await, b":2\r\n");

    assert_eq!(
        cmd(&mut c, &[b"PFADD", b"hll_a", b"u1", b"u2", b"u3"]).await,
        b":1\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"PFADD", b"hll_b", b"u3", b"u4", b"u5"]).await,
        b":1\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"PFCOUNT", b"hll_a", b"hll_b"]).await,
        b":5\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"PFMERGE", b"hll_m", b"hll_a", b"hll_b"]).await,
        b"+OK\r\n"
    );
    assert_eq!(cmd(&mut c, &[b"PFCOUNT", b"hll_m"]).await, b":5\r\n");
    assert!(cmd(&mut c, &[b"PFCOUNT", b"k_beta"])
        .await
        .starts_with(b"-WRONGTYPE "));

    // Blocking BLPOP & BZPOPMIN + WATCH/MULTI/EXEC across untagged keys
    let _ = cmd(&mut c, &[b"RPUSH", b"list_two", b"item1"]).await;
    let bl = cmd(&mut c, &[b"BLPOP", b"list_one", b"list_two", b"1"]).await;
    assert_eq!(bl, b"*2\r\n$8\r\nlist_two\r\n$5\r\nitem1\r\n");
    let bz = cmd(&mut c, &[b"BZPOPMIN", b"z_empty_1", b"z_a", b"1"]).await;
    assert_eq!(bz, b"*3\r\n$3\r\nz_a\r\n$1\r\nx\r\n$1\r\n1\r\n");
    assert_eq!(
        cmd(&mut c, &[b"WATCH", b"k_gamma", b"k_beta"]).await,
        b"+OK\r\n"
    );
    assert_eq!(cmd(&mut c, &[b"MULTI"]).await, b"+OK\r\n");
    assert_eq!(
        cmd(&mut c, &[b"SET", b"k_gamma", b"100"]).await,
        b"+QUEUED\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"SET", b"k_beta", b"200"]).await,
        b"+QUEUED\r\n"
    );
    assert_eq!(cmd(&mut c, &[b"EXEC"]).await, b"*2\r\n+OK\r\n+OK\r\n");

    // 2) SCAN cursor completeness + expired key MUST NOT appear in SCAN/KEYS
    let _ = cmd(&mut c, &[b"SET", b"exp_soon", b"bye", b"PX", b"25"]).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let keys_all = String::from_utf8_lossy(&cmd(&mut c, &[b"KEYS", b"*"]).await).into_owned();
    assert!(!keys_all.contains("exp_soon"));
    let (mut cursor, mut seen) = ("0".to_string(), HashSet::new());
    for _ in 0..100 {
        let raw = cmd(&mut c, &[b"SCAN", cursor.as_bytes(), b"COUNT", b"3"]).await;
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("exp_soon"));
        let lines: Vec<&str> = text.split("\r\n").collect();
        let next_cur = lines[2].to_string();
        let mut idx = 4;
        while idx + 1 < lines.len() {
            if lines[idx].starts_with('$') {
                assert!(seen.insert(lines[idx + 1].to_string()));
                idx += 2;
            } else {
                idx += 1;
            }
        }
        if next_cur == "0" {
            break;
        }
        cursor = next_cur;
    }
    assert!(seen.len() >= 8 && seen.contains("k_gamma") && seen.contains("hll_m"));

    // 3) Streams consumer-group lifecycle (including shorthand `0` id) in OrderedNative
    let id1 = cmd(&mut c, &[b"XADD", b"orders/q0", b"*", b"item", b"book"]).await;
    let id_str = String::from_utf8_lossy(&id1)
        .split("\r\n")
        .nth(1)
        .unwrap()
        .to_string();
    let xg = cmd(&mut c, &[b"XGROUP", b"CREATE", b"orders/q0", b"g1", b"0"]).await;
    assert_eq!(xg, b"+OK\r\n");
    let rg = cmd(
        &mut c,
        &[
            b"XREADGROUP",
            b"GROUP",
            b"g1",
            b"c1",
            b"STREAMS",
            b"orders/q0",
            b">",
        ],
    )
    .await;
    assert!(String::from_utf8_lossy(&rg).contains("book"));
    let xp = cmd(&mut c, &[b"XPENDING", b"orders/q0", b"g1"]).await;
    assert!(String::from_utf8_lossy(&xp).contains(":1\r\n"));
    let xc = cmd(
        &mut c,
        &[
            b"XCLAIM",
            b"orders/q0",
            b"g1",
            b"c2",
            b"0",
            id_str.as_bytes(),
        ],
    )
    .await;
    assert!(String::from_utf8_lossy(&xc).contains("book"));
    assert_eq!(
        cmd(&mut c, &[b"XACK", b"orders/q0", b"g1", id_str.as_bytes()]).await,
        b":1\r\n"
    );
    let xi = cmd(&mut c, &[b"XINFO", b"STREAM", b"orders/q0"]).await;
    assert!(String::from_utf8_lossy(&xi).contains("length"));
    assert_eq!(
        cmd(&mut c, &[b"XDEL", b"orders/q0", id_str.as_bytes()]).await,
        b":1\r\n"
    );

    // 4) JSON.* + FT.* + VSIM (missing key returns nil in RESP2 & RESP3)
    assert_eq!(
        cmd(&mut c, &[b"JSON.SET", b"j_one", b"$", b"{\"a\":1}"]).await,
        b"+OK\r\n"
    );
    assert_eq!(
        cmd(&mut c, &[b"JSON.SET", b"j_two", b"$", b"{\"a\":2}"]).await,
        b"+OK\r\n"
    );
    let jm =
        String::from_utf8_lossy(&cmd(&mut c, &[b"JSON.MGET", b"j_one", b"j_two", b"$.a"]).await)
            .into_owned();
    assert!(jm.contains("1") && jm.contains("2"));
    assert_eq!(
        cmd(
            &mut c,
            &[b"FT.CREATE", b"idx_r", b"SCHEMA", b"title", b"TEXT"]
        )
        .await,
        b"+OK\r\n"
    );
    assert_eq!(
        cmd(
            &mut c,
            &[b"FT.ADD", b"idx_r", b"d1", b"{\"title\":\"redis resp3\"}"]
        )
        .await,
        b":1\r\n"
    );
    let ft = String::from_utf8_lossy(&cmd(&mut c, &[b"FT.SEARCH", b"idx_r", b"resp3"]).await)
        .into_owned();
    assert!(ft.contains("d1"));
    assert_eq!(
        cmd(
            &mut c,
            &[b"VADD", b"vset1", b"VALUES", b"2", b"e1", b"1", b"0"]
        )
        .await,
        b":1\r\n"
    );
    let vs =
        String::from_utf8_lossy(&cmd(&mut c, &[b"VSIM", b"vset1", b"VALUES", b"1", b"0"]).await)
            .into_owned();
    assert!(vs.contains("e1"));
    assert_eq!(
        cmd(&mut c, &[b"VSIM", b"vset_missing", b"VALUES", b"1", b"0"]).await,
        b"$-1\r\n"
    );
    let _ = cmd(&mut c, &[b"HELLO", b"3"]).await;
    assert_eq!(
        cmd(&mut c, &[b"VSIM", b"vset_missing", b"VALUES", b"1", b"0"]).await,
        b"_\r\n"
    );

    // 5) StoragePort multi-model alignment & ZERO legacy `<slot>/` keys on disk
    redis_port::json_port_put(&sh, "c", "1", &serde_json::json!({"ok": true})).unwrap();
    assert!(redis_port::json_port_get(&sh, "c", "1").unwrap().is_some());
    redis_port::search_port_put(
        &sh,
        "s",
        &SearchDoc {
            id: "1".into(),
            source_json: "{}".into(),
            vector: None,
        },
    )
    .unwrap();
    assert_eq!(redis_port::search_port_scan(&sh, "s", 10).unwrap().len(), 1);
    assert_eq!(
        redis_port::log_port_append(
            &sh,
            "t",
            0,
            &[LogAppendInput {
                ts_ms: 1,
                flags: 0,
                key: vec![],
                value: b"m".to_vec(),
                headers: vec![],
            }],
        )
        .unwrap(),
        0
    );

    srv.abort();
    assert!(
        !has_legacy_slot_keys(&sh.store),
        "OrderedNative leaked legacy <slot>/ keys!"
    );
    let mut saw_kv = false;
    store::ops::for_each_prefix(&sh.store, &[KV_SLOT_FREE_PREFIX.to_vec()], &mut |_, _| {
        saw_kv = true;
        false
    })
    .unwrap();
    assert!(saw_kv);
}
