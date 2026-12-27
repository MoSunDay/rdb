//! Statement dispatch switch split from `sql::exec::mod` (`26-4`).

use super::*;

pub(super) async fn dispatch(
    shared: &Shared,
    sess: &mut SqlSession,
    stmt: Statement,
) -> SqlResult<ExecOutcome> {
    // DDL mutates the raft-replicated catalog; refusing it inside an
    // open transaction keeps snapshot reads consistent with the schema
    // they were planned against.
    // DIVERGENCE (ledger, T6 to lift): turso libraries support DDL
    // inside a transaction (SQLite semantics) -- this guard only sees
    // `sess.txn`, which turso sessions never set (their transactions
    // live on the pinned engine connection), so turso DDL executes
    // natively inside the open SQLite transaction while rocks DDL is
    // rejected.
    if sess.pending_elr.is_some()
        && !matches!(
            &stmt,
            Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
        )
    {
        tx::pipeline_elr::flush_deferred_elr(shared, sess).await?;
    }
    let mut stmt = stmt;
    if sess.strict_pk {
        if let Statement::CreateTable {
            ref mut columns,
            ref pk,
            ref engine,
            ..
        } = stmt
        {
            let has_int_pk = pk.len() == 1
                && columns.iter().any(|c| {
                    c.name.eq_ignore_ascii_case(&pk[0])
                        && c.sql_type == crate::sql::storage::schema::SqlType::Int
                });
            let has_auto = columns.iter().any(|c| c.auto_increment);
            let has_rowid = columns.iter().any(|c| c.name == "_rdb_rowid");
            if !engine.is_columnar() && !has_int_pk && !has_auto && !has_rowid {
                columns.push(crate::sql::parse::ast::ColumnSpec {
                    name: "_rdb_rowid".to_string(),
                    sql_type: crate::sql::storage::schema::SqlType::Int,
                    nullable: false,
                    auto_increment: true,
                    default: None,
                    checks: Vec::new(),
                    foreign_keys: Vec::new(),
                });
            }
        }
    }
    if let Some(txn) = sess.txn.as_mut() {
        if !txn.bulk_deletes.is_empty() {
            let keep_deferred = match &stmt {
                Statement::Commit | Statement::Rollback => true,
                Statement::Delete { table, .. } => !txn
                    .bulk_deletes
                    .iter()
                    .any(|b| b.schema.name.eq_ignore_ascii_case(table)),
                _ => false,
            };
            if !keep_deferred {
                tx::materialize_bulk_deletes(txn);
            }
        }
    }
    if sess.txn.is_some() {
        match &stmt {
            Statement::CreateTable { .. }
            | Statement::DropTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::AddColumn { .. }
            | Statement::DropColumn { .. }
            | Statement::RenameColumn { .. }
            | Statement::RenameTable { .. } => {
                return txn_ddl::stage_ddl(shared, sess, stmt);
            }
            Statement::CreateVectorIndex { .. }
            | Statement::TruncateTable { .. }
            | Statement::CreateDatabase { .. }
            | Statement::DropDatabase { .. } => {
                return Err(SqlError::new(
                    ErrorCode::TxnDdl,
                    "DDL not allowed inside a transaction".to_string(),
                ));
            }
            _ => {}
        }
    }
    // Per-session engine routing: turso_* databases ride the embedded
    // engine (None = host engine, fall through unchanged).
    #[cfg(feature = "turso-engine")]
    if let Some(out) = crate::sql::turso::route(shared, sess, &stmt).await? {
        return Ok(out);
    }
    match stmt {
        Statement::Begin => {
            // MySQL semantics: BEGIN implicitly commits any open txn.
            if let Some(txn) = sess.txn.take() {
                tx::commit_with_sync(shared, txn, sess.pragmas.synchronous).await?;
            }
            // Pin the snapshot to the cluster's latest applied ts (a
            // follower's own block lease can lag the raft cursor).
            shared.sql_ts.sync_cursor_frontier();
            sess.txn = Some(tx::begin(&shared.sql_ts));
            sess.txn_had_read = false;
            Ok(ExecOutcome::Ok)
        }
        Statement::Commit => {
            sess.txn_had_read = false;
            match sess.txn.take() {
                Some(txn) => {
                    tx::commit_with_sync(shared, txn, sess.pragmas.synchronous).await?;
                    Ok(ExecOutcome::Ok)
                }
                None => Ok(ExecOutcome::Ok),
            }
        }
        Statement::Rollback => {
            sess.txn_had_read = false;
            if let Some(txn) = sess.txn.take() {
                tx::rollback(&shared.sql_ts, txn);
            }
            Ok(ExecOutcome::Ok)
        }
        Statement::CreateTable { .. }
        | Statement::DropTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::CreateVectorIndex { .. }
        | Statement::DropIndex { .. }
        | Statement::TruncateTable { .. }
        | Statement::RenameTable { .. }
        | Statement::AddColumn { .. }
        | Statement::DropColumn { .. }
        | Statement::RenameColumn { .. } => ddl::run(shared, stmt).await,
        Statement::Insert { .. } => write::insert(shared, sess, stmt).await,
        Statement::Update { .. } => write::update(shared, sess, stmt).await,
        Statement::Delete { .. } => write::delete(shared, sess, stmt).await,
        Statement::Select(q) => {
            if sess.txn.is_some() {
                sess.txn_had_read = true;
            }
            let (columns, rows) = select::run(shared, sess, q).await?;
            Ok(ExecOutcome::Rows { columns, rows })
        }
        Statement::SelectCompound(cq) => {
            if sess.txn.is_some() {
                sess.txn_had_read = true;
            }
            let (columns, rows) = set_ops::run_statement(shared, sess, &cq).await?;
            Ok(ExecOutcome::Rows { columns, rows })
        }
        Statement::Explain(inner) => select::explain(shared, &inner),
        Statement::ExplainQueryPlan(inner) => explain_qp::run(shared, sess.txn.as_ref(), &inner),
        // Database objects (turso-engine libraries): CREATE/DROP
        // DATABASE ride the turso catalog arm on engine builds; a
        // featureless build answers the same 1235 the engine's other
        // boundaries use.
        Statement::CreateDatabase { .. } | Statement::DropDatabase { .. } => {
            #[cfg(feature = "turso-engine")]
            {
                crate::sql::turso::catalog::run(shared, sess, &stmt).await
            }
            #[cfg(not(feature = "turso-engine"))]
            {
                Err(SqlError::unsupported(
                    "CREATE/DROP DATABASE (built without the turso engine)",
                ))
            }
        }
        Statement::ShowTables
        | Statement::ShowColumns(_)
        | Statement::ShowFullColumns(_)
        | Statement::ShowIndexes(_)
        | Statement::ShowCreateTable(_)
        | Statement::ShowDatabases
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. } => show::run(shared, sess, &stmt),
        Statement::Use(db) => {
            // Enforce the exact same 1049 database validation as the MySQL
            // frontend's on_init hook so SQL-text `/*comment*/ USE ...`
            // cannot bypass `is_known_db` or perform turso path traversal.
            if !is_known_db(&shared.conf, &db) {
                return Err(SqlError::unknown_db(&db));
            }
            // Defensive in-process twin of the frontend's on_init
            // check: a turso session inside an open engine
            // transaction must not silently re-pin onto another
            // library (1235; see turso::check_use).
            #[cfg(feature = "turso-engine")]
            crate::sql::turso::check_use(sess, &db).await?;
            sess.db = db;
            Ok(ExecOutcome::Ok)
        }
        Statement::SetIgnored => Ok(ExecOutcome::Ok),
        Statement::Pragma { name, arg, is_set } => {
            pragma::execute(shared, sess, &name, arg.as_ref(), is_set).await
        }
        Statement::VacuumInto { target } => vacuum::execute(shared, target.as_ref()).await,
        Statement::CreateTrigger {
            name,
            if_not_exists,
            table,
            timing,
            event,
            update_columns,
            when_sql,
            body_stmts,
            raw_sql,
        } => {
            trigger::create_trigger(
                shared,
                sess,
                crate::sql::storage::schema::TriggerDef {
                    name,
                    table,
                    timing,
                    event,
                    update_columns,
                    when_sql,
                    body_stmts,
                    raw_sql,
                },
                if_not_exists,
            )
            .await
        }
        Statement::DropTrigger { name, if_exists } => {
            trigger::drop_trigger(shared, sess, &name, if_exists).await
        }
        Statement::SetIsolation { level } => {
            // Stored for `@@transaction_isolation` reporting; the
            // engine runs one isolation (snapshot = REPEATABLE READ).
            // DIVERGENCE (ledger, T6): turso libraries IGNORE the
            // isolation setting -- actual behavior is SQLite
            // connection-level locking semantics; the echoed value is
            // a session-side record only.
            sess.isolation = Some(level.replace(' ', "-"));
            Ok(ExecOutcome::Ok)
        }
        // SAVEPOINT family: real semantics over the staged write set.
        // MySQL starts an implicit transaction for a bare SAVEPOINT.
        Statement::Savepoint(name) => {
            let txn = sess.txn.get_or_insert_with(|| {
                shared.sql_ts.sync_cursor_frontier();
                tx::begin(&shared.sql_ts)
            });
            tx::savepoint(txn, &name);
            Ok(ExecOutcome::Ok)
        }
        Statement::RollbackTo { name } => match sess.txn.as_mut() {
            Some(txn) => {
                tx::rollback_to(txn, &name)?;
                Ok(ExecOutcome::Ok)
            }
            None => Err(tx::unknown_savepoint(&name)),
        },
        Statement::ReleaseSavepoint { name } => match sess.txn.as_mut() {
            Some(txn) => {
                tx::release_savepoint(txn, &name)?;
                Ok(ExecOutcome::Ok)
            }
            None => Err(tx::unknown_savepoint(&name)),
        },
    }
}
