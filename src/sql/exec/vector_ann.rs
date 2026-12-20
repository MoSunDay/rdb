//! ANN probe for the D11 KNN shape over a SPANN-style vector index
//! (02 doc §4.3): coarse nprobe partitions ranked by SQ8 codes, then
//! the surviving pks are re-read as visible rows (`visible_row_at_pk`
//! adjudicates MVCC, prepared versions and tombstones) and handed to
//! the normal pipeline -- the exact DISTANCE sort then runs over the
//! candidates, so output ordering/semantics stay the executor's.
//!
//! The result is APPROXIMATE: a stale snapshot may miss rows whose
//! vector moved partitions after the snapshot (documented deviation,
//! same magnitude as ANN's inherent approximation). Everything the
//! probe declines (no index, metric mismatch, another metric spelling,
//! joins, non-constant query) falls back to the exact scan unchanged.

use crate::sql::exec::func::Metric as ExecMetric;
use crate::sql::exec::scan::{self, Source};
use crate::sql::exec::vector_knn;
use crate::sql::index::vector::{self, Metric};
use crate::sql::index::vector_build::{self, to_domain};
use crate::sql::parse::ast::{Query, TableRef};
use crate::sql::storage::catalog;
use crate::state::Shared;

/// Candidate multiplier over the requested window (02 doc §4.3: the
/// shortlist is max(4k, k+16) SQ8-ranked rows before the exact pass).
const SHORTLIST: usize = 4;
/// Hard ceiling on ANN candidate shortlist allocation (prevents OOM on
/// `LIMIT 1000000000`).
const MAX_ANN_SHORTLIST: usize = 100_000;

pub(crate) fn ann_source(shared: &Shared, q: &Query, read_ts: u64, in_txn: bool) -> Option<Source> {
    // Decline ANN when:
    // - inside an explicit transaction (staged uncommitted writes live in
    //   session memory, absent from on-disk posting lists);
    // - a WHERE filter is present (coarse top-k might be filtered out);
    // - cluster routing is active (rows live across remote slot owners,
    //   while ANN only reads local store postings).
    if in_txn || q.filter.is_some() || crate::sql::dist::routing(shared).is_some() {
        return None;
    }
    let shape = vector_knn::match_knn(q)?;
    // The probe reuses the exact path's constant evaluation: query and
    // metric must be row-constant, and the column operand a bare
    // column of the single FROM table.
    let TableRef::Table { name, alias, .. } = &q.from else {
        return None;
    };
    let col = match shape.col {
        crate::sql::parse::ast::Expr::Col { name, .. } => name,
        _ => return None,
    };
    let schema = catalog::lookup(shared, name).ok().flatten()?;
    let col_pos = schema.column_index(col)?;
    let def = schema
        .indexes
        .iter()
        .find(|d| d.vector.is_some() && schema.column_index(&d.column) == Some(col_pos))?;
    let params = def.vector.as_ref()?;
    // metric literal must match the index's metric (another spelling
    // or another metric = coarse space mismatch -> exact scan)
    let scope = crate::sql::exec::scan::FromScope {
        sides: vec![scan::table_side(&schema, alias)],
    };
    let metric_expr = crate::sql::exec::expr::eval(shape.metric, &scope, &[]).ok()?;
    let exec_metric = crate::sql::exec::func::metric_arg(&metric_expr).ok()??;
    if exec_metric != to_exec(params.metric) {
        return None;
    }
    let query_val = crate::sql::exec::expr::eval(shape.query, &scope, &[]).ok()?;
    let query_vec = crate::sql::exec::func::vector_arg("distance", &query_val).ok()?;
    let loaded = vector_build::load(&shared.store, schema.id, col_pos as u32).ok()??;
    if loaded.params.metric != params.metric
        || loaded.centroids.is_empty()
        || loaded.params.dim as usize != query_vec.len()
    {
        return None;
    }
    let take = usize::try_from(crate::sql::parse::order_limit::limit_u64(shape.limit).ok()?)
        .unwrap_or(usize::MAX);
    let offset = usize::try_from(crate::sql::parse::order_limit::limit_u64(&q.offset).ok()?)
        .unwrap_or(usize::MAX);
    let window = offset.saturating_add(take).max(1);
    let cap = SHORTLIST
        .saturating_mul(window)
        .max(window.saturating_add(16))
        .min(MAX_ANN_SHORTLIST);

    // Coarse pass: rank partitions by L2 to the (domain-projected)
    // query, keep nprobe, SQ8-rank their entries.
    let domain_q = to_domain(&query_vec, params.metric);
    let dim = params.dim as usize;
    let mut cids: Vec<(usize, f64)> = loaded
        .centroids
        .iter()
        .enumerate()
        .map(|(i, c)| (i, crate::search::vecmath::l2(c, &domain_q)))
        .collect();
    cids.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut shortlist: Vec<(f64, Vec<u8>)> = Vec::with_capacity(cap.min(1024));
    for (cid, _) in cids.into_iter().take(loaded.params.nprobe.max(1) as usize) {
        let blob = crate::store::ops::get_physical(
            &shared.store,
            &vector::posting_key(schema.id, col_pos as u32, cid as u32),
        )
        .ok()
        .flatten()?;
        let entries = vector::decode_postings(&blob, dim)?;
        for e in entries {
            let score = crate::search::quant::l2_dequant(&loaded.cal, &e.sq8, &domain_q);
            push_bounded(&mut shortlist, cap, (score, e.pk));
        }
    }
    // Exact + visibility pass: rows_by_pks drops everything the
    // snapshot cannot see. Fewer candidates than requested is the
    // accepted approximate outcome (recall < 1).
    let pks: Vec<Vec<u8>> = shortlist.into_iter().map(|(_, pk)| pk).collect();
    let rows = scan::rows_by_pks(&shared.store, &schema, &pks, read_ts).ok()?;
    Some(Source { scope, rows })
}

fn to_exec(m: Metric) -> ExecMetric {
    match m {
        Metric::Cosine => ExecMetric::Cosine,
        Metric::Euclidean => ExecMetric::Euclidean,
        Metric::Dot => ExecMetric::Dot,
    }
}

/// Bounded top-k insert: keep the `cap` SMALLEST distances in ascending
/// order; ties drop the later pk.
fn push_bounded(heap: &mut Vec<(f64, Vec<u8>)>, cap: usize, item: (f64, Vec<u8>)) {
    if cap == 0 || item.0.is_nan() {
        return;
    }
    let cmp =
        |a: &(f64, Vec<u8>), b: &(f64, Vec<u8>)| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1));
    if heap.len() < cap {
        let idx = heap.partition_point(|x| cmp(x, &item) != std::cmp::Ordering::Greater);
        heap.insert(idx, item);
    } else if let Some(worst) = heap.last() {
        if cmp(&item, worst) == std::cmp::Ordering::Less {
            heap.pop();
            let idx = heap.partition_point(|x| cmp(x, &item) != std::cmp::Ordering::Greater);
            heap.insert(idx, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::push_bounded;

    #[test]
    fn push_bounded_keeps_smallest_distances() {
        let mut heap = Vec::new();
        for (dist, pk) in [
            (9.0, b"far".to_vec()),
            (1.5, b"mid".to_vec()),
            (0.2, b"near".to_vec()),
            (5.0, b"other".to_vec()),
            (0.8, b"close".to_vec()),
        ] {
            push_bounded(&mut heap, 3, (dist, pk));
        }
        let pks: Vec<&[u8]> = heap.iter().map(|(_, pk)| pk.as_slice()).collect();
        assert_eq!(pks, vec![b"near".as_slice(), b"close", b"mid"]);
    }
}
