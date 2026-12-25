//! Hash equi-join for INNER and LEFT joins (03-perf-study gap #4 + 07-1):
//! builds a hash table over the right side and probes with the left for both
//! plain `col = col` and general `expr(left_only) = expr(right_only)` predicates
//! (e.g. `ON old.id = CAST(json_extract(incoming.value, '$.id') AS TEXT)`),
//! turning O(L*R) nested loops into O(L + R) while preserving exact row order.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::Hasher;

use crate::sql::exec::expr::{eval, truthy, ColumnScope};
use crate::sql::exec::scan::{FromScope, Source};
use crate::sql::parse::ast::{BinOp, Expr, JoinKind};
use crate::sql::parse::error::SqlResult;
use crate::sql::storage::schema::Value;

enum EquiSide {
    Col(usize),
    Expr(Expr),
}

impl EquiSide {
    fn eval_row<'a>(
        &self,
        scope: &FromScope,
        row: &'a [Value],
    ) -> SqlResult<std::borrow::Cow<'a, Value>> {
        match self {
            EquiSide::Col(pos) => Ok(std::borrow::Cow::Borrowed(&row[*pos])),
            EquiSide::Expr(e) => Ok(std::borrow::Cow::Owned(eval(e, scope, row)?)),
        }
    }
}

struct EquiPair {
    left: EquiSide,
    right: EquiSide,
}

pub struct HashJoinPlan {
    pairs: Vec<EquiPair>,
    residual: Option<Expr>,
    scope: FromScope,
    right_outer: bool,
}

pub fn try_plan(
    l: &FromScope,
    r: &FromScope,
    on: Option<&Expr>,
    using: &[String],
    scope: FromScope,
    right_outer: bool,
) -> Option<HashJoinPlan> {
    let mut pairs = Vec::new();
    let mut residuals: Vec<Expr> = Vec::new();
    match on {
        Some(cond) => {
            for c in flatten_and(cond) {
                match equi_pair(&c, l, r) {
                    Some(p) => pairs.push(p),
                    None => residuals.push(c),
                }
            }
        }
        None => {
            for name in using {
                let left = l.resolve(None, name)?;
                let right = r.resolve(None, name)?;
                pairs.push(EquiPair {
                    left: EquiSide::Col(left),
                    right: EquiSide::Col(right),
                });
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    // Reject Decimal column pairs (scale-dependent equality stays on nested loop).
    for p in &pairs {
        if let EquiSide::Col(lp) = p.left {
            if matches!(
                l.type_at(lp),
                Some(crate::sql::storage::schema::SqlType::Decimal { .. })
            ) {
                return None;
            }
        }
        if let EquiSide::Col(rp) = p.right {
            if matches!(
                r.type_at(rp),
                Some(crate::sql::storage::schema::SqlType::Decimal { .. })
            ) {
                return None;
            }
        }
    }
    let residual = residuals.into_iter().reduce(|acc, e| Expr::BinaryOp {
        left: Box::new(acc),
        op: BinOp::And,
        right: Box::new(e),
    });
    Some(HashJoinPlan {
        pairs,
        residual,
        scope,
        right_outer,
    })
}

fn flatten_and(e: &Expr) -> Vec<Expr> {
    match e {
        Expr::BinaryOp {
            left,
            op: BinOp::And,
            right,
        } => {
            let mut out = flatten_and(left);
            out.extend(flatten_and(right));
            out
        }
        other => vec![other.clone()],
    }
}

fn equi_pair(e: &Expr, l: &FromScope, r: &FromScope) -> Option<EquiPair> {
    let Expr::BinaryOp {
        left,
        op: BinOp::Eq,
        right,
    } = e
    else {
        return None;
    };
    if let (Some(ls), Some(rs)) = (bind_side(left, l, r), bind_side(right, r, l)) {
        return Some(EquiPair {
            left: ls,
            right: rs,
        });
    }
    if let (Some(ls), Some(rs)) = (bind_side(right, l, r), bind_side(left, r, l)) {
        return Some(EquiPair {
            left: ls,
            right: rs,
        });
    }
    None
}

fn bind_side(e: &Expr, own: &FromScope, other: &FromScope) -> Option<EquiSide> {
    if let Expr::Col { table, name } = e {
        if let Some(pos) = resolve_one(own, (table.as_deref(), name.as_str())) {
            if table.is_some() || resolve_one(other, (None, name.as_str())).is_none() {
                return Some(EquiSide::Col(pos));
            }
        }
        return None;
    }
    let mut cols = Vec::new();
    if !collect_pure_cols(e, &mut cols) || cols.is_empty() {
        return None;
    }
    for (t, n) in cols {
        resolve_one(own, (t, n))?;
        if t.is_none() && resolve_one(other, (None, n)).is_some() {
            return None;
        }
    }
    Some(EquiSide::Expr(e.clone()))
}

fn collect_pure_cols<'a>(e: &'a Expr, out: &mut Vec<(Option<&'a str>, &'a str)>) -> bool {
    match e {
        Expr::Col { table, name } => {
            out.push((table.as_deref(), name.as_str()));
            true
        }
        Expr::Lit(_) => true,
        Expr::Cast { expr, .. } | Expr::Neg(expr) | Expr::Not(expr) => collect_pure_cols(expr, out),
        Expr::Func { args, .. } => args.iter().all(|a| collect_pure_cols(a, out)),
        Expr::BinaryOp { left, right, .. } => {
            collect_pure_cols(left, out) && collect_pure_cols(right, out)
        }
        _ => false,
    }
}

fn resolve_one(scope: &FromScope, (table, name): (Option<&str>, &str)) -> Option<usize> {
    let mut matched: Option<usize> = None;
    for side in &scope.sides {
        if let Some(t) = table {
            if !(side.qualifier.eq_ignore_ascii_case(t) || side.table.eq_ignore_ascii_case(t)) {
                continue;
            }
        }
        if let Some(pos) = side
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
        {
            if matched.is_some() {
                return None;
            }
            matched = Some(side.offset + pos);
        }
    }
    matched
}

fn key_bytes(v: &Value, out: &mut Vec<u8>) -> bool {
    match v {
        Value::Int(i) => {
            out.push(0x01);
            out.extend_from_slice(&i.to_be_bytes());
            true
        }
        Value::Double(d) => {
            out.push(0x02);
            let bits = if *d == 0.0 {
                0.0f64.to_bits()
            } else {
                d.to_bits()
            };
            out.extend_from_slice(&bits.to_be_bytes());
            true
        }
        Value::Bool(b) => {
            out.push(0x03);
            out.push(u8::from(*b));
            true
        }
        Value::Date(d) => {
            out.push(0x04);
            out.extend_from_slice(&d.to_be_bytes());
            true
        }
        Value::DateTime(us) => {
            out.push(0x05);
            out.extend_from_slice(&us.to_be_bytes());
            true
        }
        Value::Str(s) => {
            out.push(0x06);
            out.extend_from_slice(&(s.len() as u64).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
            true
        }
        Value::Bytes(b) => {
            out.push(0x07);
            out.extend_from_slice(&(b.len() as u64).to_be_bytes());
            out.extend_from_slice(b);
            true
        }
        Value::Vector(xs) => {
            out.push(0x08);
            out.extend_from_slice(&(xs.len() as u64).to_be_bytes());
            for &x in xs {
                let bits = if x == 0.0 {
                    0.0f32.to_bits()
                } else {
                    x.to_bits()
                };
                out.extend_from_slice(&bits.to_be_bytes());
            }
            true
        }
        _ => false,
    }
}

fn hash_cow_vals(vals: &[std::borrow::Cow<'_, Value>], buf: &mut Vec<u8>) -> Option<u64> {
    buf.clear();
    for v in vals {
        if !key_bytes(v.as_ref(), buf) {
            return None;
        }
    }
    let mut h = DefaultHasher::new();
    h.write(buf);
    Some(h.finish())
}

fn hash_owned_vals(vals: &[Value], buf: &mut Vec<u8>) -> Option<u64> {
    buf.clear();
    for v in vals {
        if !key_bytes(v, buf) {
            return None;
        }
    }
    let mut h = DefaultHasher::new();
    h.write(buf);
    Some(h.finish())
}

fn keys_equal(a: &[std::borrow::Cow<'_, Value>], b: &[Value]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| {
        matches!(
            crate::sql::exec::expr::cmp_values(x.as_ref(), y),
            Ok(std::cmp::Ordering::Equal)
        )
    })
}

pub fn execute(l: &Source, r: &Source, plan: &HashJoinPlan) -> SqlResult<Vec<Vec<Value>>> {
    let mut hash_buf = Vec::with_capacity(plan.pairs.len() * 16);
    // Fast single-Int-column INNER JOIN path (13-2): direct HashMap<i64, Vec<usize>>
    // skips Cow/key_bytes/SipHash/cmp_values and pre-sizes combined row Vec once.
    if !plan.right_outer && plan.pairs.len() == 1 {
        if let (EquiSide::Col(lp), EquiSide::Col(rp)) = (&plan.pairs[0].left, &plan.pairs[0].right) {
            let l_int = matches!(l.scope.type_at(*lp), Some(crate::sql::storage::schema::SqlType::Int));
            let r_int = matches!(r.scope.type_at(*rp), Some(crate::sql::storage::schema::SqlType::Int));
            if l_int && r_int {
                let mut map: HashMap<i64, Vec<usize>> = HashMap::with_capacity(r.rows.len());
                for (i, rr) in r.rows.iter().enumerate() {
                    if let Value::Int(k) = rr[*rp] {
                        map.entry(k).or_default().push(i);
                    }
                }
                let mut rows = Vec::with_capacity(l.rows.len());
                for lr in &l.rows {
                    let Value::Int(k) = lr[*lp] else { continue };
                    let Some(cands) = map.get(&k) else { continue };
                    for &ri in cands {
                        let rr = &r.rows[ri];
                        let mut combined = Vec::with_capacity(lr.len() + rr.len());
                        combined.extend_from_slice(lr);
                        combined.extend_from_slice(rr);
                        if let Some(f) = &plan.residual {
                            if !truthy(&eval(f, &plan.scope, &combined)?)? {
                                continue;
                            }
                        }
                        rows.push(combined);
                    }
                }
                return Ok(rows);
            }
        }
    }

    // T08: For INNER JOIN, adaptively build hash table on the smaller side
    // (`l.rows.len() < r.rows.len()`) while preserving exact `(li, ri)` order.
    if !plan.right_outer && l.rows.len() < r.rows.len() {
        let mut left_keys: Vec<Vec<Value>> = Vec::with_capacity(l.rows.len());
        let mut table: HashMap<u64, Vec<usize>> = HashMap::with_capacity(l.rows.len());
        for (li, lr) in l.rows.iter().enumerate() {
            let mut kv = Vec::with_capacity(plan.pairs.len());
            for p in &plan.pairs {
                kv.push(p.left.eval_row(&l.scope, lr)?.into_owned());
            }
            if let Some(h) = hash_owned_vals(&kv, &mut hash_buf) {
                table.entry(h).or_default().push(li);
            }
            left_keys.push(kv);
        }
        let mut matches: Vec<(usize, usize)> = Vec::with_capacity(l.rows.len());
        let mut rvals: Vec<std::borrow::Cow<'_, Value>> = Vec::with_capacity(plan.pairs.len());
        for (ri, rr) in r.rows.iter().enumerate() {
            rvals.clear();
            for p in &plan.pairs {
                rvals.push(p.right.eval_row(&r.scope, rr)?);
            }
            if let Some(h) = hash_cow_vals(&rvals, &mut hash_buf) {
                if let Some(cands) = table.get(&h) {
                    for &li in cands {
                        if keys_equal(&rvals, &left_keys[li]) {
                            matches.push((li, ri));
                        }
                    }
                }
            }
        }
        matches.sort_unstable();
        let mut rows = Vec::with_capacity(matches.len());
        for (li, ri) in matches {
            let mut combined = l.rows[li].clone();
            combined.extend_from_slice(&r.rows[ri]);
            if let Some(f) = &plan.residual {
                if !truthy(&eval(f, &plan.scope, &combined)?)? {
                    continue;
                }
            }
            rows.push(combined);
        }
        return Ok(rows);
    }

    let mut right_keys: Vec<Vec<Value>> = Vec::with_capacity(r.rows.len());
    let mut table: HashMap<u64, Vec<usize>> = HashMap::with_capacity(r.rows.len());
    for (i, rr) in r.rows.iter().enumerate() {
        let mut kv = Vec::with_capacity(plan.pairs.len());
        for p in &plan.pairs {
            kv.push(p.right.eval_row(&r.scope, rr)?.into_owned());
        }
        if let Some(h) = hash_owned_vals(&kv, &mut hash_buf) {
            table.entry(h).or_default().push(i);
        }
        right_keys.push(kv);
    }

    let right_width = r.scope.row_width();
    let mut rows = Vec::with_capacity(l.rows.len());
    let mut lvals: Vec<std::borrow::Cow<'_, Value>> = Vec::with_capacity(plan.pairs.len());
    for lr in &l.rows {
        lvals.clear();
        for p in &plan.pairs {
            lvals.push(p.left.eval_row(&l.scope, lr)?);
        }
        let mut matched = false;
        if let Some(h) = hash_cow_vals(&lvals, &mut hash_buf) {
            if let Some(cands) = table.get(&h) {
                for &i in cands {
                    if !keys_equal(&lvals, &right_keys[i]) {
                        continue;
                    }
                    let mut combined = lr.clone();
                    combined.extend_from_slice(&r.rows[i]);
                    if let Some(f) = &plan.residual {
                        if !truthy(&eval(f, &plan.scope, &combined)?)? {
                            continue;
                        }
                    }
                    rows.push(combined);
                    matched = true;
                }
            }
        }
        if plan.right_outer && !matched {
            let mut combined = lr.clone();
            combined.extend(std::iter::repeat_n(Value::Null, right_width));
            rows.push(combined);
        }
    }
    Ok(rows)
}

pub fn try_join(
    l: &Source,
    r: &Source,
    kind: JoinKind,
    on: Option<&Expr>,
    using: &[String],
) -> SqlResult<Option<Source>> {
    let right_outer = match kind {
        JoinKind::Inner => false,
        JoinKind::Left => true,
        _ => return Ok(None),
    };
    let mut scope = l.scope.clone();
    let left_width = l.scope.row_width();
    for mut side in r.scope.clone().sides {
        side.offset += left_width;
        if right_outer {
            side.nullable = vec![true; side.columns.len()];
            side.key_pos.clear();
        }
        scope.sides.push(side);
    }
    match try_plan(&l.scope, &r.scope, on, using, scope, right_outer) {
        Some(plan) => {
            let rows = execute(l, r, &plan)?;
            Ok(Some(Source {
                scope: plan.scope,
                rows,
            }))
        }
        None => Ok(None),
    }
}
