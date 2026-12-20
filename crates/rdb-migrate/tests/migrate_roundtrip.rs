//! End-to-end streaming SQLite -> `rdb` migration tests:
//! - Offline-snapshot guard (refuses live prod paths & active WAL+SHM pairs).
//! - 100,000-row database with self-referencing FK, cross-table FKs, diverse
//!   BLOBs (empty, NUL/0xFF binary, zeroblob), secondary indexes, triggers,
//!   and deleted-tail `sqlite_sequence` (`AUTOINCREMENT`) floor restoration.
//! - Streaming per-table SHA-256 reconciliation (0 diff) via both library API
//!   and `rdb-migrate-sqlite` CLI `--verify-only` mode.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use rdb_migrate::{
    check_offline_snapshot, render_markdown, run_migration, MigrateOpts, DEFAULT_BATCH_SIZE,
};
use rdb_sql_client::{RdbDatabase, RdbValue};

fn run_sqlite_script(db_path: &Path, sql: &str) {
    let mut child = Command::new("sqlite3")
        .arg(db_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sqlite3 CLI");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("sqlite3 stdin");
        stdin.write_all(sql.as_bytes()).expect("write sqlite sql");
    }
    let out = child.wait_with_output().expect("wait sqlite3");
    assert!(
        out.status.success(),
        "sqlite3 failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn build_100k_sqlite_fixture(db_path: &Path) {
    let sql = r#"
PRAGMA journal_mode = DELETE;
PRAGMA synchronous = OFF;
PRAGMA foreign_keys = ON;

BEGIN;

CREATE TABLE nodes (
    id INTEGER PRIMARY KEY,
    parent_id INTEGER REFERENCES nodes(id),
    name TEXT NOT NULL,
    score REAL NOT NULL,
    payload BLOB NOT NULL
);

CREATE TABLE edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    src_id INTEGER NOT NULL REFERENCES nodes(id),
    dst_id INTEGER NOT NULL REFERENCES nodes(id),
    kind TEXT NOT NULL,
    weight REAL NOT NULL
);

CREATE TABLE audit_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    edge_id INTEGER NOT NULL,
    note TEXT NOT NULL
);

WITH RECURSIVE cnt(x) AS (
    VALUES(1)
    UNION ALL
    SELECT x + 1 FROM cnt WHERE x < 50000
)
INSERT INTO nodes (id, parent_id, name, score, payload)
SELECT
    x,
    CASE WHEN x = 1 THEN NULL ELSE x / 2 END,
    'node_' || x,
    (x * 1.25) / 10.0,
    CASE
        WHEN x % 7 = 0 THEN X''
        WHEN x % 5 = 0 THEN X'00FF01FE7F80'
        WHEN x % 3 = 0 THEN zeroblob(16)
        ELSE CAST('blob_' || x AS BLOB)
    END
FROM cnt;

WITH RECURSIVE cnt(x) AS (
    VALUES(1)
    UNION ALL
    SELECT x + 1 FROM cnt WHERE x < 50000
)
INSERT INTO edges (id, src_id, dst_id, kind, weight)
SELECT
    x,
    x,
    ((x * 7) % 50000) + 1,
    CASE WHEN x % 2 = 0 THEN 'calls' ELSE 'refs' END,
    (x % 100) * 0.5
FROM cnt;

-- Advance sqlite_sequence above max surviving row id (50000 -> 50042).
INSERT INTO edges (id, src_id, dst_id, kind, weight) VALUES (50042, 1, 2, 'deleted_tail', 1.0);
DELETE FROM edges WHERE id = 50042;

CREATE INDEX idx_nodes_parent ON nodes(parent_id);
CREATE INDEX idx_edges_src ON edges(src_id);

CREATE TRIGGER tr_edge_audit AFTER INSERT ON edges
BEGIN
    INSERT INTO audit_log (edge_id, note) VALUES (NEW.id, NEW.kind);
END;

COMMIT;
"#;
    run_sqlite_script(db_path, sql);
}

#[test]
fn offline_safety_guard_refuses_live_prod_paths_and_active_wal() {
    for prod in [
        "/data2/cg-data/code-grapher.db",
        "/root/opencoder/opencoder.db",
        "/root/xianmeng/data/xianmeng.db",
    ] {
        let err = check_offline_snapshot(Path::new(prod)).unwrap_err();
        assert!(
            err.contains("live production"),
            "expected live production refusal for {prod}, got: {err}"
        );
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let snap = dir.path().join("snapshot.db");
    run_sqlite_script(&snap, "CREATE TABLE t (id INTEGER PRIMARY KEY);");
    assert!(check_offline_snapshot(&snap).is_ok());

    let wal = dir.path().join("snapshot.db-wal");
    let shm = dir.path().join("snapshot.db-shm");
    std::fs::write(&wal, vec![1u8; 64]).expect("write wal");
    std::fs::write(&shm, vec![1u8; 32]).expect("write shm");
    let err = check_offline_snapshot(&snap).unwrap_err();
    assert!(
        err.contains("active WAL"),
        "expected active WAL refusal, got: {err}"
    );
}

#[tokio::test]
async fn migrate_100k_rows_streaming_zero_diff_preserves_fk_blob_trigger_and_sequence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src_db = dir.path().join("offline_100k.db");
    let target_dir = dir.path().join("rdb_target");
    let report_json = dir.path().join("report.json");
    let report_md = dir.path().join("report.md");

    let t0 = Instant::now();
    build_100k_sqlite_fixture(&src_db);
    let build_ms = t0.elapsed().as_millis();

    let t1 = Instant::now();
    {
        let target = RdbDatabase::open_local(&target_dir).expect("open_local target");
        let opts = MigrateOpts {
            source: src_db.clone(),
            target_label: format!("embedded://{}", target_dir.display()),
            batch_size: DEFAULT_BATCH_SIZE,
            verify_only: false,
        };
        let report = run_migration(&opts, &target)
            .await
            .expect("100k streaming migration must succeed");
        let mig_ms = t1.elapsed().as_millis();
        eprintln!(
            "[migrate_roundtrip] fixture={build_ms}ms migrate+verify={mig_ms}ms rows={} tables={}",
            report.total_target_rows,
            report.tables.len()
        );

        assert!(report.passed, "report must pass: {report:?}");
        assert_eq!(report.mismatched_tables, 0);
        assert_eq!(report.fk_violations, 0);
        assert_eq!(report.total_source_rows, 100_000);
        assert_eq!(report.total_target_rows, 100_000);
        assert_eq!(report.tables.len(), 3);

        let nodes = report.tables.iter().find(|t| t.table == "nodes").unwrap();
        assert!(nodes.matched);
        assert_eq!(nodes.source_rows, 50_000);
        assert_eq!(nodes.target_rows, 50_000);
        assert_eq!(nodes.pk_min.as_deref(), Some("1"));
        assert_eq!(nodes.pk_max.as_deref(), Some("50000"));
        assert_eq!(nodes.source_sha256, nodes.target_sha256);

        let edges = report.tables.iter().find(|t| t.table == "edges").unwrap();
        assert!(edges.matched);
        assert_eq!(edges.source_rows, 50_000);
        assert_eq!(edges.target_rows, 50_000);
        assert_eq!(edges.pk_min.as_deref(), Some("1"));
        assert_eq!(edges.pk_max.as_deref(), Some("50000"));
        assert_eq!(edges.source_sha256, edges.target_sha256);

        let audit = report
            .tables
            .iter()
            .find(|t| t.table == "audit_log")
            .unwrap();
        assert!(audit.matched);
        assert_eq!(audit.source_rows, 0);
        assert_eq!(audit.target_rows, 0);

        let md = render_markdown(&report);
        assert!(md.contains("PASS"), "{md}");
        assert!(md.contains("`nodes`") && md.contains("`edges`"), "{md}");
    }

    // Verify CLI binary `--verify-only` against persisted target dir returns exit 0.
    let cli_out = Command::new(env!("CARGO_BIN_EXE_rdb-migrate-sqlite"))
        .arg("--source")
        .arg(&src_db)
        .arg("--target")
        .arg(&target_dir)
        .arg("--verify-only")
        .arg("--report-json")
        .arg(&report_json)
        .arg("--report-md")
        .arg(&report_md)
        .output()
        .expect("run rdb-migrate-sqlite CLI");
    assert!(
        cli_out.status.success(),
        "CLI --verify-only failed ({}): stdout={} stderr={}",
        cli_out.status,
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let json_txt = std::fs::read_to_string(&report_json).expect("read report.json");
    let parsed: serde_json::Value = serde_json::from_str(&json_txt).expect("valid json");
    assert_eq!(parsed["passed"], serde_json::Value::Bool(true));
    assert_eq!(parsed["total_target_rows"], serde_json::json!(100_000));
    let md_txt = std::fs::read_to_string(&report_md).expect("read report.md");
    assert!(md_txt.contains("PASS"));

    // Post-migration verification: BLOB fidelity, sqlite_sequence floor, trigger, FK enforcement.
    let target = RdbDatabase::open_local(&target_dir).expect("reopen target");
    let conn = target.connect().expect("connect reopened");

    let blob_bin = conn
        .query_row("SELECT payload FROM nodes WHERE id = 5", ())
        .await
        .expect("query binary blob");
    assert_eq!(
        blob_bin.get_value(0).unwrap(),
        &RdbValue::Blob(vec![0x00, 0xFF, 0x01, 0xFE, 0x7F, 0x80])
    );
    let blob_empty = conn
        .query_row("SELECT payload FROM nodes WHERE id = 7", ())
        .await
        .expect("query empty blob");
    assert_eq!(
        blob_empty.get_value(0).unwrap(),
        &RdbValue::Blob(Vec::new())
    );

    // Insert a new edge without explicit id -> must allocate id >= 50043 and fire trigger.
    conn.execute("PRAGMA foreign_keys = ON", ())
        .await
        .expect("enable FK");
    conn.execute(
        "INSERT INTO edges (src_id, dst_id, kind, weight) VALUES (1, 2, 'post_mig', 3.5)",
        (),
    )
    .await
    .expect("post-migration edge insert");
    let new_id: i64 = conn
        .query_row("SELECT max(id) FROM edges", ())
        .await
        .expect("max edge id")
        .get(0)
        .unwrap();
    assert!(
        new_id >= 50_043,
        "sqlite_sequence floor not restored: expected >= 50043, got {new_id}"
    );

    let audit_row = conn
        .query_row("SELECT edge_id, note FROM audit_log", ())
        .await
        .expect("trigger must populate audit_log");
    assert_eq!(audit_row.get::<i64>(0).unwrap(), new_id);
    assert_eq!(audit_row.get::<String>(1).unwrap(), "post_mig");

    // Dangling FK must be rejected now that foreign_keys = ON.
    let fk_err = conn
        .execute(
            "INSERT INTO edges (src_id, dst_id, kind, weight) VALUES (999999, 1, 'bad', 0.0)",
            (),
        )
        .await;
    assert!(
        fk_err.is_err(),
        "dangling FK insert must fail after migration"
    );
}
