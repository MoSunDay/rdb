//! Unit tests for `sql::exec::render` EXPLAIN & expression display.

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
