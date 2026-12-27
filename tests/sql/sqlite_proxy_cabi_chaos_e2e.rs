//! Real compiled `librdb_sqlite_proxy.so` (`cdylib`) C-ABI chaos E2E (`28-1`):
//! Loads the freshly built `librdb_sqlite_proxy.so` via Python3 `ctypes` against a
//! real `rdb standalone --unix-socket-dir` OS process (RAII Drop guard, zero zombies),
//! exercising `sqlite3_open_v2`, `prepare_v2`, `bind_*`, `step`, `column_*`, `reset`,
//! `clear_bindings`, `exec` + `SQLITE_ABORT`, `changes`, `last_insert_rowid`,
//! `SQLITE_OPEN_READONLY`, `VACUUM INTO`, multi-`.db` isolation, zero-token proxy files,
//! and live-handle `SIGKILL` restart auto-recovery (`RPO=0`).

use std::io::{BufRead, BufReader, Read as StdRead, Seek, SeekFrom, Write};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{self, cmd_one_shot, contains_bytes};

pub(crate) struct StandaloneGuard {
    pub(crate) child: Child,
    pub(crate) dir: PathBuf,
    pub(crate) uds_dir: PathBuf,
    stderr_path: PathBuf,
    pub(crate) port: u16,
}

impl Drop for StandaloneGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) struct ChildGuard(pub(crate) Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reserve_port_block() -> u16 {
    for _ in 0..64 {
        let l = StdTcpListener::bind("127.0.0.1:0").expect("probe");
        let base = l.local_addr().expect("addr").port();
        drop(l);
        let blk: Vec<u16> = (0u16..=13).filter_map(|o| base.checked_add(o)).collect();
        if blk.len() != 14 { continue; }
        let held: Vec<_> = blk.iter().filter_map(|p| StdTcpListener::bind(("127.0.0.1", *p)).ok()).collect();
        if held.len() != 14 { continue; }
        drop(held);
        if blk.iter().all(|p| common::reserve_port(*p)) { return base; }
    }
    panic!("no free 14-port block");
}

pub(crate) fn spawn_standalone(dir: &Path, uds_dir: &Path, port: u16) -> StandaloneGuard {
    std::fs::create_dir_all(dir).expect("mkdir dir");
    std::fs::create_dir_all(uds_dir).expect("mkdir uds");
    let stderr_path = dir.join("stderr.log");
    let stderr = std::fs::OpenOptions::new().create(true).append(true).open(&stderr_path).expect("log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rdb"));
    cmd.args(["standalone", "--host", "127.0.0.1", "--port", &port.to_string(), "--disable-legacy-raft"])
        .arg("--dir").arg(dir).arg("--unix-socket-dir").arg(uds_dir);
    for k in ["RAFT_BOOTSTRAP", "RAFT_JOIN_ADDR", "RDB_BEACON", "RDB_DEBUG_REPL", "RUST_LOG"] {
        cmd.env_remove(k);
    }
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(stderr)).spawn().expect("spawn rdb");
    StandaloneGuard { child, dir: dir.to_path_buf(), uds_dir: uds_dir.to_path_buf(), stderr_path, port }
}

pub(crate) fn stderr_tail(p: &StandaloneGuard) -> String {
    let Ok(mut f) = std::fs::File::open(&p.stderr_path) else { return "<no stderr>".into(); };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s
}

pub(crate) async fn wait_uds_ready(p: &mut StandaloneGuard) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    let sock = p.uds_dir.join("rdb.sock");
    let resp_addr = format!("127.0.0.1:{}", p.port);
    loop {
        if let Ok(Some(ex)) = p.child.try_wait() {
            panic!("rdb standalone exited early ({ex})\n{}", stderr_tail(p));
        }
        let tok = std::fs::read_to_string(p.dir.join("standalone_token")).unwrap_or_default().trim().to_string();
        if !tok.is_empty() && sock.exists() {
            let pong = cmd_one_shot(&resp_addr, &tok, &[b"PING"]).await;
            if contains_bytes(&pong, b"PONG") {
                return tok;
            }
        }
        assert!(Instant::now() < deadline, "rdb standalone UDS not ready\n{}", stderr_tail(p));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(crate) fn locate_proxy_cdylib() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("target"));
    let lib_name = if cfg!(target_os = "macos") { "librdb_sqlite_proxy.dylib" } else { "librdb_sqlite_proxy.so" };
    let primary = if cfg!(debug_assertions) { "debug" } else { "release" };
    let secondary = if cfg!(debug_assertions) { "release" } else { "debug" };
    for profile in [primary, secondary] {
        let cand = target_root.join(profile).join(lib_name);
        if cand.is_file() { return cand; }
    }
    panic!("missing {lib_name}; run `cargo build -p rdb-sqlite-proxy` before this E2E test");
}

const PY_CABI_DRIVER: &str = r#"
import ctypes, os, sys
from pathlib import Path

lib = ctypes.CDLL(sys.argv[1])
work = Path(sys.argv[2])
tok = os.environ["RDB_AUTH_TOKEN"]

c_vp, c_cp, c_i, c_i64, c_d = ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_int64, ctypes.c_double
lib.sqlite3_libversion.restype = c_cp
lib.sqlite3_open_v2.argtypes = [c_cp, ctypes.POINTER(c_vp), c_i, c_cp]
lib.sqlite3_open_v2.restype = c_i
lib.sqlite3_close_v2.argtypes = [c_vp]
lib.sqlite3_close_v2.restype = c_i
lib.sqlite3_busy_timeout.argtypes = [c_vp, c_i]
lib.sqlite3_busy_timeout.restype = c_i
lib.sqlite3_changes.argtypes = [c_vp]
lib.sqlite3_changes.restype = c_i
lib.sqlite3_last_insert_rowid.argtypes = [c_vp]
lib.sqlite3_last_insert_rowid.restype = c_i64
lib.sqlite3_errmsg.argtypes = [c_vp]
lib.sqlite3_errmsg.restype = c_cp
lib.sqlite3_free.argtypes = [c_vp]
CB = ctypes.CFUNCTYPE(c_i, c_vp, c_i, ctypes.POINTER(c_cp), ctypes.POINTER(c_cp))
lib.sqlite3_exec.argtypes = [c_vp, c_cp, CB, c_vp, ctypes.POINTER(c_vp)]
lib.sqlite3_exec.restype = c_i
lib.sqlite3_prepare_v2.argtypes = [c_vp, c_cp, c_i, ctypes.POINTER(c_vp), ctypes.POINTER(c_cp)]
lib.sqlite3_prepare_v2.restype = c_i
lib.sqlite3_bind_int.argtypes = [c_vp, c_i, c_i]
lib.sqlite3_bind_int64.argtypes = [c_vp, c_i, c_i64]
lib.sqlite3_bind_double.argtypes = [c_vp, c_i, c_d]
lib.sqlite3_bind_null.argtypes = [c_vp, c_i]
lib.sqlite3_bind_text.argtypes = [c_vp, c_i, c_cp, c_i, c_vp]
lib.sqlite3_bind_blob.argtypes = [c_vp, c_i, c_vp, c_i, c_vp]
lib.sqlite3_step.argtypes = [c_vp]
lib.sqlite3_step.restype = c_i
lib.sqlite3_reset.argtypes = [c_vp]
lib.sqlite3_clear_bindings.argtypes = [c_vp]
lib.sqlite3_finalize.argtypes = [c_vp]
lib.sqlite3_column_count.argtypes = [c_vp]
lib.sqlite3_column_name.argtypes = [c_vp, c_i]
lib.sqlite3_column_name.restype = c_cp
lib.sqlite3_column_type.argtypes = [c_vp, c_i]
lib.sqlite3_column_int64.argtypes = [c_vp, c_i]
lib.sqlite3_column_int64.restype = c_i64
lib.sqlite3_column_double.argtypes = [c_vp, c_i]
lib.sqlite3_column_double.restype = c_d
lib.sqlite3_column_text.argtypes = [c_vp, c_i]
lib.sqlite3_column_text.restype = c_cp
lib.sqlite3_column_blob.argtypes = [c_vp, c_i]
lib.sqlite3_column_blob.restype = c_vp
lib.sqlite3_column_bytes.argtypes = [c_vp, c_i]

assert b"rdb-orkv-proxy" in lib.sqlite3_libversion()

def open_db(path: Path, flags: int = 6):
    h = c_vp()
    rc = lib.sqlite3_open_v2(str(path).encode(), ctypes.byref(h), flags, None)
    assert rc == 0 and h.value, f"open failed rc={rc}"
    assert lib.sqlite3_busy_timeout(h, 5000) == 0
    return h

def exec_sql(h, sql: str, cb=None, expect_rc: int = 0):
    err = c_vp()
    rc = lib.sqlite3_exec(h, sql.encode(), cb if cb is not None else CB(0), None, ctypes.byref(err))
    if err.value:
        lib.sqlite3_free(err)
    assert rc == expect_rc, f"exec({sql}) rc={rc} != {expect_rc}: {lib.sqlite3_errmsg(h)}"

# 1. Multi-file isolation & zero-token proxy descriptor hygiene
pa, pb = work / "app_a.db", work / "app_b.db"
da, db = open_db(pa), open_db(pb)
for pf in (pa, pb):
    raw = pf.read_text(encoding="utf-8")
    assert raw.startswith("RDBSQLITEPROXY01\n") and tok not in raw

exec_sql(da, "CREATE TABLE kv (id INTEGER PRIMARY KEY AUTOINCREMENT, i64 BIGINT, r DOUBLE, t TEXT, b BLOB, n TEXT)")
exec_sql(db, "CREATE TABLE kv (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)")
exec_sql(db, "INSERT INTO kv (v) VALUES ('only-in-b')")

# 2. Prepared bind_* / step / column_* roundtrip (INT64/REAL/TEXT/BLOB w/ NUL + empty BLOB + NULL) + reset/clear_bindings
st = c_vp()
sql_ins = b"INSERT INTO kv (i64, r, t, b, n) VALUES (?, ?, ?, ?, ?)"
assert lib.sqlite3_prepare_v2(da, sql_ins, -1, ctypes.byref(st), None) == 0
blob_raw = b"\x00\x01\xff\x00\xab\xcd\xef"
txt_raw = "你好-rdb-cabi".encode("utf-8")
assert lib.sqlite3_bind_int64(st, 1, -9000000000000000000) == 0
assert lib.sqlite3_bind_double(st, 2, -123.456789) == 0
assert lib.sqlite3_bind_text(st, 3, txt_raw, len(txt_raw), None) == 0
assert lib.sqlite3_bind_blob(st, 4, blob_raw, len(blob_raw), None) == 0
assert lib.sqlite3_bind_null(st, 5) == 0
assert lib.sqlite3_step(st) == 101
assert lib.sqlite3_changes(da) == 1 and lib.sqlite3_last_insert_rowid(da) == 1

assert lib.sqlite3_reset(st) == 0
assert lib.sqlite3_step(st) == 101
assert lib.sqlite3_last_insert_rowid(da) == 2

assert lib.sqlite3_reset(st) == 0 and lib.sqlite3_clear_bindings(st) == 0
assert lib.sqlite3_bind_int(st, 1, 77) == 0
assert lib.sqlite3_bind_double(st, 2, 0.5) == 0
assert lib.sqlite3_bind_text(st, 3, b"empty-blob", -1, None) == 0
assert lib.sqlite3_bind_blob(st, 4, b"", 0, None) == 0
assert lib.sqlite3_bind_null(st, 5) == 0
assert lib.sqlite3_step(st) == 101
assert lib.sqlite3_finalize(st) == 0

q = c_vp()
assert lib.sqlite3_prepare_v2(da, b"SELECT id, i64, r, t, b, n FROM kv ORDER BY id", -1, ctypes.byref(q), None) == 0
assert lib.sqlite3_step(q) == 100
assert lib.sqlite3_column_count(q) == 6 and lib.sqlite3_column_name(q, 1) == b"i64"
assert lib.sqlite3_column_int64(q, 1) == -9000000000000000000
assert abs(lib.sqlite3_column_double(q, 2) - (-123.456789)) < 1e-9
assert lib.sqlite3_column_text(q, 3).decode("utf-8") == "你好-rdb-cabi"
assert lib.sqlite3_column_type(q, 4) == 4 and lib.sqlite3_column_bytes(q, 4) == len(blob_raw)
assert ctypes.string_at(lib.sqlite3_column_blob(q, 4), len(blob_raw)) == blob_raw
assert lib.sqlite3_column_type(q, 5) == 5
assert lib.sqlite3_step(q) == 100
assert lib.sqlite3_step(q) == 100
assert lib.sqlite3_column_int64(q, 1) == 77 and lib.sqlite3_column_bytes(q, 4) == 0 and lib.sqlite3_column_blob(q, 4)
assert lib.sqlite3_step(q) == 101
assert lib.sqlite3_finalize(q) == 0

# 3. sqlite3_exec callback SQLITE_ABORT (4) stops before later statement
seen = []
def abort_cb(_arg, ncols, vals, _cols):
    seen.append(vals[0].decode() if vals[0] else None)
    return 1
exec_sql(da, "SELECT id FROM kv ORDER BY id; INSERT INTO kv (i64, t) VALUES (999, 'must-not-run')", CB(abort_cb), expect_rc=4)
assert seen == ["1"], f"expected single callback row before abort, got {seen}"
q2 = c_vp()
assert lib.sqlite3_prepare_v2(da, b"SELECT count(*) FROM kv WHERE t = 'must-not-run'", -1, ctypes.byref(q2), None) == 0
assert lib.sqlite3_step(q2) == 100 and lib.sqlite3_column_int64(q2, 0) == 0
assert lib.sqlite3_finalize(q2) == 0

# 4. Readonly open (SQLITE_OPEN_READONLY=1) rejects writes (SQLITE_READONLY=8) & permits SELECT
dro = open_db(pa, flags=1)
exec_sql(dro, "INSERT INTO kv (i64, t) VALUES (1, 'ro')", expect_rc=8)
exec_sql(dro, "SELECT count(*) FROM kv", expect_rc=0)
assert lib.sqlite3_close_v2(dro) == 0

# 5. VACUUM INTO server checkpoint snapshot & traversal rejection
vac_dir = work / "vacuum_ckpt"
exec_sql(da, f"VACUUM INTO '{vac_dir}'", expect_rc=0)
assert vac_dir.is_dir() and any(vac_dir.rglob("*")), "VACUUM INTO must produce non-empty checkpoint"
exec_sql(da, "VACUUM INTO '../illegal_escape'", expect_rc=1)

# 6. Uncommitted tx on db (app_b.db), idle live handle da (app_a.db) -> SIGKILL + restart!
exec_sql(db, "BEGIN")
exec_sql(db, "INSERT INTO kv (v) VALUES ('uncommitted-ghost')")
print("READY_FOR_SIGKILL", flush=True)
ack = sys.stdin.readline().strip()
assert ack == "RESTARTED", f"bad harness ack: {ack}"

qa = c_vp()
assert lib.sqlite3_prepare_v2(da, b"SELECT count(*), min(i64) FROM kv", -1, ctypes.byref(qa), None) == 0
assert lib.sqlite3_step(qa) == 100
assert lib.sqlite3_column_int64(qa, 0) == 3 and lib.sqlite3_column_int64(qa, 1) == -9000000000000000000
assert lib.sqlite3_finalize(qa) == 0
exec_sql(da, "INSERT INTO kv (i64, t) VALUES (404, 'post-sigkill')")
assert lib.sqlite3_changes(da) == 1 and lib.sqlite3_last_insert_rowid(da) == 4

exec_sql(db, "COMMIT", expect_rc=1)
qb = c_vp()
assert lib.sqlite3_prepare_v2(db, b"SELECT count(*) FROM kv", -1, ctypes.byref(qb), None) == 0
assert lib.sqlite3_step(qb) == 100 and lib.sqlite3_column_int64(qb, 0) == 1
assert lib.sqlite3_finalize(qb) == 0

da2 = open_db(pa)
q3 = c_vp()
assert lib.sqlite3_prepare_v2(da2, b"SELECT count(*) FROM kv", -1, ctypes.byref(q3), None) == 0
assert lib.sqlite3_step(q3) == 100 and lib.sqlite3_column_int64(q3, 0) == 4
assert lib.sqlite3_finalize(q3) == 0

assert lib.sqlite3_close_v2(da2) == 0
assert lib.sqlite3_close_v2(da) == 0
assert lib.sqlite3_close_v2(db) == 0
print("CABI_CHAOS_OK", flush=True)
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_proxy_cabi_cdylib_uds_sigkill_chaos_e2e() {
    let so_path = locate_proxy_cdylib();
    if let Ok(ldd) = Command::new("ldd").arg(&so_path).output() {
        let out = String::from_utf8_lossy(&ldd.stdout);
        assert!(!out.contains("libsqlite3"), "cdylib must NOT link libsqlite3: {out}");
    }

    let port = reserve_port_block();
    let root = std::env::temp_dir().join(format!("rdb-cabi-chaos-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (data_dir, uds_dir, work_dir) = (root.join("data"), root.join("uds"), root.join("work"));
    std::fs::create_dir_all(&work_dir).expect("mkdir work");

    let mut srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok = wait_uds_ready(&mut srv).await;
    let uds_url = format!("unix://{}", uds_dir.join("rdb.sock").display());

    let mut py = ChildGuard(
        Command::new("python3")
            .args(["-c", PY_CABI_DRIVER])
            .arg(&so_path)
            .arg(&work_dir)
            .env("RDB_SQLITE_SERVER", &uds_url)
            .env("RDB_AUTH_TOKEN", &tok)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3 ctypes driver"),
    );

    let mut py_in = py.0.stdin.take().expect("py stdin");
    let mut py_out = BufReader::new(py.0.stdout.take().expect("py stdout"));
    let mut line = String::new();
    let n = py_out.read_line(&mut line).expect("read READY_FOR_SIGKILL");
    if n == 0 || line.trim() != "READY_FOR_SIGKILL" {
        let mut err_s = String::new();
        if let Some(mut se) = py.0.stderr.take() { let _ = se.read_to_string(&mut err_s); }
        panic!("python driver failed before SIGKILL (got={line:?}):\n{err_s}\nrdb stderr:\n{}", stderr_tail(&srv));
    }

    let _ = srv.child.kill();
    let _ = srv.child.wait();
    srv = spawn_standalone(&data_dir, &uds_dir, port);
    let tok2 = wait_uds_ready(&mut srv).await;
    assert_eq!(tok2, tok, "standalone token must persist across SIGKILL restart");

    writeln!(py_in, "RESTARTED").expect("notify python");
    py_in.flush().expect("flush");
    line.clear();
    let _ = py_out.read_line(&mut line);
    let status = py.0.wait().expect("wait python");
    let mut err_s = String::new();
    if let Some(mut se) = py.0.stderr.take() { let _ = se.read_to_string(&mut err_s); }
    assert!(
        status.success() && line.trim() == "CABI_CHAOS_OK",
        "python C-ABI driver failed ({status}, line={line:?}):\n{err_s}\nrdb stderr:\n{}",
        stderr_tail(&srv)
    );

    drop(srv);
    let _ = std::fs::remove_dir_all(&root);
}
