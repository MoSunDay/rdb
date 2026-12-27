//! SQLite/MySQL `CREATE TRIGGER` / `DROP TRIGGER` catalog persistence and
//! atomic execution (`BEFORE`/`AFTER INSERT|UPDATE|DELETE`, `WHEN`, `OLD.*`/`NEW.*`,
//! `RAISE(ABORT|FAIL|ROLLBACK, 'msg')`, depth limit 16) (`03-4`).

use crate::sql::exec::ddl::{catalog_txn, CatalogMutation, DdlPlan};
use crate::sql::exec::expr::{eval, truthy};
use crate::sql::exec::scan::FromScope;
use crate::sql::exec::txn_ddl::TxnDdlOp;
use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{TableSchema, TriggerDef, TriggerEvent, TriggerTiming, Value};
use crate::state::Shared;

pub(crate) const TRIGGER_KEY_PREFIX: &str = "sql_trigger/";
const MAX_TRIGGER_DEPTH: usize = 16;

pub(crate) fn trigger_key(name: &str) -> String {
    format!("{TRIGGER_KEY_PREFIX}{}", name.to_ascii_lowercase())
}

/// Catalog keys of all persisted live triggers attached to `table`.
pub(crate) fn triggers_for_table_state(raft: &crate::state::RaftState, table: &str) -> Vec<String> {
    catalog::scan_prefix(raft, TRIGGER_KEY_PREFIX)
        .into_iter()
        .filter_map(|(k, v)| {
            if v.is_empty() {
                return None;
            }
            let def: TriggerDef = serde_json::from_str(&v).ok()?;
            def.table.eq_ignore_ascii_case(table).then_some(k)
        })
        .collect()
}

/// List all live triggers (merging open transaction's staged trigger DDL).
pub(crate) fn list_triggers(shared: &Shared, sess: Option<&SqlSession>) -> Vec<TriggerDef> {
    let mut by_name = std::collections::BTreeMap::new();
    {
        let raft = shared
            .raft
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in catalog::scan_prefix(&raft, TRIGGER_KEY_PREFIX) {
            if !v.is_empty() {
                if let Ok(def) = serde_json::from_str::<TriggerDef>(&v) {
                    by_name.insert(k, def);
                }
            }
        }
    }
    if let Some(txn) = sess.and_then(|s| s.txn.as_ref()) {
        for op in &txn.staged_ddl {
            match op {
                TxnDdlOp::CreateTrigger(def) => {
                    by_name.insert(trigger_key(&def.name), def.clone());
                }
                TxnDdlOp::DropTrigger(name) => {
                    by_name.remove(&trigger_key(name));
                }
                TxnDdlOp::DropTable(dropped) => {
                    by_name.retain(|_, def| !def.table.eq_ignore_ascii_case(dropped));
                }
                _ => {}
            }
        }
    }
    by_name.into_values().collect()
}

/// True when `table` has any registered trigger for `event`.
pub(crate) fn has_triggers_for(
    shared: &Shared,
    sess: &SqlSession,
    table: &str,
    event: TriggerEvent,
) -> bool {
    list_triggers(shared, Some(sess))
        .iter()
        .any(|t| t.table.eq_ignore_ascii_case(table) && t.event == event)
}

/// Execute `CREATE TRIGGER`. Stages into `sess.txn` if a transaction is open.
pub(crate) async fn create_trigger(
    shared: &Shared,
    sess: &mut SqlSession,
    def: TriggerDef,
    if_not_exists: bool,
) -> SqlResult<ExecOutcome> {
    let exists = list_triggers(shared, Some(sess))
        .iter()
        .any(|t| t.name.eq_ignore_ascii_case(&def.name));
    if exists {
        if if_not_exists {
            return Ok(ExecOutcome::Ok);
        }
        return Err(SqlError::new(
            ErrorCode::TableExists,
            format!("trigger '{}' already exists", def.name),
        ));
    }
    if let Some(txn) = sess.txn.as_mut() {
        txn.staged_ddl.push(TxnDdlOp::CreateTrigger(def));
        return Ok(ExecOutcome::Ok);
    }
    let key = trigger_key(&def.name);
    let val = serde_json::to_string(&def)
        .map_err(|e| SqlError::new(ErrorCode::Unknown, format!("serialize trigger: {e}")))?;
    let _ = catalog_txn(shared, move |_| {
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Kv { key, value: val }],
            schema: None,
            changed: true,
        })
    })
    .await?;
    Ok(ExecOutcome::Ok)
}

/// Execute `DROP TRIGGER`. Stages into `sess.txn` if a transaction is open.
pub(crate) async fn drop_trigger(
    shared: &Shared,
    sess: &mut SqlSession,
    name: &str,
    if_exists: bool,
) -> SqlResult<ExecOutcome> {
    let exists = list_triggers(shared, Some(sess))
        .iter()
        .any(|t| t.name.eq_ignore_ascii_case(name));
    if !exists {
        if if_exists {
            return Ok(ExecOutcome::Ok);
        }
        return Err(SqlError::new(
            ErrorCode::NoSuchTable,
            format!("no such trigger: {name}"),
        ));
    }
    if let Some(txn) = sess.txn.as_mut() {
        txn.staged_ddl.push(TxnDdlOp::DropTrigger(name.to_string()));
        return Ok(ExecOutcome::Ok);
    }
    let key = trigger_key(name);
    let _ = catalog_txn(shared, move |_| {
        Ok(DdlPlan {
            mutations: vec![CatalogMutation::Kv {
                key,
                value: String::new(),
            }],
            schema: None,
            changed: true,
        })
    })
    .await?;
    Ok(ExecOutcome::Ok)
}

/// Fire all matching triggers of `(table, timing, event)` for one row transition.
pub(crate) async fn fire_triggers(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    timing: TriggerTiming,
    event: TriggerEvent,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
) -> SqlResult<()> {
    let matching: Vec<TriggerDef> = list_triggers(shared, Some(sess))
        .into_iter()
        .filter(|t| {
            if !t.table.eq_ignore_ascii_case(&schema.name) || t.timing != timing || t.event != event
            {
                return false;
            }
            if event == TriggerEvent::Update && !t.update_columns.is_empty() {
                if let (Some(o), Some(n)) = (old_row, new_row) {
                    return t.update_columns.iter().any(|c| {
                        schema
                            .column_index(c)
                            .is_some_and(|idx| o.get(idx) != n.get(idx))
                    });
                }
            }
            true
        })
        .collect();
    if matching.is_empty() {
        return Ok(());
    }
    if sess.trigger_depth >= MAX_TRIGGER_DEPTH {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("trigger recursion depth exceeds limit ({MAX_TRIGGER_DEPTH})"),
        ));
    }
    sess.trigger_depth += 1;
    let res = run_matching(shared, sess, schema, &matching, old_row, new_row).await;
    sess.trigger_depth -= 1;
    res
}

async fn run_matching(
    shared: &Shared,
    sess: &mut SqlSession,
    schema: &TableSchema,
    triggers: &[TriggerDef],
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
) -> SqlResult<()> {
    for trig in triggers {
        if let Some(when_sql) = &trig.when_sql {
            let expanded = substitute_old_new_sql(when_sql, schema, old_row, new_row)?;
            let stmt = crate::sql::parse::parse_statement(&format!("SELECT ({expanded})"))?;
            let Statement::Select(q) = stmt else {
                continue;
            };
            if let Some(crate::sql::parse::ast::SelectItem::Expr { expr, .. }) = q.items.first() {
                let v = eval(expr, &FromScope::default(), &[])?;
                if !truthy(&v)? {
                    continue;
                }
            }
        }
        for body_sql in &trig.body_stmts {
            let expanded = substitute_old_new_sql(body_sql, schema, old_row, new_row)?;
            let stmt = crate::sql::parse::parse_statement(&expanded)?;
            let _ = Box::pin(crate::sql::exec::execute(shared, sess, stmt)).await?;
        }
    }
    Ok(())
}

/// Evaluate `RAISE(ABORT|FAIL|ROLLBACK, 'msg')` / `RAISE(IGNORE)` scalar function.
pub(crate) fn eval_raise(args: &[Value]) -> SqlResult<Value> {
    let Some(Value::Str(kind)) = args.first() else {
        return Err(SqlError::new(
            ErrorCode::CheckConstraintViolated,
            "RAISE() requires action (ABORT/FAIL/ROLLBACK/IGNORE)",
        ));
    };
    if kind.eq_ignore_ascii_case("ignore") {
        return Ok(Value::Null);
    }
    let msg = match args.get(1) {
        Some(Value::Str(s)) => s.clone(),
        _ => format!("RAISE({kind})"),
    };
    Err(SqlError::new(ErrorCode::CheckConstraintViolated, msg))
}

/// Lexically replace `OLD.<col>` and `NEW.<col>` references (outside quotes)
/// with SQL literals of the corresponding column values.
fn substitute_old_new_sql(
    sql: &str,
    schema: &TableSchema,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
) -> SqlResult<String> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 32);
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if matches!(b, b'\'' | b'"' | b'`') {
            let start = i;
            let q = b;
            i += 1;
            while i < len {
                if bytes[i] == q {
                    i += 1;
                    if i < len && bytes[i] == q {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            out.push_str(&sql[start..i]);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &sql[start..i];
            if (word.eq_ignore_ascii_case("old") || word.eq_ignore_ascii_case("new"))
                && i < len
                && bytes[i] == b'.'
            {
                let cstart = i + 1;
                let mut cend = cstart;
                while cend < len && (bytes[cend].is_ascii_alphanumeric() || bytes[cend] == b'_') {
                    cend += 1;
                }
                if cend > cstart {
                    let col_name = &sql[cstart..cend];
                    let row = if word.eq_ignore_ascii_case("old") {
                        old_row
                    } else {
                        new_row
                    };
                    if let (Some(r), Some(idx)) = (row, schema.column_index(col_name)) {
                        out.push_str(&sql_literal(&r[idx]));
                        i = cend;
                        continue;
                    }
                }
            }
            // Quote RAISE(ABORT, ...) bare action keyword into 'ABORT' so normal SQL parser accepts it!
            if word.eq_ignore_ascii_case("raise") {
                out.push_str(word);
                if i < len && bytes[i] == b'(' {
                    out.push('(');
                    i += 1;
                    while i < len && bytes[i].is_ascii_whitespace() {
                        out.push(bytes[i] as char);
                        i += 1;
                    }
                    let kstart = i;
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let kw = &sql[kstart..i];
                    if matches!(
                        kw.to_ascii_uppercase().as_str(),
                        "ABORT" | "FAIL" | "ROLLBACK" | "IGNORE"
                    ) {
                        out.push('\'');
                        out.push_str(kw);
                        out.push('\'');
                        continue;
                    }
                    out.push_str(kw);
                }
                continue;
            }
            out.push_str(word);
            continue;
        }
        let Some(ch) = sql[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

fn sql_literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Bool(b) => if *b { "1" } else { "0" }.into(),
        Value::Int(i) => i.to_string(),
        Value::Double(d) => format!("{d}"),
        Value::Decimal(m, s) => crate::sql::storage::schema::format_decimal(*m, *s),
        Value::Str(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Date(d) => format!("'{}'", crate::sql::temporal::format_date(*d)),
        Value::DateTime(us) => format!("'{}'", crate::sql::temporal::format_datetime(*us)),
        Value::Vector(vec) => format!("'{}'", crate::sql::storage::vector::format_vector(vec)),
        Value::Bytes(b) => format!("'{}'", String::from_utf8_lossy(b).replace('\'', "''")),
    }
}
