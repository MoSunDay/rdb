//! The 2PC coordinator: one function per distributed commit.
//!
//! Phase 1 asks every slot-owner to validate + stage its slice (the
//! coordinator's own slice goes through the SAME participant code, by
//! direct call instead of TCP). Any veto or transport failure aborts
//! everything staged so far -- the veto reason rides out to the
//! client as the matching SQL error (`conflict:` -> 1213,
//! `dup:` -> 1062, unreachable participant -> 1213, a retriable
//! write conflict from the client's point of view).
//!
//! Phase 2 first writes the decision to the LOCAL outcome record
//! (`sql2pc_out/<txn_id>`, fsync) -- only then does any participant
//! learn it. A participant that misses the Decide recovers it from
//! the coordinator's `/sql2pc/status`; a lost Ack is retried in the
//! background for a while (idempotent Decide), after which the
//! participant's own recovery sweep finishes the job.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::store::WriteBatch;

use super::client;
use super::participant;
use super::plan::CommitPlan;
use super::proto::{Req, Resp};
use super::server::sql_rpc_of;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::state::Shared;

/// How long the coordinator keeps retrying an unacked Decide in the
/// background (the participant's recovery covers anything longer).
const ACK_RETRY_SECS: u64 = 60;


/// Run one distributed commit to completion.
pub async fn run(shared: &Shared, plan: &CommitPlan) -> SqlResult<()> {
    let mut voted: Vec<String> = Vec::new();
    let mut veto: Option<SqlError> = None;
    let mut veto_ts: Option<u64> = None;
    let futs: Vec<_> = plan
        .participants
        .iter()
        .enumerate()
        .map(|(idx, (addr, pp))| async move {
            (idx, addr.clone(), prepare_one(shared, plan, addr, pp).await)
        })
        .collect();
    let mut outcomes = super::pushdown::run_bounded_fanout(
        futs,
        super::pushdown::DIST_FANOUT_MAX_CONCURRENCY,
    )
    .await;
    outcomes.sort_by_key(|(idx, _, _)| *idx);
    for (_, addr, res) in outcomes {
        match res {
            Ok(()) => voted.push(addr),
            Err(e) => {
                // A veto must not short-circuit the prepare round: a
                // sibling participant may hold ANOTHER unobserved commit
                // with a higher ts. Aborting early folds only the first
                // vetoed row's ts, so the client's retry pins a snapshot
                // that still predates the sibling commits and silently
                // computes from stale versions.
                veto_ts = fold_ts(veto_ts, &e);
                if veto.is_none() {
                    veto = Some(e);
                }
            }
        }
    }
    match veto {
        Some(e) => {
            // A `conflict:` veto proves a commit this coordinator had not
            // observed (its read point chose every slice's `read_ts`).
            // Fold the highest reported ts into the read point so the
            // client's retry pins a snapshot above EVERY row committed
            // since its BEGIN instead of re-pinning the same lagging view
            // and vetoing forever.
            if let Some(n) = veto_ts {
                shared.sql_ts.advance_to(n);
            }
            // Decide abort on everyone that already staged, self first.
            // A failed abort broadcast is covered by the participants'
            // lease expiry; the veto error is what the client sees.
            decide_all(shared, plan, false, &voted).await.ok();
            Err(e)
        }
        None => decide_all(shared, plan, true, &voted).await,
    }
}

/// Running max over every vetoed participant's reported commit ts
/// (`None` stays `None` when no veto carried a parseable ts).
fn fold_ts(acc: Option<u64>, e: &SqlError) -> Option<u64> {
    match (acc, participant::conflict_ts(&e.msg)) {
        (Some(a), Some(n)) => Some(a.max(n)),
        (None, Some(n)) => Some(n),
        (a, None) => a,
    }
}

/// Phase 1 for one participant: `Ok` = voted yes and staged.
async fn prepare_one(
    shared: &Shared,
    plan: &CommitPlan,
    addr: &str,
    pp: &super::plan::ParticipantPlan,
) -> Result<(), SqlError> {
    if addr == shared.conf.bind {
        let _elr_scope = participant::enter_elr_scope(&shared.store);
        let stripes = crate::sql::tx::commit_latch::stripes_for_2pc_entries(&pp.entries);
        let dir = crate::sql::columnar::writer::columnar_dir(&shared.conf);
        let (vote, staged) = {
            let _write_guard = crate::sql::tx::commit_latch::acquire_stripes(
                shared.sql_ts.commit_latches(),
                &stripes,
            )
            .await;
            participant::vote_elr_stage(
                &shared.store,
                &shared.raft,
                &dir,
                &plan.txn_id,
                &plan.coordinator_http,
                plan.commit_ts,
                plan.read_ts,
                &pp.entries,
                &pp.segments,
            )
            .map_err(|e| spill("prepare self", e))?
        };
        return match vote {
            participant::Vote::Yes => {
                participant::await_staged(Arc::clone(&shared.store), staged)
                    .await
                    .map_err(|e| spill("prepare self fsync", e))
            }
            participant::Vote::No(reason) => Err(map_veto(reason)),
        };
    }
    let sql_rpc = sql_rpc_of(shared, addr)
        .ok_or_else(|| unreachable_peer(addr, "no sql_rpc registration".to_string()))?;
    let req = Req::Prepare {
        txn_id: plan.txn_id.clone(),
        coordinator: plan.coordinator_http.clone(),
        commit_ts: plan.commit_ts,
        read_ts: plan.read_ts,
        entries: pp.entries.clone(),
    };
    match client::request_authed(&sql_rpc, &shared.conf.raft_token, &req).await {
        Ok(Resp::Vote { yes: true, .. }) => Ok(()),
        Ok(Resp::Vote { yes: false, reason }) => Err(map_veto(reason)),
        Ok(other) => Err(unreachable_peer(
            addr,
            format!("unexpected reply {other:?}"),
        )),
        Err(e) => Err(unreachable_peer(addr, e)),
    }
}

/// Phase 2: durable outcome first, then Decide to every participant
/// (`voted` = phase-1 survivors; on abort a participant that never
/// voted simply has no marker and no-ops). Unacked remote Decides get
/// a bounded background retry. A commit outcome that cannot be
/// persisted FAILS the commit (WriteConflict, nothing decided
/// anywhere, best-effort abort broadcast): no Decide ever leaves a
/// node that cannot remember its decision.
async fn decide_all(
    shared: &Shared,
    plan: &CommitPlan,
    commit: bool,
    voted: &[String],
) -> SqlResult<()> {
    let index_ops: BTreeMap<String, Vec<_>> = plan
        .participants
        .iter()
        .map(|(addr, pp)| (addr.clone(), pp.index_ops.clone()))
        .collect();
    let self_voted = voted.iter().any(|a| a == &shared.conf.bind);
    if self_voted {
        let _elr_scope = participant::enter_elr_scope(&shared.store);
        // Atomic combined batch: persists full coordinator `sql2pc_out/<txn_id>` AND
        // flips/clears the coordinator's own prepared slice in ONE `fdatasync` BEFORE
        // any remote `Decide` leaves this node (`21-1`, strictly preserving `RPO=0`).
        let own_ops = plan
            .participants
            .get(&shared.conf.bind)
            .map(|pp| pp.index_ops.clone())
            .unwrap_or_default();
        let marker = participant::read_marker(&shared.store, &plan.txn_id);
        let stripes = crate::sql::tx::commit_latch::stripes_for_2pc_decide(
            marker.as_ref(),
            &own_ops,
            &plan.txn_id,
        );
        let staged_res = {
            let _write_guard = crate::sql::tx::commit_latch::acquire_stripes(
                shared.sql_ts.commit_latches(),
                &stripes,
            )
            .await;
            participant::decide_coordinator_elr_stage(
                &shared.store,
                &plan.txn_id,
                &shared.conf.bind,
                commit,
                &own_ops,
                index_ops,
            )
        };
        let dur_res = match staged_res {
            Ok((post, staged)) => {
                match participant::await_staged(Arc::clone(&shared.store), staged).await
                {
                    Ok(()) => {
                        let dir = crate::sql::columnar::writer::columnar_dir(&shared.conf);
                        let registry = crate::sql::columnar::registry_of(shared);
                        participant::apply_decide_post(&dir, &registry, post);
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let remotes: Vec<String> = voted
            .iter()
            .filter(|a| *a != &shared.conf.bind)
            .cloned()
            .collect();
        if let Err(e) = dur_res {
            if commit {
                eprintln!(
                    "sql2pc: combined outcome/local decide failed for {}: {e}; aborting",
                    plan.txn_id
                );
                let _ = broadcast_decides(shared, plan, false, &remotes).await;
                return Err(SqlError::new(
                    ErrorCode::WriteConflict,
                    format!("sql2pc: outcome persist failed: {e}"),
                ));
            }
            eprintln!("sql2pc: abort outcome write failed for {}: {e}", plan.txn_id);
        }
        return broadcast_decides(shared, plan, commit, &remotes).await;
    }
    let record = participant::coordinator_outcome(commit, plan.commit_ts, index_ops);
    let payload = serde_json::to_vec(&record).map_err(|e| {
        SqlError::new(
            ErrorCode::WriteConflict,
            format!("sql2pc: encode outcome {}: {e}", plan.txn_id),
        )
    })?;
    let mut batch = WriteBatch::default();
    batch.put(participant::outcome_key(&plan.txn_id), payload);
    // fsync BEFORE any Decide leaves this node: once a participant can
    // see a commit decision, every future status query must too.
    if let Err(e) = participant::persist_batch_elr(Arc::clone(&shared.store), batch).await {
        if commit {
            eprintln!(
                "sql2pc: outcome write failed for {}: {e}; aborting, no Decide sent",
                plan.txn_id
            );
            let _ = broadcast_decides(shared, plan, false, voted).await;
            return Err(SqlError::new(
                ErrorCode::WriteConflict,
                format!("sql2pc: outcome persist failed: {e}"),
            ));
        }
        eprintln!("sql2pc: abort outcome write failed for {}: {e}", plan.txn_id);
    }
    broadcast_decides(shared, plan, commit, voted).await
}

/// Decide fan-out only (no outcome persistence): the local slice
/// first, then every remote participant; unacked remote Decides get a
/// bounded background retry. Split from [`decide_all`] so the
/// persist-failure fallback can broadcast an abort without re-entering
/// the persist gate.
async fn broadcast_decides(
    shared: &Shared,
    plan: &CommitPlan,
    commit: bool,
    voted: &[String],
) -> SqlResult<()> {
    let futs: Vec<_> = voted
        .iter()
        .map(|addr| async move {
            let ops_for_addr = plan
                .participants
                .get(addr)
                .map(|pp| pp.index_ops.clone())
                .unwrap_or_default();
            if addr == &shared.conf.bind {
                let marker = participant::read_marker(&shared.store, &plan.txn_id);
                let stripes = crate::sql::tx::commit_latch::stripes_for_2pc_decide(
                    marker.as_ref(),
                    &ops_for_addr,
                    &plan.txn_id,
                );
                let staged_res = {
                    let _write_guard = crate::sql::tx::commit_latch::acquire_stripes(
                        shared.sql_ts.commit_latches(),
                        &stripes,
                    )
                    .await;
                    participant::decide_elr_stage(
                        &shared.store,
                        &plan.txn_id,
                        &shared.conf.bind,
                        commit,
                        &ops_for_addr,
                    )
                };
                return match staged_res {
                    Ok((post, staged)) => {
                        if let Err(e) =
                            participant::await_staged(Arc::clone(&shared.store), staged).await
                        {
                            eprintln!("sql2pc: local decide fsync failed for {}: {e}", plan.txn_id);
                            return commit.then(|| {
                                SqlError::new(
                                    ErrorCode::Unknown,
                                    format!("sql2pc local decide fsync failed: {e}"),
                                )
                            });
                        }
                        let dir = crate::sql::columnar::writer::columnar_dir(&shared.conf);
                        let registry = crate::sql::columnar::registry_of(shared);
                        participant::apply_decide_post(&dir, &registry, post);
                        None
                    }
                    Err(e) => {
                        eprintln!("sql2pc: local decide failed for {}: {e}", plan.txn_id);
                        commit.then(|| {
                            SqlError::new(
                                ErrorCode::Unknown,
                                format!("sql2pc local decide failed: {e}"),
                            )
                        })
                    }
                };
            }
            let Some(sql_rpc) = sql_rpc_of(shared, addr) else {
                eprintln!("sql2pc: {} lost sql_rpc registration mid-txn", addr);
                return None;
            };
            let req = Req::Decide {
                txn_id: plan.txn_id.clone(),
                commit,
                watermark: plan.watermark,
                index_ops: ops_for_addr,
            };
            let token = shared.conf.raft_token.clone();
            match client::request_authed(&sql_rpc, &token, &req).await {
                Ok(Resp::Ack) => {}
                Ok(other) => {
                    retry_decide(sql_rpc, token, req, format!("unexpected reply {other:?}"))
                }
                Err(e) => retry_decide(sql_rpc, token, req, e),
            }
            None
        })
        .collect();
    if let Some(e) = super::pushdown::run_bounded_fanout(
        futs,
        super::pushdown::DIST_FANOUT_MAX_CONCURRENCY,
    )
    .await
    .into_iter()
    .flatten()
    .next()
    {
        return Err(e);
    }
    Ok(())
}

/// Background retry of an unacked Decide (idempotent): once per second
/// for ACK_RETRY_SECS, then the participant's recovery sweep owns it.
fn retry_decide(sql_rpc: String, token: String, req: Req, why: String) {
    eprintln!("sql2pc: decide unacked ({why}); retrying in background");
    tokio::spawn(async move {
        for _ in 0..ACK_RETRY_SECS {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            match client::request_authed(&sql_rpc, &token, &req).await {
                Ok(Resp::Ack) => return,
                Ok(other) => eprintln!("sql2pc: decide retry unexpected: {other:?}"),
                Err(e) => eprintln!("sql2pc: decide retry failed: {e}"),
            }
        }
    });
}

/// Veto/transport reason -> client error. Unknown prefixes (e.g. a
/// participant's internal `error:` spill) surface as WriteConflict
/// too: the txn definitively did not commit, and the client may retry.
pub fn map_veto(reason: String) -> SqlError {
    if reason.starts_with("dup:") {
        SqlError::new(ErrorCode::DupEntry, reason)
    } else {
        SqlError::new(ErrorCode::WriteConflict, reason)
    }
}

fn unreachable_peer(addr: &str, why: String) -> SqlError {
    SqlError::new(
        ErrorCode::WriteConflict,
        format!("2pc participant {addr} unreachable: {why}"),
    )
}

fn spill(stage: &str, why: String) -> SqlError {
    SqlError::new(
        ErrorCode::WriteConflict,
        format!("2pc {stage} failed: {why}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict(at: u64, after: u64) -> SqlError {
        SqlError::new(
            ErrorCode::WriteConflict,
            format!(
                "conflict: write-write conflict on row committed at ts {at} after read ts {after}"
            ),
        )
    }

    #[test]
    fn fold_ts_keeps_the_highest_reported_commit_ts() {
        // The first veto surfaced ts 8396843 but a sibling participant
        // held 8396844: the retry's snapshot must clear BOTH, so the
        // fold is a running max over every veto in the prepare round.
        let acc = fold_ts(None, &conflict(8396843, 4202537));
        let acc = fold_ts(acc, &conflict(8396844, 4202537));
        assert_eq!(acc, Some(8396844));
        // Order independent.
        let acc = fold_ts(None, &conflict(8396844, 4202537));
        let acc = fold_ts(acc, &conflict(8396843, 4202537));
        assert_eq!(acc, Some(8396844));
    }

    #[test]
    fn fold_ts_ignores_non_conflict_vetoes_and_preserves_acc() {
        let other = SqlError::new(ErrorCode::Unknown, "no such table: items".to_string());
        assert_eq!(fold_ts(None, &other), None);
        // A non-conflict veto in the middle must not drop the ts the
        // earlier conflict veto already reported.
        let acc = fold_ts(None, &conflict(8396843, 4202537));
        assert_eq!(fold_ts(acc, &other), Some(8396843));
    }
}
