//! EXPLAIN output + expression display strings.
//!
//! Pure rendering only: it walks the IR and produces text; nothing here
//! touches storage or evaluates anything.

use crate::sql::exec::{ColMeta, ExecOutcome};
use crate::sql::parse::ast::{
    BinOp, CompoundQuery, CorrelatedKind, Expr, JoinKind, LimitValue, Query, QueryBody, SelectItem,
    SetOp, Statement, TableRef,
};
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::order_limit::limit_display;
use crate::sql::storage::schema::{SqlType, Value};

/// Render one expression the way it was written, e.g. `score + 1`,
/// `t.name`, `COUNT(*)`, `x BETWEEN 1 AND 5`.
pub fn expr_display(e: &Expr) -> String {
    match e {
        Expr::Col { table, name } => match table {
            Some(t) => format!("{t}.{name}"),
            None => name.clone(),
        },
        Expr::Lit(v) => lit_display(v),
        Expr::Placeholder => "?".to_string(),
        Expr::IndexedPlaceholder(n) => format!("?{n}"),
        Expr::InHashSet { expr, negated, .. } => {
            let not = if *negated { " NOT" } else { "" };
            format!("{}{not} IN (<hashset>)", expr_display(expr))
        }
        // only ODKU assignments carry the marker; display mirrors MySQL
        Expr::InsertValues(col) => format!("VALUES({col})"),
        Expr::Subquery(_) => "(SELECT ...)".to_string(),
        Expr::InSubquery { negated, .. } => {
            if *negated {
                "<expr> NOT IN (SELECT ...)".to_string()
            } else {
                "<expr> IN (SELECT ...)".to_string()
            }
        }
        Expr::Exists { negated, .. } => {
            if *negated {
                "NOT EXISTS (SELECT ...)".to_string()
            } else {
                "EXISTS (SELECT ...)".to_string()
            }
        }
        // Bind-time node (never in a parsed statement); rendered only
        // defensively.
        Expr::Correlated { .. } => "«correlated subquery»".to_string(),
        Expr::BinaryOp { left, op, right } => {
            format!(
                "{} {} {}",
                expr_display(left),
                binop_display(*op),
                expr_display(right)
            )
        }
        Expr::Not(x) => format!("NOT {}", expr_display(x)),
        Expr::Neg(x) => format!("-{}", expr_display(x)),
        Expr::IsNull { expr, negated } => format!(
            "{} IS{} NULL",
            expr_display(expr),
            if *negated { " NOT" } else { "" }
        ),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let items = list.iter().map(expr_display).collect::<Vec<_>>().join(", ");
            format!(
                "{} {}IN ({})",
                expr_display(expr),
                if *negated { "NOT " } else { "" },
                items
            )
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => format!(
            "{} {}BETWEEN {} AND {}",
            expr_display(expr),
            if *negated { "NOT " } else { "" },
            expr_display(low),
            expr_display(high)
        ),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}LIKE {}",
            expr_display(expr),
            if *negated { "NOT " } else { "" },
            expr_display(pattern)
        ),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let mut out = String::from("CASE ");
            if let Some(op) = operand {
                out.push_str(&expr_display(op));
                out.push(' ');
            }
            for (cond, then) in branches {
                out.push_str(&format!(
                    "WHEN {} THEN {} ",
                    expr_display(cond),
                    expr_display(then)
                ));
            }
            if let Some(e) = else_expr {
                out.push_str(&format!("ELSE {} ", expr_display(e)));
            }
            out.push_str("END");
            out
        }
        Expr::Cast { expr, to } => {
            format!("CAST({} AS {})", expr_display(expr), cast_spec_display(to))
        }
        Expr::Regexp {
            expr,
            pattern,
            negated,
        } => format!(
            "{} {}REGEXP {}",
            expr_display(expr),
            if *negated { "NOT " } else { "" },
            expr_display(pattern)
        ),
        Expr::Agg {
            func,
            arg,
            distinct,
            sep,
        } => {
            let name = agg_name(func);
            let base = match arg {
                None => format!("{name}(*)"),
                Some(a) => format!(
                    "{name}({}{})",
                    if *distinct { "DISTINCT " } else { "" },
                    expr_display(a)
                ),
            };
            match sep {
                // GROUP_CONCAT's separator renders like the SQL text.
                Some(sep) => format!("{base} SEPARATOR '{}'", escape_quotes(sep)),
                None => base,
            }
        }
        Expr::Func { name, args } => format!(
            "{}({})",
            name,
            args.iter().map(expr_display).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn lit_display(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Double(d) => d.to_string(),
        // Numeric literals render unquoted, like Int/Double above.
        Value::Decimal(m, s) => crate::sql::storage::schema::format_decimal(*m, *s),
        // Canonical civil spellings, quoted like string literals.
        Value::Date(d) => format!("'{}'", crate::sql::temporal::format_date(*d)),
        Value::DateTime(us) => format!("'{}'", crate::sql::temporal::format_datetime(*us)),
        Value::Str(s) => format!("'{s}'"),
        Value::Bytes(b) => format!("x'{}'", hex::encode(b)),
        // Canonical '[e,e,...]' spelling, quoted like string literals.
        Value::Vector(v) => format!("'{}'", crate::sql::storage::vector::format_vector(v)),
    }
}

/// Operator spelling (also reused by the turso translator's rejection
/// messages).
pub fn binop_display(op: BinOp) -> &'static str {
    match op {
        BinOp::Eq => "=",
        BinOp::NullSafeEq => "<=>",
        BinOp::NotEq => "<>",
        BinOp::Lt => "<",
        BinOp::LtEq => "<=",
        BinOp::Gt => ">",
        BinOp::GtEq => ">=",
        BinOp::And => "AND",
        BinOp::Or => "OR",
        BinOp::LogicalXor => "XOR",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
    }
}

/// MySQL spelling of a CAST target (EXPLAIN text only).
fn cast_spec_display(spec: &crate::sql::parse::ast::CastSpec) -> String {
    use crate::sql::parse::ast::CastSpec;
    match spec {
        CastSpec::Signed => "SIGNED".to_string(),
        CastSpec::Unsigned => "UNSIGNED".to_string(),
        CastSpec::Char(None) => "CHAR".to_string(),
        CastSpec::Char(Some(n)) => format!("CHAR({n})"),
        CastSpec::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        CastSpec::Real => "REAL".to_string(),
        CastSpec::Blob => "BLOB".to_string(),
    }
}

/// Single-quoted-literal escaping for the SEPARATOR display.
fn escape_quotes(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\'\'")
}

fn agg_name(f: &crate::sql::parse::ast::AggFunc) -> &'static str {
    match f {
        crate::sql::parse::ast::AggFunc::GroupConcat => "GROUP_CONCAT",
        crate::sql::parse::ast::AggFunc::Count => "COUNT",
        crate::sql::parse::ast::AggFunc::Sum => "SUM",
        crate::sql::parse::ast::AggFunc::Avg => "AVG",
        crate::sql::parse::ast::AggFunc::Min => "MIN",
        crate::sql::parse::ast::AggFunc::Max => "MAX",
    }
}

/// One row per plan line: the whole EXPLAIN resultset. `headline` is
/// the storage-aware access verdict computed by the caller (planner
/// index choice, scatter-gather banner); empty means "no verdict" and
/// renders as the default SeqScan line.
pub fn explain(stmt: &Statement, headline: Vec<String>) -> SqlResult<ExecOutcome> {
    let lines = match stmt {
        Statement::Select(q) => explain_select(q, headline),
        Statement::SelectCompound(cq) => explain_compound(cq, headline),
        other => vec![format!("Direct execution ({})", other.metric_kind())],
    };
    Ok(ExecOutcome::Rows {
        columns: vec![ColMeta::computed("", "plan", SqlType::VarChar)],
        rows: lines.into_iter().map(|l| vec![Value::Str(l)]).collect(),
    })
}

/// Compound plan: set-operation tree over operand plans. Each
/// operand renders its own pipeline (CTEs first, like MySQL's EXPLAIN
/// lists them as derived tables).
fn explain_compound(cq: &CompoundQuery, headline: Vec<String>) -> Vec<String> {
    let mut lines = headline;
    for cte in &cq.ctes {
        let mut plan = explain_compound(&cte.query, Vec::new());
        for l in plan.drain(..) {
            lines.push(format!("CTE {}: {}", cte.name, l));
        }
    }
    lines.extend(explain_body(&cq.body));
    if !cq.order_by.is_empty() {
        let keys = cq
            .order_by
            .iter()
            .map(|k| {
                let dir = if k.asc { "" } else { " DESC" };
                format!("{}{}", expr_display(&k.expr), dir)
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Sort: {keys}"));
    }
    if let Some(l) = &cq.limit {
        lines.push(format!(
            "Limit: {} offset {}",
            limit_display(l),
            limit_display(&cq.offset)
        ));
    } else if cq.offset != LimitValue::zero() {
        lines.push(format!("Offset: {}", limit_display(&cq.offset)));
    }
    lines
}

fn explain_body(b: &QueryBody) -> Vec<String> {
    match b {
        QueryBody::Select(q) => explain_select(q, Vec::new()),
        QueryBody::Nested(inner) => explain_compound(inner, Vec::new()),
        QueryBody::SetOp {
            op,
            left,
            right,
            all,
        } => {
            let mut lines = explain_body(left);
            // rendered like UNION always has been ("Union-All")
            let word = match op {
                SetOp::Union => "Union",
                SetOp::Intersect => "Intersect",
                SetOp::Except => "Except",
            };
            lines.push(format!("{word}-{}", if *all { "All" } else { "Distinct" }));
            lines.extend(explain_body(right));
            lines
        }
    }
}

fn explain_select(q: &Query, headline: Vec<String>) -> Vec<String> {
    let mut lines = if headline.is_empty() {
        vec![format!("SeqScan {}", from_display(&q.from))]
    } else {
        headline
    };
    let mut ons = Vec::new();
    collect_join_ons(&q.from, &mut ons);
    for on in ons {
        lines.push(format!("Join On: {}", expr_display(&on)));
    }
    if let Some(f) = &q.filter {
        lines.push(format!("Filter: {}", expr_display(f)));
    }
    if !q.group_by.is_empty() {
        let keys = q
            .group_by
            .iter()
            .map(expr_display)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Group: {keys}"));
    }
    let mut aggs = Vec::new();
    for item in &q.items {
        if let SelectItem::Expr { expr, .. } = item {
            collect_aggs(expr, &mut aggs);
        }
    }
    if let Some(h) = &q.having {
        collect_aggs(h, &mut aggs);
    }
    // One aggregate unit per distinct function call: projection and
    // HAVING referencing COUNT(*) is a single computed unit.
    let mut seen = std::collections::BTreeSet::new();
    aggs.retain(|a| seen.insert(a.clone()));
    if !aggs.is_empty() {
        lines.push(format!("Aggregate: {}", aggs.join(", ")));
    }
    if let Some(h) = &q.having {
        lines.push(format!("Having: {}", expr_display(h)));
    }
    let items = q
        .items
        .iter()
        .map(item_display)
        .collect::<Vec<_>>()
        .join(", ");
    lines.push(format!("Project: {items}"));
    if !q.order_by.is_empty() {
        let keys = q
            .order_by
            .iter()
            .map(|k| {
                let dir = if k.asc { "" } else { " DESC" };
                format!("{}{}", expr_display(&k.expr), dir)
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Order: {keys}"));
    }
    if q.limit.is_some() || q.offset != LimitValue::zero() {
        let limit = q
            .limit
            .as_ref()
            .map(limit_display)
            .unwrap_or_else(|| "all".to_string());
        lines.push(format!(
            "Limit: {limit} Offset: {}",
            limit_display(&q.offset)
        ));
    }
    lines
}

/// FROM rendering shared with the EXPLAIN headline builders.
pub(crate) fn from_display(t: &TableRef) -> String {
    match t {
        TableRef::Table { name, alias, .. } => match alias {
            Some(a) => format!("{name} AS {a}"),
            None => name.clone(),
        },
        TableRef::NoTable => "(no table)".to_string(),
        TableRef::TableFunction { name, alias, .. } => match alias {
            Some(a) => format!("{name}(...) AS {a}"),
            None => format!("{name}(...)"),
        },
        TableRef::Derived { alias, .. } => format!("(SELECT ...) AS {alias}"),
        TableRef::Join {
            left, right, kind, ..
        } => {
            let kw = match kind {
                JoinKind::Inner | JoinKind::Cross => "JOIN",
                JoinKind::Left => "LEFT JOIN",
                JoinKind::Right => "RIGHT JOIN",
                JoinKind::Full => "FULL JOIN",
            };
            format!("({} {kw} {})", from_display(left), from_display(right))
        }
    }
}

/// Collect every join condition of a FROM tree (left to right) so the
/// plan shows the nested-loop predicates.
fn collect_join_ons(t: &TableRef, out: &mut Vec<Expr>) {
    if let TableRef::Join {
        left, right, on, ..
    } = t
    {
        collect_join_ons(left, out);
        if let Some(e) = on {
            out.push(e.clone());
        }
        collect_join_ons(right, out);
    }
}

fn item_display(item: &SelectItem) -> String {
    match item {
        SelectItem::Wildcard => "*".to_string(),
        SelectItem::Expr { expr, alias } => match alias {
            Some(a) => format!("{} AS {a}", expr_display(expr)),
            None => expr_display(expr),
        },
    }
}

/// Aggregates reachable in `e` (used for the EXPLAIN Aggregate line).
fn collect_aggs(e: &Expr, out: &mut Vec<String>) {
    match e {
        Expr::Agg { .. } => out.push(expr_display(e)),
        Expr::Lit(_) | Expr::Placeholder | Expr::IndexedPlaceholder(_) | Expr::Col { .. } => {}
        Expr::InHashSet { expr, .. } => collect_aggs(expr, out),
        Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::InsertValues(_) => {}
        // EXISTS carries only the subquery; a bound correlated node's
        // keys/lhs carry no aggregates of THIS query.
        Expr::Exists { .. } => {}
        Expr::Correlated { kind, keys, .. } => {
            if let CorrelatedKind::In { lhs, .. } = kind {
                collect_aggs(lhs, out);
            }
            for k in keys {
                collect_aggs(k, out);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_aggs(left, out);
            collect_aggs(right, out);
        }
        Expr::Not(x) | Expr::Neg(x) => collect_aggs(x, out),
        Expr::IsNull { expr, .. } => collect_aggs(expr, out),
        Expr::InList { expr, list, .. } => {
            collect_aggs(expr, out);
            for item in list {
                collect_aggs(item, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_aggs(expr, out);
            collect_aggs(low, out);
            collect_aggs(high, out);
        }
        Expr::Like { expr, pattern, .. } => {
            collect_aggs(expr, out);
            collect_aggs(pattern, out);
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(o) = operand {
                collect_aggs(o, out);
            }
            for (c, t) in branches {
                collect_aggs(c, out);
                collect_aggs(t, out);
            }
            if let Some(e) = else_expr {
                collect_aggs(e, out);
            }
        }
        Expr::Cast { expr, .. } => collect_aggs(expr, out),
        Expr::Regexp { expr, pattern, .. } => {
            collect_aggs(expr, out);
            collect_aggs(pattern, out);
        }
        Expr::Func { args, .. } => {
            for a in args {
                collect_aggs(a, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::parse::parse_statement;

    fn explain_lines(sql: &str) -> Vec<String> {
        // Accept both a bare statement and `EXPLAIN <stmt>`.
        let inner = match parse_statement(sql).expect("parse") {
            Statement::Explain(inner) => *inner,
            other => other,
        };
        let ExecOutcome::Rows { rows, .. } = explain(&inner, Vec::new()).expect("explain") else {
            panic!("rows");
        };
        rows.into_iter()
            .map(|r| match r.into_iter().next() {
                Some(Value::Str(s)) => s,
                other => panic!("plan line is {other:?}"),
            })
            .collect()
    }

    #[test]
    fn explain_select_lines() {
        let lines = explain_lines(
            "SELECT id, COUNT(*) AS n FROM users WHERE score > 1.5 GROUP BY id \
             HAVING COUNT(*) > 1 ORDER BY n DESC LIMIT 5 OFFSET 2",
        );
        assert_eq!(lines[0], "SeqScan users");
        assert_eq!(lines[1], "Filter: score > 1.5");
        assert_eq!(lines[2], "Group: id");
        assert_eq!(lines[3], "Aggregate: COUNT(*)");
        assert_eq!(lines[4], "Having: COUNT(*) > 1");
        assert_eq!(lines[5], "Project: id, COUNT(*) AS n");
        // ORDER BY alias resolves to the aliased projection at
        // translate time, so EXPLAIN shows the evaluated key.
        assert_eq!(lines[6], "Order: COUNT(*) DESC");
        assert_eq!(lines[7], "Limit: 5 Offset: 2");
    }

    #[test]
    fn explain_join_and_direct() {
        let lines = explain_lines("SELECT u.id FROM u JOIN o ON u.id = o.uid");
        assert_eq!(lines[0], "SeqScan (u JOIN o)");
        assert_eq!(lines[1], "Join On: u.id = o.uid");

        // Non-SELECT statements plan as one direct-execution row.
        let stmt = parse_statement("INSERT INTO t (a) VALUES (1)").unwrap();
        let ExecOutcome::Rows { rows, .. } = explain(&stmt, Vec::new()).expect("explain") else {
            panic!("rows");
        };
        assert_eq!(
            rows[0][0],
            Value::Str("Direct execution (insert)".to_string())
        );
    }

    // The M1 groundwork nodes render as written (round-trippable text
    // for filters/projections in the plan).
    #[test]
    fn explain_renders_case_cast_regexp_operators() {
        let lines = explain_lines(
            "SELECT CASE WHEN a = 1 THEN 'x' ELSE 'y' END, CAST(a AS CHAR(2)), \
             a REGEXP '^x', a <=> 1, a & 3, a << 1, a XOR 1 FROM t \
             WHERE a NOT REGEXP 'z'",
        );
        let project = lines.last().unwrap();
        assert!(
            project.contains("CASE WHEN a = 1 THEN 'x' ELSE 'y' END"),
            "{project}"
        );
        assert!(project.contains("CAST(a AS CHAR(2))"), "{project}");
        assert!(project.contains("a REGEXP '^x'"), "{project}");
        assert!(project.contains("a <=> 1"), "{project}");
        assert!(project.contains("a & 3"), "{project}");
        assert!(project.contains("a << 1"), "{project}");
        assert!(project.contains("a XOR 1"), "{project}");
        assert!(
            lines.iter().any(|l| l.contains("a NOT REGEXP 'z'")),
            "{lines:?}"
        );
    }

    #[test]
    fn explain_renders_multi_line_headline_in_order() {
        // Scatter-gather plans: the Gather banner rides ABOVE the
        // per-band SeqScan line, exactly as the caller ordered them.
        let inner = match parse_statement("SELECT id FROM t").unwrap() {
            Statement::Explain(i) => *i,
            other => other,
        };
        let ExecOutcome::Rows { rows, .. } = explain(
            &inner,
            vec!["Gather(bands=3)".to_string(), "SeqScan t".to_string()],
        )
        .unwrap() else {
            panic!("rows");
        };
        assert_eq!(rows[0][0], Value::Str("Gather(bands=3)".to_string()));
        assert_eq!(rows[1][0], Value::Str("SeqScan t".to_string()));
    }

    #[test]
    fn explain_replaces_headline_with_the_access_line() {
        // The planner verdict (computed by the caller, storage-aware)
        // overrides the default SeqScan headline; the rest is unchanged.
        let inner = match parse_statement("SELECT id FROM t WHERE v = 'red'").unwrap() {
            Statement::Explain(i) => *i,
            other => other,
        };
        let ExecOutcome::Rows { rows, .. } =
            explain(&inner, vec!["IndexScan idx_v -> 2 pks".to_string()]).unwrap()
        else {
            panic!("rows");
        };
        assert_eq!(
            rows[0][0],
            Value::Str("IndexScan idx_v -> 2 pks".to_string())
        );
        assert_eq!(rows[1][0], Value::Str("Filter: v = 'red'".to_string()));
    }

    #[test]
    fn expr_display_rendering() {
        let sql = "SELECT a + 1, b NOT LIKE 'x%', c IS NOT NULL FROM t";
        let Statement::Select(q) = parse_statement(sql).unwrap() else {
            panic!("shape");
        };
        let rendered: Vec<String> = q
            .items
            .iter()
            .map(|i| match i {
                SelectItem::Expr { expr, .. } => expr_display(expr),
                SelectItem::Wildcard => "*".to_string(),
            })
            .collect();
        assert_eq!(rendered, vec!["a + 1", "b NOT LIKE 'x%'", "c IS NOT NULL"]);
    }
}
