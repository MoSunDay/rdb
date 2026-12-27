//! Hrana pipeline execution over `crate::sql::{parse, exec}` (pure functions
//! operating on plain [`BatonSession`] and [`HranaRuntime`] state).

use std::collections::HashMap;
use std::time::Instant;

use crate::sql::exec;
use crate::sql::parse::ast::Statement;
use crate::sql::parse::ast_cache;
use crate::sql::storage::schema::Value;
use crate::state::Shared;

use super::baton::{
    checkin_session, checkout_session, rollback_session, BatonSession, HranaRuntime, InFlightGuard,
    MAX_STORED_SQL,
};
use super::codec::{hrana_to_value, outcome_to_stmt_result, sql_error_to_hrana};
use super::namespace::{
    derive_attach_ns, filter_namespace_outcome, parse_attach_detach, rewrite_attached_sql,
    rewrite_stmt_for_namespace, AttachCmd,
};
use super::params::{rewrite_params, scan_param_names, split_sql_sequence};
use super::proto::{
    hrana_err, BatchCond, BatchReq, BatchResult, DescribeParam, DescribeResult, HranaError,
    PipelineReq, PipelineResp, StmtReq, StmtResult, StreamReq, StreamResp, StreamResult,
};

/// High-level outcome of one HTTP pipeline request.
pub enum PipelineOutcome {
    Ok(PipelineResp),
    BadBaton(HranaError),
    TooManySessions(HranaError),
}

/// Execute one Hrana `/v2/pipeline` or `/v3/pipeline` request against `shared`.
pub async fn run_pipeline(
    shared: &Shared,
    rt: &HranaRuntime,
    req: PipelineReq,
    peer_host: &str,
) -> PipelineOutcome {
    run_pipeline_in_db(shared, rt, req, peer_host, None).await
}

/// Execute a Hrana pipeline scoped to an optional logical database namespace (`11-4`).
pub async fn run_pipeline_in_db(
    shared: &Shared,
    rt: &HranaRuntime,
    req: PipelineReq,
    peer_host: &str,
    db_ns: Option<String>,
) -> PipelineOutcome {
    let checked_out =
        match checkout_session(&shared.sql_ts, rt, req.baton.as_deref(), peer_host, db_ns) {
            Ok(s) => s,
            Err(err) => return PipelineOutcome::BadBaton(err),
        };
    let mut guard = InFlightGuard {
        oracle: &shared.sql_ts,
        session: Some(checked_out),
    };
    let mut closed = false;
    let mut results = Vec::with_capacity(req.requests.len());
    if let Some(s) = guard.session.as_mut() {
        s.sql_sess.defer_elr_sync = should_defer_elr(&req.requests);
    }
    for item in req.requests {
        if closed {
            results.push(StreamResult::Error { error: hrana_err("STREAM_CLOSED", "stream has already been closed") });
            continue;
        }
        let Some(sess) = guard.session.as_mut() else {
            results.push(StreamResult::Error { error: hrana_err("INTERNAL", "in-flight session missing") });
            break;
        };
        results.push(run_stream_req(shared, sess, item, &mut closed).await);
    }
    if let Some(s) = guard.session.as_mut() {
        finish_pipeline_elr(shared, &mut s.sql_sess, &mut results).await;
    }
    let Some(mut sess) = guard.session.take() else {
        return PipelineOutcome::Ok(PipelineResp { baton: None, base_url: None, results });
    };
    if closed {
        rollback_session(&shared.sql_ts, &mut sess.sql_sess);
        return PipelineOutcome::Ok(PipelineResp { baton: None, base_url: None, results });
    }

    match checkin_session(&shared.sql_ts, rt, sess) {
        Ok(next_baton) => PipelineOutcome::Ok(PipelineResp {
            baton: Some(next_baton),
            base_url: None,
            results,
        }),
        Err(err) => PipelineOutcome::TooManySessions(err),
    }
}

async fn run_stream_req(
    shared: &Shared,
    sess: &mut BatonSession,
    req: StreamReq,
    closed: &mut bool,
) -> StreamResult {
    match req {
        StreamReq::Execute { stmt } => match exec_stmt(shared, sess, stmt).await {
            Ok(result) => StreamResult::Ok {
                response: StreamResp::Execute { result },
            },
            Err(error) => StreamResult::Error { error },
        },
        StreamReq::Batch { batch } => StreamResult::Ok {
            response: StreamResp::Batch {
                result: exec_batch(shared, sess, batch).await,
            },
        },
        StreamReq::Sequence { sql, sql_id } => {
            match exec_sequence(shared, sess, sql, sql_id).await {
                Ok(()) => StreamResult::Ok {
                    response: StreamResp::Sequence,
                },
                Err(error) => StreamResult::Error { error },
            }
        }
        StreamReq::Describe { sql, sql_id } => match exec_describe(shared, sess, sql, sql_id) {
            Ok(result) => StreamResult::Ok {
                response: StreamResp::Describe { result },
            },
            Err(error) => StreamResult::Error { error },
        },
        StreamReq::StoreSql { sql_id, sql } => {
            if !sess.stored_sqls.contains_key(&sql_id) && sess.stored_sqls.len() >= MAX_STORED_SQL {
                return StreamResult::Error {
                    error: hrana_err("SQL_STORE_LIMIT", "stored SQL limit exceeded for stream"),
                };
            }
            sess.stored_sqls.insert(sql_id, sql);
            StreamResult::Ok {
                response: StreamResp::StoreSql,
            }
        }
        StreamReq::CloseSql { sql_id } => {
            sess.stored_sqls.remove(&sql_id);
            StreamResult::Ok {
                response: StreamResp::CloseSql,
            }
        }
        StreamReq::GetAutocommit => StreamResult::Ok {
            response: StreamResp::GetAutocommit {
                is_autocommit: sess.sql_sess.txn.is_none(),
            },
        },
        StreamReq::Close => {
            let flush_res =
                crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, &mut sess.sql_sess).await;
            rollback_session(&shared.sql_ts, &mut sess.sql_sess);
            *closed = true;
            match flush_res {
                Ok(()) => StreamResult::Ok { response: StreamResp::Close },
                Err(e) => StreamResult::Error { error: sql_error_to_hrana(&e) },
            }
        }
    }
}

async fn exec_stmt(
    shared: &Shared,
    sess: &mut BatonSession,
    stmt: StmtReq,
) -> Result<StmtResult, HranaError> {
    let started = Instant::now();
    let raw_sql = resolve_sql(&sess.stored_sqls, stmt.sql, stmt.sql_id)?;
    if let Some(cmd) = parse_attach_detach(&raw_sql) {
        match cmd {
            AttachCmd::Attach { target, alias } => {
                sess.attached_dbs.insert(alias, derive_attach_ns(&target));
            }
            AttachCmd::Detach { alias } => {
                sess.attached_dbs.remove(&alias);
            }
        }
        return Ok(outcome_to_stmt_result(
            exec::ExecOutcome::Ok,
            false,
            sess.sql_sess.last_insert_id,
            sess.sql_sess.last_insert_id,
            false,
            started.elapsed().as_secs_f64() * 1000.0,
        ));
    }
    let args: Vec<Value> = stmt.args.iter().map(hrana_to_value).collect();
    let named: Vec<(String, Value)> = stmt
        .named_args
        .iter()
        .map(|n| (n.name.clone(), hrana_to_value(&n.value)))
        .collect();
    let (is_insert, prev_last_id, outcome) = if args.is_empty()
        && named.is_empty()
        && sess.db_ns.is_none()
        && sess.attached_dbs.is_empty()
    {
        let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), &raw_sql)
            .map_err(|e| sql_error_to_hrana(&e))?;
        let is_insert = matches!(*cached.stmt, Statement::Insert { .. });
        let prev_last_id = sess.sql_sess.last_insert_id;
        let outcome = exec::execute_ref(shared, &mut sess.sql_sess, &cached.stmt)
            .await
            .map_err(|e| sql_error_to_hrana(&e))?;
        (is_insert, prev_last_id, outcome)
    } else {
        let plain_qmark = sess.attached_dbs.is_empty()
            && named.is_empty()
            && !raw_sql
                .as_bytes()
                .iter()
                .any(|b| matches!(b, b'$' | b':' | b'@' | b'\'' | b'"'))
            && !raw_sql
                .as_bytes()
                .windows(2)
                .any(|w| w[0] == b'?' && w[1].is_ascii_digit());
        let mut parsed = if plain_qmark {
            ast_cache::parse_and_bind(crate::state::sql_ast_cache(shared), &raw_sql, &args)
                .map_err(|e| sql_error_to_hrana(&e))?
        } else {
            let sql_attached = if sess.attached_dbs.is_empty() {
                std::borrow::Cow::Borrowed(raw_sql.as_str())
            } else {
                std::borrow::Cow::Owned(rewrite_attached_sql(&raw_sql, &sess.attached_dbs))
            };
            let (rewritten, bound) = rewrite_params(&sql_attached, &args, &named)
                .map_err(|m| hrana_err("SQL_INPUT_ERROR", &m))?;
            ast_cache::parse_and_bind(crate::state::sql_ast_cache(shared), &rewritten, &bound)
                .map_err(|e| sql_error_to_hrana(&e))?
        };
        if let Some(ref ns) = sess.db_ns {
            rewrite_stmt_for_namespace(&mut parsed, ns, &sess.attached_dbs);
        }
        let is_insert = matches!(parsed, Statement::Insert { .. });
        let prev_last_id = sess.sql_sess.last_insert_id;
        let mut outcome = exec::execute_ref(shared, &mut sess.sql_sess, &parsed)
            .await
            .map_err(|e| sql_error_to_hrana(&e))?;
        if let Some(ref ns) = sess.db_ns {
            if raw_sql.as_bytes().windows(6).any(|w| w.eq_ignore_ascii_case(b"sqlite")) {
                filter_namespace_outcome(&parsed, ns, &mut outcome);
            }
        }
        (is_insert, prev_last_id, outcome)
    };
    Ok(outcome_to_stmt_result(
        outcome,
        is_insert,
        prev_last_id,
        sess.sql_sess.last_insert_id,
        stmt.want_rows.unwrap_or(true),
        started.elapsed().as_secs_f64() * 1000.0,
    ))
}

async fn exec_batch(shared: &Shared, sess: &mut BatonSession, batch: BatchReq) -> BatchResult {
    let mut step_results: Vec<Option<StmtResult>> = Vec::with_capacity(batch.steps.len());
    let mut step_errors: Vec<Option<HranaError>> = Vec::with_capacity(batch.steps.len());
    for step in batch.steps {
        let should_run = step.condition.as_ref().is_none_or(|cond| {
            eval_batch_cond(
                cond,
                &step_results,
                &step_errors,
                sess.sql_sess.txn.is_none(),
            )
        });
        if !should_run {
            step_results.push(None);
            step_errors.push(None);
            continue;
        }
        match exec_stmt(shared, sess, step.stmt).await {
            Ok(res) => {
                step_results.push(Some(res));
                step_errors.push(None);
            }
            Err(err) => {
                step_results.push(None);
                step_errors.push(Some(err));
            }
        }
    }
    BatchResult {
        step_results,
        step_errors,
    }
}

/// Evaluate one Hrana `BatchCond` predicate over prior step outcomes and
/// current autocommit status (pure function).
pub fn eval_batch_cond(
    cond: &BatchCond,
    step_results: &[Option<StmtResult>],
    step_errors: &[Option<HranaError>],
    is_autocommit: bool,
) -> bool {
    match cond {
        BatchCond::Ok { step } => step_results
            .get(*step as usize)
            .is_some_and(Option::is_some),
        BatchCond::Error { step } => step_errors.get(*step as usize).is_some_and(Option::is_some),
        BatchCond::Not { cond } => !eval_batch_cond(cond, step_results, step_errors, is_autocommit),
        BatchCond::And { conds } => conds
            .iter()
            .all(|c| eval_batch_cond(c, step_results, step_errors, is_autocommit)),
        BatchCond::Or { conds } => conds
            .iter()
            .any(|c| eval_batch_cond(c, step_results, step_errors, is_autocommit)),
        BatchCond::IsAutocommit => is_autocommit,
    }
}

async fn exec_sequence(
    shared: &Shared,
    sess: &mut BatonSession,
    sql: Option<String>,
    sql_id: Option<i32>,
) -> Result<(), HranaError> {
    let raw_sql = resolve_sql(&sess.stored_sqls, sql, sql_id)?;
    for part in split_sql_sequence(&raw_sql) {
        if let Some(cmd) = parse_attach_detach(&part) {
            match cmd {
                AttachCmd::Attach { target, alias } => {
                    sess.attached_dbs.insert(alias, derive_attach_ns(&target));
                }
                AttachCmd::Detach { alias } => {
                    sess.attached_dbs.remove(&alias);
                }
            }
            continue;
        }
        let part_att = rewrite_attached_sql(&part, &sess.attached_dbs);
        let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), &part_att)
            .map_err(|e| sql_error_to_hrana(&e))?;
        let mut parsed = (*cached.stmt).clone();
        if let Some(ref ns) = sess.db_ns {
            rewrite_stmt_for_namespace(&mut parsed, ns, &sess.attached_dbs);
        }
        exec::execute(shared, &mut sess.sql_sess, parsed)
            .await
            .map_err(|e| sql_error_to_hrana(&e))?;
    }
    Ok(())
}

fn exec_describe(
    shared: &Shared,
    sess: &BatonSession,
    sql: Option<String>,
    sql_id: Option<i32>,
) -> Result<DescribeResult, HranaError> {
    let raw_sql = resolve_sql(&sess.stored_sqls, sql, sql_id)?;
    let param_names = scan_param_names(&raw_sql);
    let pos_count = param_names.iter().filter(|n| n.is_none()).count();
    let dummy_args = vec![Value::Null; pos_count];
    let dummy_named: Vec<(String, Value)> = param_names
        .iter()
        .filter_map(|n| n.as_ref().map(|k| (k.clone(), Value::Null)))
        .collect();
    let (rewritten, _) = rewrite_params(&raw_sql, &dummy_args, &dummy_named)
        .map_err(|m| hrana_err("SQL_INPUT_ERROR", &m))?;
    let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), &rewritten)
        .map_err(|e| sql_error_to_hrana(&e))?;
    Ok(DescribeResult {
        params: param_names
            .into_iter()
            .map(|name| DescribeParam { name })
            .collect(),
        cols: Vec::new(),
        is_explain: matches!(
            cached.stmt.as_ref(),
            Statement::Explain(_) | Statement::ExplainQueryPlan(_)
        ),
        is_readonly: is_readonly_stmt(&cached.stmt),
    })
}

fn resolve_sql(
    stored: &HashMap<i32, String>,
    sql: Option<String>,
    sql_id: Option<i32>,
) -> Result<String, HranaError> {
    match (sql, sql_id) {
        (Some(s), None) => Ok(s),
        (None, Some(id)) => stored
            .get(&id)
            .cloned()
            .ok_or_else(|| hrana_err("SQL_INPUT_ERROR", &format!("unknown sql_id {id}"))),
        _ => Err(hrana_err(
            "SQL_INPUT_ERROR",
            "exactly one of 'sql' or 'sql_id' must be provided",
        )),
    }
}

fn is_readonly_stmt(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Select(_)
            | Statement::SelectCompound(_)
            | Statement::Explain(_)
            | Statement::ExplainQueryPlan(_)
            | Statement::ShowTables
            | Statement::ShowColumns(_)
            | Statement::ShowFullColumns(_)
            | Statement::ShowIndexes(_)
            | Statement::ShowCreateTable(_)
            | Statement::ShowDatabases
            | Statement::ShowVariables { .. }
            | Statement::ShowStatus { .. }
            | Statement::Pragma { is_set: false, .. }
    )
}

/// Per-stream cached namespaced SQL AST avoiding DashMap + namespace rewrites (`17-5`).
pub struct StreamStmtCache {
    pub raw_sql: String,
    pub db_ns: Option<String>,
    pub stmt: Statement,
}

/// Execute a pipeline directly against a stream-pinned [`BatonSession`] (zero DashMap
/// checkout/checkin, zero `getrandom` baton rotation, `17-5`).
pub async fn run_pipeline_pinned(
    shared: &Shared,
    sess: &mut BatonSession,
    req: PipelineReq,
    stmt_cache: &mut Option<StreamStmtCache>,
) -> (bool, Vec<StreamResult>) {
    let mut closed = false;
    let mut results = Vec::with_capacity(req.requests.len());
    sess.sql_sess.defer_elr_sync = should_defer_elr(&req.requests);
    for item in req.requests {
        if closed {
            results.push(StreamResult::Error { error: hrana_err("STREAM_CLOSED", "stream has already been closed") });
            continue;
        }
        let res = match item {
            StreamReq::Execute { stmt } => match exec_stmt_cached(shared, sess, stmt, stmt_cache).await {
                Ok(result) => StreamResult::Ok { response: StreamResp::Execute { result } },
                Err(error) => StreamResult::Error { error },
            },
            other => { *stmt_cache = None; run_stream_req(shared, sess, other, &mut closed).await }
        };
        results.push(res);
    }
    finish_pipeline_elr(shared, &mut sess.sql_sess, &mut results).await;
    if closed { rollback_session(&shared.sql_ts, &mut sess.sql_sess); }
    (closed, results)
}

fn should_defer_elr(reqs: &[StreamReq]) -> bool {
    reqs.len() > 1 || matches!(reqs.first(), Some(StreamReq::Batch { .. } | StreamReq::Sequence { .. }))
}

async fn finish_pipeline_elr(shared: &Shared, sess: &mut exec::SqlSession, results: &mut [StreamResult]) {
    sess.defer_elr_sync = false;
    if let Err(e) = crate::sql::tx::pipeline_elr::flush_deferred_elr(shared, sess).await {
        let err = sql_error_to_hrana(&e);
        for r in results.iter_mut() {
            if matches!(r, StreamResult::Ok { .. }) {
                *r = StreamResult::Error { error: err.clone() };
            }
        }
    }
}

async fn exec_stmt_cached(
    shared: &Shared,
    sess: &mut BatonSession,
    stmt: StmtReq,
    stmt_cache: &mut Option<StreamStmtCache>,
) -> Result<StmtResult, HranaError> {
    if stmt.named_args.is_empty() && sess.attached_dbs.is_empty() && stmt.sql_id.is_none() {
        if let Some(ref raw_sql) = stmt.sql {
            let plain_qmark = !raw_sql
                .as_bytes()
                .iter()
                .any(|b| matches!(b, b'$' | b':' | b'@' | b'\'' | b'"'))
                && !raw_sql
                    .as_bytes()
                    .windows(2)
                    .any(|w| w[0] == b'?' && w[1].is_ascii_digit());
            if plain_qmark
                && !raw_sql.as_bytes().windows(6).any(|w| {
                    w.eq_ignore_ascii_case(b"attach")
                        || w.eq_ignore_ascii_case(b"detach")
                        || w.eq_ignore_ascii_case(b"sqlite")
                })
            {
                let hit = stmt_cache
                    .as_ref()
                    .is_some_and(|c| c.raw_sql == *raw_sql && c.db_ns == sess.db_ns);
                if !hit {
                    let cached = ast_cache::get_or_parse(
                        crate::state::sql_ast_cache(shared),
                        raw_sql,
                    )
                    .map_err(|e| sql_error_to_hrana(&e))?;
                    let cacheable = matches!(
                        cached.stmt.as_ref(),
                        Statement::Select(_)
                            | Statement::Insert { .. }
                            | Statement::Update { .. }
                            | Statement::Delete { .. }
                            | Statement::Begin
                            | Statement::Commit
                            | Statement::Rollback
                    );
                    if !cacheable {
                        *stmt_cache = None;
                        return exec_stmt(shared, sess, stmt).await;
                    }
                    let mut parsed = (*cached.stmt).clone();
                    if let Some(ref ns) = sess.db_ns {
                        rewrite_stmt_for_namespace(&mut parsed, ns, &sess.attached_dbs);
                    }
                    *stmt_cache = Some(StreamStmtCache {
                        raw_sql: raw_sql.clone(),
                        db_ns: sess.db_ns.clone(),
                        stmt: parsed,
                    });
                }
                let Some(cached_entry) = stmt_cache.as_ref() else {
                    return Err(hrana_err("INTERNAL", "statement cache missing"));
                };
                let template = &cached_entry.stmt;
                let prev_last_id = sess.sql_sess.last_insert_id;
                let is_insert = matches!(template, Statement::Insert { .. });
                let outcome = if stmt.args.is_empty() {
                    exec::execute_ref(shared, &mut sess.sql_sess, template)
                        .await
                        .map_err(|e| sql_error_to_hrana(&e))?
                } else {
                    let args: Vec<Value> = stmt.args.iter().map(hrana_to_value).collect();
                    if let Some(fast_out) = crate::sql::exec::param_fast::try_execute_param_fast(
                        shared,
                        &mut sess.sql_sess,
                        template,
                        &args,
                    )
                    .await
                    .map_err(|e| sql_error_to_hrana(&e))?
                    {
                        fast_out
                    } else {
                        let mut bound_stmt = template.clone();
                        crate::sql::parse::bind_placeholders(&mut bound_stmt, &args)
                            .map_err(|e| sql_error_to_hrana(&e))?;
                        exec::execute_ref(shared, &mut sess.sql_sess, &bound_stmt)
                            .await
                            .map_err(|e| sql_error_to_hrana(&e))?
                    }
                };
                return Ok(outcome_to_stmt_result(
                    outcome,
                    is_insert,
                    prev_last_id,
                    sess.sql_sess.last_insert_id,
                    stmt.want_rows.unwrap_or(true),
                    0.0,
                ));
            }
        }
    }
    *stmt_cache = None;
    exec_stmt(shared, sess, stmt).await
}
