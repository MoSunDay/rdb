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
    let checked_out = match checkout_session(&shared.sql_ts, rt, req.baton.as_deref(), peer_host) {
        Ok(s) => s,
        Err(err) => return PipelineOutcome::BadBaton(err),
    };
    let mut guard = InFlightGuard {
        oracle: &shared.sql_ts,
        session: Some(checked_out),
    };
    let mut closed = false;
    let mut results = Vec::with_capacity(req.requests.len());

    for item in req.requests {
        if closed {
            results.push(StreamResult::Error {
                error: hrana_err("STREAM_CLOSED", "stream has already been closed"),
            });
            continue;
        }
        let sess = guard.session.as_mut().expect("in-flight session present");
        let res = run_stream_req(shared, sess, item, &mut closed).await;
        results.push(res);
    }

    let mut sess = guard.session.take().expect("in-flight session present");
    if closed {
        rollback_session(&shared.sql_ts, &mut sess.sql_sess);
        return PipelineOutcome::Ok(PipelineResp {
            baton: None,
            base_url: None,
            results,
        });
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
            rollback_session(&shared.sql_ts, &mut sess.sql_sess);
            *closed = true;
            StreamResult::Ok {
                response: StreamResp::Close,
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
    let args: Vec<Value> = stmt.args.iter().map(hrana_to_value).collect();
    let named: Vec<(String, Value)> = stmt
        .named_args
        .iter()
        .map(|n| (n.name.clone(), hrana_to_value(&n.value)))
        .collect();
    let (rewritten, bound) =
        rewrite_params(&raw_sql, &args, &named).map_err(|m| hrana_err("SQL_INPUT_ERROR", &m))?;
    let parsed = ast_cache::parse_and_bind(crate::state::sql_ast_cache(shared), &rewritten, &bound)
        .map_err(|e| sql_error_to_hrana(&e))?;
    let is_insert = matches!(parsed, Statement::Insert { .. });
    let prev_last_id = sess.sql_sess.last_insert_id;
    let outcome = exec::execute(shared, &mut sess.sql_sess, parsed)
        .await
        .map_err(|e| sql_error_to_hrana(&e))?;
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
        let cached = ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), &part)
            .map_err(|e| sql_error_to_hrana(&e))?;
        let parsed = (*cached.stmt).clone();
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
