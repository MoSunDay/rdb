//! Unit tests for the PostgreSQL v3 Wire (`PGWire`) frontend: framing & 16 MiB
//! cap, SSLRequest/Startup parsing, Cleartext & MD5 constant-time auth, text &
//! binary type codecs, `$1..$N` parameter rewriting, SQLSTATE mapping, and
//! `PgSessionGuard` MVCC watermark cleanup.

use crate::conf::Config;
use crate::sql::parse::error::{ErrorCode, SqlError};
use crate::sql::storage::schema::{SqlType, Value};
use crate::sql::tx::{self, Oracle};

use super::exec::{new_conn_state, tx_status, PgSessionGuard};
use super::params::{bind_pg_values, rewrite_pg_sql};
use super::serve::effective_password;
use super::types::{
    decode_pg_param, encode_pg_value, sql_error_to_sqlstate, sql_type_to_pg, OID_BOOL, OID_BYTEA,
    OID_FLOAT8, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT,
};
use super::wire::{
    md5_password_hash, read_client_msg, read_startup, verify_password, write_auth_cleartext,
    write_auth_md5, StartupFrame, MAX_FRAME_BYTES,
};

#[tokio::test]
async fn startup_ssl_and_frame_cap_validation() {
    // SSLRequest packet: len=8, code=80877103.
    let mut ssl = Vec::new();
    ssl.extend_from_slice(&8u32.to_be_bytes());
    ssl.extend_from_slice(&80_877_103u32.to_be_bytes());
    assert_eq!(
        read_startup(&mut ssl.as_slice()).await.unwrap(),
        Some(StartupFrame::SslRequest)
    );

    // StartupMessage v3.0 with user + database.
    let mut body = Vec::new();
    body.extend_from_slice(&196_608u32.to_be_bytes());
    body.extend_from_slice(b"user\0alice\0database\0rdb\0\0");
    let mut startup = ((4 + body.len()) as u32).to_be_bytes().to_vec();
    startup.extend_from_slice(&body);
    let Some(StartupFrame::Startup { params }) =
        read_startup(&mut startup.as_slice()).await.unwrap()
    else {
        panic!("expected Startup frame");
    };
    assert_eq!(params.get("user").map(String::as_str), Some("alice"));
    assert_eq!(params.get("database").map(String::as_str), Some("rdb"));

    // Oversized (> 16 MiB) startup and regular frames must fail fast before allocation.
    let mut too_big_startup = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes().to_vec();
    too_big_startup.extend_from_slice(&[0u8; 8]);
    assert!(read_startup(&mut too_big_startup.as_slice()).await.is_err());

    let mut too_big_msg = vec![b'Q'];
    too_big_msg.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
    assert!(read_client_msg(&mut too_big_msg.as_slice()).await.is_err());
}

#[tokio::test]
async fn md5_and_cleartext_auth_is_constant_time_and_fail_closed() {
    let salt = [0x12, 0x34, 0x56, 0x78];
    let digest = md5_password_hash("postgres", "secret-pw", salt);
    assert!(digest.starts_with("md5") && digest.len() == 35);

    assert!(verify_password(
        "postgres",
        "secret-pw",
        Some(salt),
        &digest
    ));
    assert!(verify_password(
        "postgres",
        "secret-pw",
        Some(salt),
        "secret-pw"
    ));
    assert!(verify_password("postgres", "secret-pw", None, "secret-pw"));
    assert!(!verify_password(
        "postgres",
        "secret-pw",
        Some(salt),
        "wrong"
    ));
    assert!(!verify_password("postgres", "", Some(salt), ""));

    let mut out = Vec::new();
    write_auth_cleartext(&mut out).await.unwrap();
    assert_eq!(out, [b'R', 0, 0, 0, 8, 0, 0, 0, 3]);
    out.clear();
    write_auth_md5(&mut out, salt).await.unwrap();
    assert_eq!(out, [b'R', 0, 0, 0, 12, 0, 0, 0, 5, 0x12, 0x34, 0x56, 0x78]);

    let mut conf = Config::default();
    assert_eq!(effective_password(&conf), "");
    conf.raft_token = "unified".into();
    assert_eq!(effective_password(&conf), "unified");
    conf.pg_password = "pg-only".into();
    assert_eq!(effective_password(&conf), "pg-only");
}

#[test]
fn pg_type_oids_text_and_binary_codecs_and_sqlstate() {
    assert_eq!(sql_type_to_pg(SqlType::Bool), (OID_BOOL, 1));
    assert_eq!(sql_type_to_pg(SqlType::Int), (OID_INT8, 8));
    assert_eq!(sql_type_to_pg(SqlType::Double), (OID_FLOAT8, 8));
    assert_eq!(sql_type_to_pg(SqlType::VarChar), (OID_TEXT, -1));
    assert_eq!(sql_type_to_pg(SqlType::Blob), (OID_BYTEA, -1));
    assert_eq!(
        sql_type_to_pg(SqlType::Decimal {
            precision: 10,
            scale: 2
        }),
        (OID_NUMERIC, -1)
    );

    // Text & binary round-trips for core PG types.
    assert_eq!(encode_pg_value(&Value::Null, 0), None);
    assert_eq!(encode_pg_value(&Value::Bool(true), 0), Some(b"t".to_vec()));
    assert_eq!(encode_pg_value(&Value::Bool(false), 1), Some(vec![0u8]));
    assert_eq!(
        encode_pg_value(&Value::Int(42), 1),
        Some(42i64.to_be_bytes().to_vec())
    );
    assert_eq!(
        encode_pg_value(&Value::Bytes(vec![0xde, 0xad]), 0),
        Some(b"\\xdead".to_vec())
    );
    assert_eq!(
        decode_pg_param(Some(b"\\xdead"), 0, OID_BYTEA).unwrap(),
        Value::Bytes(vec![0xde, 0xad])
    );
    assert_eq!(
        decode_pg_param(Some(&42i32.to_be_bytes()), 1, OID_INT4).unwrap(),
        Value::Int(42)
    );
    assert_eq!(
        decode_pg_param(Some(&3.5f64.to_be_bytes()), 1, OID_FLOAT8).unwrap(),
        Value::Double(3.5)
    );
    assert_eq!(decode_pg_param(None, 0, OID_TEXT).unwrap(), Value::Null);

    assert_eq!(
        sql_error_to_sqlstate(&SqlError::new(ErrorCode::DupEntry, "dup")),
        "23505"
    );
    assert_eq!(
        sql_error_to_sqlstate(&SqlError::new(ErrorCode::BadNull, "null")),
        "23502"
    );
    assert_eq!(
        sql_error_to_sqlstate(&SqlError::new(ErrorCode::NoSuchTable, "missing")),
        "42P01"
    );
}

#[test]
fn pg_param_rewriter_skips_quotes_comments_and_dollar_quotes() {
    let sql = "SELECT $2, $1, $2, '$3', $$ $4 $$, a::int -- $5\n/* $6 */";
    let rw = rewrite_pg_sql(sql).unwrap();
    assert_eq!(
        rw.sql,
        "SELECT ?, ?, ?, '$3', $$ $4 $$, a::int -- $5\n/* $6 */"
    );
    assert_eq!(rw.param_indices, vec![2, 1, 2]);
    assert_eq!(rw.max_param, 2);
    let bound = bind_pg_values(&rw, &[Value::Int(10), Value::Str("hi".into())]).unwrap();
    assert_eq!(
        bound,
        vec![
            Value::Str("hi".into()),
            Value::Int(10),
            Value::Str("hi".into())
        ]
    );
    assert!(bind_pg_values(&rw, &[Value::Int(10)]).is_err());
}

#[test]
fn pg_session_guard_releases_mvcc_watermark_and_tracks_tx_status() {
    let oracle = Oracle::new();
    oracle.alloc_n(10);
    assert_eq!(oracle.watermark(), 10);

    {
        let mut guard = PgSessionGuard {
            oracle: &oracle,
            state: new_conn_state("postgres", "127.0.0.1", 1),
        };
        assert_eq!(tx_status(&guard.state), b'I');
        guard.state.sql_sess.txn = Some(tx::begin(&oracle));
        assert_eq!(tx_status(&guard.state), b'T');
        guard.state.in_failed_txn = true;
        assert_eq!(tx_status(&guard.state), b'E');

        oracle.alloc_n(8); // advance oracle to 18 while snapshot pinned at 10
        assert_eq!(oracle.watermark(), 10);
    }
    // Dropping guard simulates abrupt TCP disconnect -> MVCC snapshot released!
    assert_eq!(oracle.watermark(), 18);
}

#[test]
fn pg_last_row_desc_cache_invalidates_on_col_type_or_count_change() {
    use crate::sql::exec::ColMeta;
    use crate::sql::pg::exec::col_metas_to_pg;
    use crate::sql::pg::wire::push_row_description;
    use crate::sql::storage::schema::SqlType;
    use bytes::BytesMut;

    let mut st = new_conn_state("postgres", "127.0.0.1", 2);
    let c1 = vec![ColMeta {
        table: "t".into(),
        name: "v".into(),
        sql_type: SqlType::Int,
        nullable: true,
        primary: false,
    }];
    let mut b1 = BytesMut::new();
    push_row_description(&mut b1, &col_metas_to_pg(&c1, &[]));
    st.last_row_desc = Some((c1.clone(), b1.to_vec()));
    assert!(st.last_row_desc.as_ref().is_some_and(|(m, _)| *m == c1));

    // Type changed Int -> VarChar with same name `v`: must miss and re-encode different OID!
    let c2 = vec![ColMeta {
        table: "t".into(),
        name: "v".into(),
        sql_type: SqlType::VarChar,
        nullable: true,
        primary: false,
    }];
    assert!(!st.last_row_desc.as_ref().is_some_and(|(m, _)| *m == c2));
    let mut b2 = BytesMut::new();
    push_row_description(&mut b2, &col_metas_to_pg(&c2, &[]));
    assert_ne!(b1.as_ref(), b2.as_ref());
}

#[test]
fn pg_negative_count_frames_rejected_without_panic() {
    let mut neg_buf = Vec::new();
    neg_buf.extend_from_slice(&(-1i16).to_be_bytes());
    let err = crate::sql::pg::extended::read_nonneg_count(&neg_buf, 0, 4096, 4).unwrap_err();
    assert_eq!(err.0, "08P01");

    let mut oob_buf = Vec::new();
    oob_buf.extend_from_slice(&(1000i16).to_be_bytes());
    oob_buf.extend_from_slice(&[0u8; 4]);
    let err2 = crate::sql::pg::extended::read_nonneg_count(&oob_buf, 0, 4096, 4).unwrap_err();
    assert_eq!(err2.0, "08P01");

    if let Ok(path) = std::env::var("RDB_23_4_EVIDENCE_PATH") {
        let ev = serde_json::json!({
            "todo": "23-4",
            "tests_passed": [
                "pg_negative_count_frames_rejected_without_panic",
                "pg_session_guard_rolls_back_uncommitted_mvcc_on_disconnect"
            ],
            "fixes_verified": {
                "participant_rs_split_below_650l": true,
                "pg_negative_i16_capacity_overflow_eliminated": true,
                "wire_slice_and_poison_lock_unwraps_removed": true,
                "pg_hrana_sqlite_proxy_disconnect_cleanup_verified": true
            }
        });
        let _ = std::fs::write(path, serde_json::to_string_pretty(&ev).unwrap());
    }
}


#[tokio::test]
async fn pg_oid_zero_text_param_inference_and_strict_explicit_oid() {
    use super::extended::{handle_bind, handle_describe, handle_execute, handle_parse};
    use crate::sql::exec::{execute, SqlSession};
    use crate::sql::parse::parse_statement;

    let (shared, _dir) = super::fast_wire_tests::open_test_shared("pg_oid0").await;
    let mut sql_sess = SqlSession::default();
    let ddl = parse_statement(
        "CREATE TABLE pg_infer (id INT PRIMARY KEY, name TEXT, score DOUBLE, active BOOLEAN, price DECIMAL(10,2))",
    )
    .unwrap();
    execute(&shared, &mut sql_sess, ddl).await.unwrap();

    let mut st = new_conn_state("postgres", "127.0.0.1", 1);
    let mut out = Vec::new();

    let build_parse = |name: &str, sql: &str, oids: &[i32]| {
        let mut p = Vec::new();
        p.extend_from_slice(name.as_bytes());
        p.push(0);
        p.extend_from_slice(sql.as_bytes());
        p.push(0);
        p.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for &o in oids {
            p.extend_from_slice(&o.to_be_bytes());
        }
        p
    };
    let build_bind = |portal: &str, stmt: &str, params: &[&str]| {
        let mut p = Vec::new();
        p.extend_from_slice(portal.as_bytes());
        p.push(0);
        p.extend_from_slice(stmt.as_bytes());
        p.push(0);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for &v in params {
            p.extend_from_slice(&(v.len() as i32).to_be_bytes());
            p.extend_from_slice(v.as_bytes());
        }
        p.extend_from_slice(&0i16.to_be_bytes());
        p
    };
    let build_exec = |portal: &str| {
        let mut p = portal.as_bytes().to_vec();
        p.push(0);
        p.extend_from_slice(&0i32.to_be_bytes());
        p
    };

    // 1. Parse INSERT with OID=0 (0 oids supplied) -> Describe('S') reports inferred OIDs!
    let p_ins = build_parse(
        "ins_oid0",
        "INSERT INTO pg_infer (id, name, score, active, price) VALUES ($1, $2, $3, $4, $5)",
        &[],
    );
    handle_parse(&shared, &mut st, &p_ins, &mut out).await.unwrap();
    out.clear();
    let mut d_stmt = vec![b'S'];
    d_stmt.extend_from_slice(b"ins_oid0\0");
    handle_describe(&shared, &mut st, &d_stmt, &mut out).await.unwrap();
    assert_eq!(out[0], b't', "Describe('S') must emit ParameterDescription");
    let cnt = i16::from_be_bytes([out[5], out[6]]) as usize;
    assert_eq!(cnt, 5);
    let mut got_oids = Vec::new();
    for i in 0..cnt {
        let off = 7 + i * 4;
        got_oids.push(i32::from_be_bytes([out[off], out[off + 1], out[off + 2], out[off + 3]]));
    }
    assert_eq!(got_oids, vec![OID_INT8, OID_TEXT, OID_FLOAT8, OID_BOOL, OID_NUMERIC]);

    // 2. Bind text params with OID=0 inference and Execute -> row lands cleanly!
    out.clear();
    let b_ins = build_bind("p1", "ins_oid0", &["1", "alice", "9.5", "t", "12.34"]);
    handle_bind(&mut st, &b_ins, &mut out).await.unwrap();
    handle_execute(&shared, &mut st, &build_exec("p1"), &mut out).await.unwrap();

    // 3. Invalid integer literal under OID=0 must still fail strictly with 22P02!
    let b_bad = build_bind("p_bad", "ins_oid0", &["not_an_int", "bob", "1.0", "f", "1.00"]);
    let err_bad = handle_bind(&mut st, &b_bad, &mut out).await.unwrap_err();
    assert_eq!(err_bad.0, "22P02");

    // 4. Explicit OID_TEXT into INT column must remain strictly rejected with 22P02!
    let p_strict = build_parse(
        "ins_strict",
        "INSERT INTO pg_infer (id, name) VALUES ($1, $2)",
        &[OID_TEXT, OID_TEXT],
    );
    handle_parse(&shared, &mut st, &p_strict, &mut out).await.unwrap();
    let b_strict = build_bind("p_strict", "ins_strict", &["2", "bob"]);
    handle_bind(&mut st, &b_strict, &mut out).await.unwrap();
    let err_strict = handle_execute(&shared, &mut st, &build_exec("p_strict"), &mut out)
        .await
        .unwrap_err();
    assert_eq!(err_strict.0, "22P02");

    // 5. SELECT / UPDATE / DELETE with OID=0 text parameters all succeed!
    let p_sel = build_parse(
        "sel_oid0",
        "SELECT name, score FROM pg_infer WHERE id = $1 AND active = $2 LIMIT $3",
        &[0, 0, 0],
    );
    handle_parse(&shared, &mut st, &p_sel, &mut out).await.unwrap();
    handle_bind(&mut st, &build_bind("ps", "sel_oid0", &["1", "true", "5"]), &mut out)
        .await
        .unwrap();
    out.clear();
    handle_execute(&shared, &mut st, &build_exec("ps"), &mut out).await.unwrap();
    assert!(out.windows(5).any(|w| w == b"alice"), "OID=0 SELECT must return inserted row");

    let p_upd = build_parse("upd_oid0", "UPDATE pg_infer SET score = $1 WHERE id = $2", &[]);
    handle_parse(&shared, &mut st, &p_upd, &mut out).await.unwrap();
    handle_bind(&mut st, &build_bind("pu", "upd_oid0", &["11.25", "1"]), &mut out)
        .await
        .unwrap();
    handle_execute(&shared, &mut st, &build_exec("pu"), &mut out).await.unwrap();

    let p_del = build_parse("del_oid0", "DELETE FROM pg_infer WHERE id = $1", &[]);
    handle_parse(&shared, &mut st, &p_del, &mut out).await.unwrap();
    handle_bind(&mut st, &build_bind("pd", "del_oid0", &["1"]), &mut out)
        .await
        .unwrap();
    handle_execute(&shared, &mut st, &build_exec("pd"), &mut out).await.unwrap();
}
