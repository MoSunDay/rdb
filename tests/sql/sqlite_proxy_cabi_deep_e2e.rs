//! Deep-water C-ABI (`librdb_sqlite_proxy.so`, 0 `libsqlite3`) & Hrana HTTP v2/v3 E2E (`31-1`):
//! 1. 4-process `ctypes` UDS contention (`sqlite3_busy_timeout` + `BEGIN IMMEDIATE` conservation);
//! 2. `sqlite3_prepare_v3` `pzTail` pointer loop across DDL/DML/SELECT & all 5 SQLite column types;
//! 3. Active 50-row uncommitted txn `SIGKILL` atomic rollback + idle handle transparent reconnect;
//! 4. Concurrent Hrana HTTP v2/v3 batch error rollback + 500-key `UPDATE/DELETE IN` C-ABI interop.

use std::io::{BufRead, BufReader, Read as StdRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;
use crate::sqlite_proxy_cabi_chaos_e2e::{
    locate_proxy_cdylib, spawn_standalone, stderr_tail, wait_uds_ready, ChildGuard,
};

pub(crate) fn locate_proxy_assert_zero_sqlite3() -> PathBuf {
    let so = locate_proxy_cdylib();
    if cfg!(target_os = "linux") {
        let out = Command::new("ldd").arg(&so).output().expect("run ldd");
        let txt = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!txt.to_ascii_lowercase().contains("libsqlite3"), "FORBIDDEN libsqlite3 in {}:\n{txt}", so.display());
    }
    so
}

pub(crate) async fn hrana_post(addr: &str, path: &str, token: &str, db_id: &str, body: Json) -> (u16, Json) {
    let bytes = serde_json::to_vec(&body).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nX-Rdb-Database: {db_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let mut sock = TcpStream::connect(addr).await.expect("connect hrana");
    sock.write_all(head.as_bytes()).await.expect("write head");
    sock.write_all(&bytes).await.expect("write body");
    let _ = sock.flush().await;
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), sock.read_to_end(&mut raw))
        .await.expect("hrana read timeout").expect("hrana read");
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("hrana head");
    let hstr = std::str::from_utf8(&raw[..head_end]).expect("utf8 head");
    let status: u16 = hstr.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let text = String::from_utf8_lossy(&raw[head_end + 4..]).into_owned();
    let val = serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad hrana json ({status}): {e}: {text}"));
    (status, val)
}

const PY_CABI_PRELUDE: &str = r#"
import ctypes, sys, time
lib = ctypes.CDLL(sys.argv[1])
vp, cp, ci, i64, cd, u32 = ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_int64, ctypes.c_double, ctypes.c_uint32
for fn, at, rt in [
    ("sqlite3_libversion", [], cp), ("sqlite3_open_v2", [cp, ctypes.POINTER(vp), ci, cp], ci),
    ("sqlite3_close_v2", [vp], ci), ("sqlite3_busy_timeout", [vp, ci], ci),
    ("sqlite3_changes", [vp], ci), ("sqlite3_last_insert_rowid", [vp], i64),
    ("sqlite3_errmsg", [vp], cp), ("sqlite3_free", [vp], None),
    ("sqlite3_prepare_v3", [vp, vp, ci, u32, ctypes.POINTER(vp), ctypes.POINTER(vp)], ci),
    ("sqlite3_bind_int64", [vp, ci, i64], ci), ("sqlite3_bind_double", [vp, ci, cd], ci),
    ("sqlite3_bind_null", [vp, ci], ci), ("sqlite3_bind_text", [vp, ci, cp, ci, vp], ci),
    ("sqlite3_bind_blob", [vp, ci, vp, ci, vp], ci), ("sqlite3_step", [vp], ci),
    ("sqlite3_finalize", [vp], ci), ("sqlite3_column_count", [vp], ci),
    ("sqlite3_column_type", [vp, ci], ci), ("sqlite3_column_int64", [vp, ci], i64),
    ("sqlite3_column_double", [vp, ci], cd), ("sqlite3_column_text", [vp, ci], cp),
    ("sqlite3_column_blob", [vp, ci], vp), ("sqlite3_column_bytes", [vp, ci], ci),
]:
    f = getattr(lib, fn); f.argtypes = at
    if rt is not None: f.restype = rt
CB = ctypes.CFUNCTYPE(ci, vp, ci, ctypes.POINTER(cp), ctypes.POINTER(cp))
lib.sqlite3_exec.argtypes, lib.sqlite3_exec.restype = [vp, cp, CB, vp, ctypes.POINTER(vp)], ci
assert b"rdb-orkv-proxy" in lib.sqlite3_libversion()
def open_db(p):
    h = vp()
    assert lib.sqlite3_open_v2(str(p).encode(), ctypes.byref(h), 6, None) == 0 and h.value
    assert lib.sqlite3_busy_timeout(h, 5000) == 0
    return h
def exec_rc(h, sql):
    err = vp()
    rc = lib.sqlite3_exec(h, sql.encode(), CB(0), None, ctypes.byref(err))
    if err.value: lib.sqlite3_free(err)
    return rc
def query_i64(h, sql):
    st, buf = vp(), ctypes.create_string_buffer(sql.encode())
    assert lib.sqlite3_prepare_v3(h, ctypes.addressof(buf), -1, 0, ctypes.byref(st), None) == 0
    assert lib.sqlite3_step(st) == 100
    v = lib.sqlite3_column_int64(st, 0)
    lib.sqlite3_finalize(st)
    return v
"#;

pub(crate) fn run_py_cabi(so: &Path, uds_url: &str, tok: &str, body: &str, extra_args: &[&str]) -> String {
    let script = format!("{PY_CABI_PRELUDE}\n{body}");
    let mut cmd = Command::new("python3");
    cmd.args(["-c", &script]).arg(so);
    for a in extra_args { cmd.arg(a); }
    let out = cmd.env("RDB_SQLITE_SERVER", uds_url).env("RDB_AUTH_TOKEN", tok)
        .output().expect("run python3 ctypes");
    assert!(
        out.status.success(),
        "python3 C-ABI failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(crate) fn setup_dirs(tag: &str, port: u16) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("rdb-31-1-{tag}-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (data_dir, uds_dir, work_dir) = (root.join("data"), root.join("uds"), root.join("work"));
    std::fs::create_dir_all(&work_dir).unwrap();
    (root, data_dir, uds_dir, work_dir)
}

#[tokio::test]
async fn cabi_multiprocess_contention_busy_timeout_and_immediate_txn() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data_dir, uds_dir, work_dir) = setup_dirs("mp", port);
    let mut srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok = wait_uds_ready(&mut srv).await;
    let uds_url = format!("unix://{}", uds_dir.join("rdb.sock").display());
    let db_path = work_dir.join("bank.db");

    run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
assert exec_rc(h, "CREATE TABLE acct (id INT PRIMARY KEY, bal INT NOT NULL)") == 0
assert exec_rc(h, "CREATE TABLE ledger (id INTEGER PRIMARY KEY AUTOINCREMENT, worker INT, amt INT)") == 0
assert exec_rc(h, "INSERT INTO acct VALUES (1, 1000), (2, 1000)") == 0
lib.sqlite3_close_v2(h)
"#, &[db_path.to_str().unwrap()]);

    let worker_script = format!("{PY_CABI_PRELUDE}\n{}", r#"
h, wid = open_db(sys.argv[2]), int(sys.argv[3])
assert exec_rc(h, "BEGIN IMMEDIATE") == 0
assert exec_rc(h, "UPDATE acct SET bal = bal - 999 WHERE id = 1") == 0
assert exec_rc(h, "ROLLBACK") == 0
done = 0
for step in range(10):
    src, dst = (1, 2) if (wid + step) % 2 == 0 else (2, 1)
    amt = 5 + (wid % 3)
    for _ in range(60):
        if exec_rc(h, "BEGIN IMMEDIATE") != 0:
            time.sleep(0.01); continue
        if (exec_rc(h, f"UPDATE acct SET bal = bal - {amt} WHERE id = {src}") == 0
            and exec_rc(h, f"UPDATE acct SET bal = bal + {amt} WHERE id = {dst}") == 0
            and exec_rc(h, f"INSERT INTO ledger (worker, amt) VALUES ({wid}, {amt})") == 0
            and exec_rc(h, "COMMIT") == 0):
            done += 1; break
        exec_rc(h, "ROLLBACK"); time.sleep(0.01)
assert done == 10, f"worker {wid} only completed {done}/10"
lib.sqlite3_close_v2(h); print(f"W{wid}_OK")
"#);

    let kids: Vec<ChildGuard> = (1..=4usize).map(|wid| ChildGuard(
        Command::new("python3").args(["-c", &worker_script]).arg(&so).arg(&db_path).arg(wid.to_string())
            .env("RDB_SQLITE_SERVER", &uds_url).env("RDB_AUTH_TOKEN", &tok)
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("spawn worker"),
    )).collect();
    for mut k in kids {
        let st = k.0.wait().expect("wait worker");
        let (mut so_s, mut se_s) = (String::new(), String::new());
        if let Some(mut s) = k.0.stdout.take() { let _ = s.read_to_string(&mut so_s); }
        if let Some(mut s) = k.0.stderr.take() { let _ = s.read_to_string(&mut se_s); }
        assert!(st.success() && so_s.contains("_OK"), "worker failed ({st}): {so_s}\n{se_s}");
    }

    let chk = run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
total, cnt = query_i64(h, "SELECT SUM(bal) FROM acct"), query_i64(h, "SELECT COUNT(*) FROM ledger")
assert total == 2000 and cnt == 40, f"total={total}, ledger={cnt}"
lib.sqlite3_close_v2(h); print(f"TOTAL={total},LEDGER={cnt}")
"#, &[db_path.to_str().unwrap()]);
    assert!(chk.contains("TOTAL=2000,LEDGER=40"), "{chk}");
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cabi_prepare_v3_multistmt_tail_and_all_column_types() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data_dir, uds_dir, work_dir) = setup_dirs("v3", port);
    let mut srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok = wait_uds_ready(&mut srv).await;
    let uds_url = format!("unix://{}", uds_dir.join("rdb.sock").display());
    let db_path = work_dir.join("types.db");

    let out = run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
script = (
    "CREATE TABLE typed (id INTEGER PRIMARY KEY AUTOINCREMENT, i64 BIGINT, dbl DOUBLE, txt TEXT, raw BLOB, opt TEXT);"
    "INSERT INTO typed (i64, dbl, txt, raw, opt) VALUES (?, ?, ?, ?, ?);"
    "INSERT INTO typed (i64, dbl, txt, raw, opt) VALUES (?, ?, ?, ?, ?);"
    "UPDATE typed SET txt = ? WHERE i64 = ?;"
    "DELETE FROM typed WHERE i64 = ?;"
    "SELECT id, i64, dbl, txt, raw, opt FROM typed ORDER BY id;"
).encode("utf-8")
buf = ctypes.create_string_buffer(script)
cur, end = ctypes.addressof(buf), ctypes.addressof(buf) + len(script)
idx, rows, raw_blob = 0, [], b"\x00\x01\xfe\xffrdb-blob"
while cur < end:
    st, tail = vp(), vp()
    rc = lib.sqlite3_prepare_v3(h, cur, -1, 0, ctypes.byref(st), ctypes.byref(tail))
    assert rc == 0, f"prepare_v3[{idx}] rc={rc}: {lib.sqlite3_errmsg(h)}"
    assert tail.value and tail.value > cur, f"pzTail did not advance: {cur} -> {tail.value}"
    if st.value:
        if idx == 1:
            lib.sqlite3_bind_int64(st, 1, 9007199254740993)
            lib.sqlite3_bind_double(st, 2, 3.1415926)
            lib.sqlite3_bind_text(st, 3, b"alpha", 5, None)
            lib.sqlite3_bind_blob(st, 4, raw_blob, len(raw_blob), None)
            lib.sqlite3_bind_null(st, 5)
            assert lib.sqlite3_step(st) == 101 and lib.sqlite3_changes(h) == 1 and lib.sqlite3_last_insert_rowid(h) >= 1
        elif idx == 2:
            lib.sqlite3_bind_int64(st, 1, -42); lib.sqlite3_bind_double(st, 2, -0.5)
            lib.sqlite3_bind_text(st, 3, b"to-del", 6, None); lib.sqlite3_bind_blob(st, 4, b"zz", 2, None)
            lib.sqlite3_bind_text(st, 5, b"nonnull", 7, None); assert lib.sqlite3_step(st) == 101
        elif idx == 3:
            lib.sqlite3_bind_text(st, 1, b"alpha-upd", 9, None); lib.sqlite3_bind_int64(st, 2, 9007199254740993)
            assert lib.sqlite3_step(st) == 101 and lib.sqlite3_changes(h) == 1
        elif idx == 4:
            lib.sqlite3_bind_int64(st, 1, -42); assert lib.sqlite3_step(st) == 101 and lib.sqlite3_changes(h) == 1
        elif idx == 5:
            while lib.sqlite3_step(st) == 100:
                assert lib.sqlite3_column_count(st) == 6
                assert [lib.sqlite3_column_type(st, c) for c in range(1, 6)] == [1, 2, 3, 4, 5]
                got_blob = ctypes.string_at(lib.sqlite3_column_blob(st, 4), lib.sqlite3_column_bytes(st, 4))
                rows.append((lib.sqlite3_column_int64(st, 1), round(lib.sqlite3_column_double(st, 2), 6), lib.sqlite3_column_text(st, 3), got_blob))
        else:
            assert lib.sqlite3_step(st) == 101
        lib.sqlite3_finalize(st); idx += 1
    cur = tail.value
assert idx == 6 and rows == [(9007199254740993, 3.141593, b"alpha-upd", raw_blob)], f"idx={idx}, rows={rows}"
lib.sqlite3_close_v2(h); print("PREPARE_V3_TAIL_OK")
"#, &[db_path.to_str().unwrap()]);
    assert!(out.contains("PREPARE_V3_TAIL_OK"), "{out}");
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cabi_active_txn_sigkill_rollback_and_idle_reconnect_recovery() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data_dir, uds_dir, work_dir) = setup_dirs("kill", port);
    let mut srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok = wait_uds_ready(&mut srv).await;
    let uds_url = format!("unix://{}", uds_dir.join("rdb.sock").display());
    let db_path = work_dir.join("kill.db");

    let script = format!("{PY_CABI_PRELUDE}\n{}", r#"
h_act, h_idle = open_db(sys.argv[2]), open_db(sys.argv[2])
assert exec_rc(h_act, "CREATE TABLE t_kill (id INT PRIMARY KEY, tag TEXT)") == 0
for i in range(1, 6):
    assert exec_rc(h_act, f"INSERT INTO t_kill VALUES ({i}, 'committed-{i}')") == 0
assert query_i64(h_idle, "SELECT COUNT(*) FROM t_kill") == 5
assert exec_rc(h_act, "BEGIN IMMEDIATE") == 0
for i in range(100, 150):
    assert exec_rc(h_act, f"INSERT INTO t_kill VALUES ({i}, 'dirty-{i}')") == 0
print("READY_FOR_SIGKILL", flush=True)
assert sys.stdin.readline().strip() == "RESTARTED"
assert exec_rc(h_act, "COMMIT") != 0
assert query_i64(h_idle, "SELECT COUNT(*) FROM t_kill") == 5
assert exec_rc(h_idle, "BEGIN") == 0
for i in range(6, 9):
    assert exec_rc(h_idle, f"INSERT INTO t_kill VALUES ({i}, 'post-kill-{i}')") == 0
assert exec_rc(h_idle, "COMMIT") == 0
assert query_i64(h_idle, "SELECT COUNT(*) FROM t_kill") == 8
lib.sqlite3_close_v2(h_act); lib.sqlite3_close_v2(h_idle); print("SIGKILL_RECOVERY_OK", flush=True)
"#);

    let mut py = ChildGuard(
        Command::new("python3").args(["-c", &script]).arg(&so).arg(&db_path)
            .env("RDB_SQLITE_SERVER", &uds_url).env("RDB_AUTH_TOKEN", &tok)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().expect("spawn python"),
    );
    let mut py_in = py.0.stdin.take().unwrap();
    let mut py_out = BufReader::new(py.0.stdout.take().unwrap());
    let mut line = String::new();
    let _ = py_out.read_line(&mut line);
    assert_eq!(line.trim(), "READY_FOR_SIGKILL", "pre-kill={line:?}");

    let _ = srv.child.kill();
    let _ = srv.child.wait();
    srv = spawn_standalone(&data_dir, &uds_dir, port);
    assert_eq!(wait_uds_ready(&mut srv).await, tok);

    writeln!(py_in, "RESTARTED").unwrap();
    py_in.flush().unwrap();
    line.clear();
    let _ = py_out.read_line(&mut line);
    let st = py.0.wait().unwrap();
    let mut se = String::new();
    if let Some(mut s) = py.0.stderr.take() { let _ = s.read_to_string(&mut se); }
    assert!(st.success() && line.trim() == "SIGKILL_RECOVERY_OK", "sigkill ({st}, {line:?}):\n{se}\n{}", stderr_tail(&srv));
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cabi_hrana_v2_v3_batch_error_isolation_and_sql_in_fast_interop() {
    let so = locate_proxy_assert_zero_sqlite3();
    let port = common::reserve_port_block(14);
    let (root, data_dir, uds_dir, work_dir) = setup_dirs("hrana", port);
    let mut srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok = wait_uds_ready(&mut srv).await;
    let uds_url = format!("unix://{}", uds_dir.join("rdb.sock").display());
    let hrana_addr = format!("127.0.0.1:{}", port + 11);
    let db_path = work_dir.join("interop.db");

    run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
assert exec_rc(h, "CREATE TABLE h_items (id INT PRIMARY KEY, cat INT NOT NULL, val INT NOT NULL)") == 0
assert exec_rc(h, "CREATE INDEX idx_h_cat ON h_items (cat)") == 0
lib.sqlite3_close_v2(h)
"#, &[db_path.to_str().unwrap()]);
    let raw_desc = std::fs::read_to_string(&db_path).expect("read proxy descriptor");
    assert!(!raw_desc.contains(&tok), "proxy descriptor must never leak auth token");
    let desc_json: Json = serde_json::from_str(raw_desc.split_once('\n').unwrap().1).expect("parse desc");
    let db_id = desc_json["database_id"].as_str().expect("database_id").to_string();

    let vals: Vec<String> = (1..=600).map(|i| format!("({i}, {}, {i})", i % 10)).collect();
    let (s_seed, r_seed) = hrana_post(&hrana_addr, "/v2/pipeline", &tok, &db_id, json!({
        "requests": [
            { "type": "execute", "stmt": { "sql": format!("INSERT INTO h_items VALUES {}", vals.join(",")) } },
            { "type": "close" }
        ]
    })).await;
    assert_eq!(s_seed, 200);
    assert_eq!(r_seed["results"][0]["type"], "ok", "{r_seed}");

    let in500 = (1..=500).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let in100 = (501..=600).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let f_v2 = hrana_post(&hrana_addr, "/v2/pipeline", &tok, &db_id, json!({
        "requests": [
            { "type": "batch", "batch": { "steps": [
                { "stmt": { "sql": "BEGIN" } },
                { "condition": { "type": "ok", "step": 0 }, "stmt": { "sql": "INSERT INTO h_items VALUES (9001, 1, 1)" } },
                { "condition": { "type": "ok", "step": 1 }, "stmt": { "sql": "INSERT INTO h_items VALUES (9002, NULL, 1)" } },
                { "condition": { "type": "ok", "step": 2 }, "stmt": { "sql": "COMMIT" } },
                { "condition": { "type": "not", "cond": { "type": "is_autocommit" } }, "stmt": { "sql": "ROLLBACK" } }
            ] } },
            { "type": "get_autocommit" },
            { "type": "close" }
        ]
    }));
    let f_v3 = hrana_post(&hrana_addr, "/v3/pipeline", &tok, &db_id, json!({
        "requests": [
            { "type": "execute", "stmt": { "sql": format!("UPDATE h_items SET cat = 88, val = val + 100 WHERE id IN ({in500})") } },
            { "type": "execute", "stmt": { "sql": format!("DELETE FROM h_items WHERE id IN ({in100})") } },
            { "type": "close" }
        ]
    }));
    let ((s2, r2), (s3, r3)) = tokio::join!(f_v2, f_v3);
    assert_eq!((s2, s3), (200, 200));
    assert_eq!(r2["results"][0]["response"]["result"]["step_errors"][2]["code"], "SQLITE_CONSTRAINT_NOTNULL");
    assert_eq!(r2["results"][1]["response"]["is_autocommit"], true);
    assert_eq!(r3["results"][0]["response"]["result"]["affected_row_count"], 500, "{r3}");
    assert_eq!(r3["results"][1]["response"]["result"]["affected_row_count"], 100, "{r3}");

    let verify = run_py_cabi(&so, &uds_url, &tok, r#"
h = open_db(sys.argv[2])
assert query_i64(h, "SELECT COUNT(*) FROM h_items") == 500
assert query_i64(h, "SELECT COUNT(*) FROM h_items WHERE cat = 88") == 500
assert query_i64(h, "SELECT COUNT(*) FROM h_items WHERE id = 9001") == 0
assert query_i64(h, "SELECT val FROM h_items WHERE id = 250") == 350
lib.sqlite3_close_v2(h); print("HRANA_CABI_INTEROP_OK")
"#, &[db_path.to_str().unwrap()]);
    assert!(verify.contains("HRANA_CABI_INTEROP_OK"), "{verify}");
    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}
