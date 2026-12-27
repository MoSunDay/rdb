//! SQLite/Turso `PRAGMA` settings and execution dispatch (`03-3`).

use crate::sql::exec::ddl::{catalog_txn, CatalogMutation, DdlPlan};
use crate::sql::exec::expr::eval;
use crate::sql::exec::pragma_meta::{
    parse_bool_pragma, parse_int_pragma, parse_named_int, pragma_foreign_key_list,
    pragma_index_info, pragma_index_list, pragma_integrity_check, pragma_str, pragma_table_info,
};
use crate::sql::exec::scan::FromScope;
use crate::sql::exec::{ColMeta, ExecOutcome, SqlSession};
use crate::sql::parse::ast::Expr;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{SqlType, Value};
use crate::state::Shared;

const USER_VERSION_KEY: &str = "sql_pragma/user_version";
const SCHEMA_VERSION_KEY: &str = "sql_pragma/schema_version";

/// Per-connection SQLite PRAGMA state stored on [`SqlSession`].
#[derive(Debug, Clone)]
pub struct PragmaSettings {
    pub foreign_keys: bool,
    pub journal_mode: String,
    pub synchronous: i64,
    pub busy_timeout: i64,
    pub cache_size: i64,
    pub temp_store: i64,
    pub mmap_size: i64,
    pub page_size: i64,
    pub auto_vacuum: i64,
    pub query_only: bool,
}

impl Default for PragmaSettings {
    fn default() -> Self {
        Self {
            foreign_keys: true,
            journal_mode: "wal".to_string(),
            synchronous: 2,
            busy_timeout: 5000,
            cache_size: -2000,
            temp_store: 0,
            mmap_size: 0,
            page_size: 4096,
            auto_vacuum: 0,
            query_only: false,
        }
    }
}

/// Execute one `PRAGMA` statement.
pub(crate) async fn execute(
    shared: &Shared,
    sess: &mut SqlSession,
    name: &str,
    arg: Option<&Expr>,
    is_set: bool,
) -> SqlResult<ExecOutcome> {
    let val = match arg {
        Some(e) => Some(eval(e, &FromScope::default(), &[])?),
        None => None,
    };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "table_info" => pragma_table_info(shared, sess.txn.as_ref(), val.as_ref()),
        "index_list" => pragma_index_list(shared, sess.txn.as_ref(), val.as_ref()),
        "index_info" => pragma_index_info(shared, val.as_ref()),
        "foreign_key_list" => pragma_foreign_key_list(shared, val.as_ref()),
        "foreign_keys" => {
            if let Some(v) = val {
                sess.pragmas.foreign_keys = parse_bool_pragma(&v)?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "foreign_keys",
                SqlType::Int,
                Value::Int(i64::from(sess.pragmas.foreign_keys)),
            ))
        }
        "journal_mode" => {
            if let Some(v) = val {
                sess.pragmas.journal_mode = pragma_str(&v).to_ascii_lowercase();
            }
            Ok(single_row(
                "journal_mode",
                SqlType::VarChar,
                Value::Str(sess.pragmas.journal_mode.clone()),
            ))
        }
        "synchronous" => {
            if let Some(v) = val {
                sess.pragmas.synchronous = parse_named_int(
                    &v,
                    &[("OFF", 0), ("NORMAL", 1), ("FULL", 2), ("EXTRA", 3)],
                    "synchronous",
                )?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "synchronous",
                SqlType::Int,
                Value::Int(sess.pragmas.synchronous),
            ))
        }
        "busy_timeout" => {
            if let Some(v) = val {
                sess.pragmas.busy_timeout = parse_int_pragma(&v)?;
            }
            Ok(single_row(
                "timeout",
                SqlType::Int,
                Value::Int(sess.pragmas.busy_timeout),
            ))
        }
        "user_version" => {
            if let Some(v) = val {
                let n = parse_int_pragma(&v)?;
                write_catalog_kv(shared, USER_VERSION_KEY, &n.to_string()).await?;
                return Ok(ExecOutcome::Ok);
            }
            let n = read_catalog_i64(shared, USER_VERSION_KEY).unwrap_or(0);
            Ok(single_row("user_version", SqlType::Int, Value::Int(n)))
        }
        "schema_version" => {
            if let Some(v) = val {
                let n = parse_int_pragma(&v)?;
                write_catalog_kv(shared, SCHEMA_VERSION_KEY, &n.to_string()).await?;
                return Ok(ExecOutcome::Ok);
            }
            let n = read_catalog_i64(shared, SCHEMA_VERSION_KEY)
                .unwrap_or_else(|| catalog::list_tables(shared).len() as i64);
            Ok(single_row("schema_version", SqlType::Int, Value::Int(n)))
        }
        "query_only" => {
            if let Some(v) = val {
                sess.pragmas.query_only = parse_bool_pragma(&v)?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "query_only",
                SqlType::Int,
                Value::Int(i64::from(sess.pragmas.query_only)),
            ))
        }
        "wal_checkpoint" => {
            let mut flushed = 0i64;
            #[cfg(feature = "backend-orkv")]
            #[allow(irrefutable_let_patterns)]
            if let crate::store::Store::Orkv(ref os) = *shared.store {
                if let Some(db) = crate::store::orkv_store::inner_db(os) {
                    if let Ok(Some(_)) = orkv::orkv_flush(db) {
                        flushed = 1;
                    }
                }
            }
            Ok(ExecOutcome::Rows {
                columns: vec![
                    ColMeta::computed("", "busy", SqlType::Int),
                    ColMeta::computed("", "log", SqlType::Int),
                    ColMeta::computed("", "checkpointed", SqlType::Int),
                ],
                rows: vec![vec![
                    Value::Int(0),
                    Value::Int(flushed),
                    Value::Int(flushed),
                ]],
            })
        }
        "integrity_check" | "quick_check" => pragma_integrity_check(shared),
        "cache_size" => {
            if let Some(v) = val {
                sess.pragmas.cache_size = parse_int_pragma(&v)?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "cache_size",
                SqlType::Int,
                Value::Int(sess.pragmas.cache_size),
            ))
        }
        "temp_store" => {
            if let Some(v) = val {
                sess.pragmas.temp_store = parse_named_int(
                    &v,
                    &[("DEFAULT", 0), ("FILE", 1), ("MEMORY", 2)],
                    "temp_store",
                )?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "temp_store",
                SqlType::Int,
                Value::Int(sess.pragmas.temp_store),
            ))
        }
        "mmap_size" => {
            if let Some(v) = val {
                sess.pragmas.mmap_size = parse_int_pragma(&v)?;
            }
            Ok(single_row(
                "mmap_size",
                SqlType::Int,
                Value::Int(sess.pragmas.mmap_size),
            ))
        }
        "page_size" => {
            if let Some(v) = val {
                sess.pragmas.page_size = parse_int_pragma(&v)?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "page_size",
                SqlType::Int,
                Value::Int(sess.pragmas.page_size),
            ))
        }
        "auto_vacuum" => {
            if let Some(v) = val {
                sess.pragmas.auto_vacuum = parse_named_int(
                    &v,
                    &[("NONE", 0), ("FULL", 1), ("INCREMENTAL", 2)],
                    "auto_vacuum",
                )?;
                if is_set {
                    return Ok(ExecOutcome::Ok);
                }
            }
            Ok(single_row(
                "auto_vacuum",
                SqlType::Int,
                Value::Int(sess.pragmas.auto_vacuum),
            ))
        }
        "locking_mode" => Ok(single_row(
            "locking_mode",
            SqlType::VarChar,
            Value::Str("normal".into()),
        )),
        "read_uncommitted"
        | "recursive_triggers"
        | "case_sensitive_like"
        | "defer_foreign_keys" => {
            if is_set || val.is_some() {
                Ok(ExecOutcome::Ok)
            } else {
                Ok(single_row(&lower, SqlType::Int, Value::Int(0)))
            }
        }
        other => Err(SqlError::unsupported(format!("PRAGMA {other}"))),
    }
}

fn single_row(col: &str, ty: SqlType, val: Value) -> ExecOutcome {
    ExecOutcome::Rows {
        columns: vec![ColMeta::computed("", col, ty)],
        rows: vec![vec![val]],
    }
}

fn read_catalog_i64(shared: &Shared, key: &str) -> Option<i64> {
    let raft = shared.raft.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let raw = crate::state::raft_get(&raft, key);
    if raw.is_empty() {
        None
    } else {
        raw.parse::<i64>().ok()
    }
}

async fn write_catalog_kv(shared: &Shared, key: &str, value: &str) -> SqlResult<()> {
    let k = key.to_string();
    let v = value.to_string();
    let _ = catalog_txn(shared, move |_| {
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Kv { key: k, value: v }],
            schema: None,
            changed: true,
        })
    })
    .await?;
    Ok(())
}
