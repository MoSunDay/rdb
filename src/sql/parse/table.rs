//! FROM-clause translation: tables, derived tables and joins.

use sqlparser::ast::{JoinConstraint, JoinOperator, ObjectNamePart, TableFactor, TableWithJoins};

use sqlparser::ast::TableIndexHintType;

use crate::sql::parse::ast::{Expr, IndexHint, JoinKind, TableRef};
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::parse::index_hint::NOT_INDEXED_SENTINEL;
use crate::sql::parse::translate::{object_name, translate_expr};

pub(crate) fn translate_table_with_joins(twj: &TableWithJoins) -> SqlResult<TableRef> {
    let mut acc = translate_factor(&twj.relation)?;
    for join in &twj.joins {
        acc = translate_join(acc, join)?;
    }
    Ok(acc)
}

fn translate_factor(f: &TableFactor) -> SqlResult<TableRef> {
    match f {
        TableFactor::Table {
            name,
            alias,
            args,
            index_hints,
            ..
        } => {
            if let Some(tf_args) = args {
                let mut exprs = Vec::with_capacity(tf_args.args.len());
                for a in &tf_args.args {
                    match a {
                        sqlparser::ast::FunctionArg::Unnamed(
                            sqlparser::ast::FunctionArgExpr::Expr(e),
                        ) => exprs.push(translate_expr(e)?),
                        other => {
                            return Err(SqlError::unsupported(format!(
                                "table function argument {other}"
                            )));
                        }
                    }
                }
                return Ok(TableRef::TableFunction {
                    name: object_name(name)?,
                    args: exprs,
                    alias: alias.as_ref().map(|a| a.name.value.clone()),
                });
            }
            if alias.is_none()
                && index_hints.is_empty()
                && name.0.len() == 1
                && matches!(&name.0[0], ObjectNamePart::Identifier(id)
                    if id.value.eq_ignore_ascii_case("dual"))
            {
                return Ok(TableRef::NoTable);
            }
            let index_hint = translate_index_hints(index_hints)?;
            let tbl_name = if name.0.len() == 2 {
                match (&name.0[0], &name.0[1]) {
                    (ObjectNamePart::Identifier(s), ObjectNamePart::Identifier(t))
                        if s.value.eq_ignore_ascii_case("information_schema")
                            && (t.value.eq_ignore_ascii_case("tables")
                                || t.value.eq_ignore_ascii_case("columns")) =>
                    {
                        format!(
                            "{}.{}",
                            s.value.to_ascii_lowercase(),
                            t.value.to_ascii_lowercase()
                        )
                    }
                    _ => object_name(name)?,
                }
            } else {
                object_name(name)?
            };
            Ok(TableRef::Table {
                name: tbl_name,
                alias: alias.as_ref().map(|a| a.name.value.clone()),
                index_hint,
            })
        }
        TableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } => {
            if *lateral {
                return Err(SqlError::unsupported("LATERAL derived tables"));
            }
            let Some(alias) = alias else {
                return Err(SqlError::unsupported(
                    "derived table without alias (MySQL requires one)",
                ));
            };
            let cq = crate::sql::parse::query::translate_compound(subquery)?;
            let _ = &cq;
            Ok(TableRef::Derived {
                query: Box::new(cq),
                alias: alias.name.value.clone(),
            })
        }
        other => Err(SqlError::unsupported(format!(
            "FROM factor {other} (subqueries are not supported)"
        ))),
    }
}

fn translate_join(left: TableRef, join: &sqlparser::ast::Join) -> SqlResult<TableRef> {
    let sqlparser::ast::Join {
        relation,
        join_operator,
        ..
    } = join;
    let (right, kind, on, using) = match join_operator {
        JoinOperator::Inner(constraint) | JoinOperator::Join(constraint) => {
            let (on, using) = constraint_parts(constraint)?;
            (translate_factor(relation)?, JoinKind::Inner, on, using)
        }
        JoinOperator::Left(constraint) | JoinOperator::LeftOuter(constraint) => {
            let (on, using) = constraint_parts(constraint)?;
            (translate_factor(relation)?, JoinKind::Left, on, using)
        }
        JoinOperator::Right(constraint) | JoinOperator::RightOuter(constraint) => {
            let (on, using) = constraint_parts(constraint)?;
            (translate_factor(relation)?, JoinKind::Right, on, using)
        }
        JoinOperator::FullOuter(constraint) => {
            let (on, using) = constraint_parts(constraint)?;
            (translate_factor(relation)?, JoinKind::Full, on, using)
        }
        JoinOperator::CrossJoin(constraint) => {
            // CROSS JOIN takes no condition; sqlparser may still park a
            // constraint there (non-standard), which we must not lose.
            let (on, using) = constraint_parts(constraint)?;
            (translate_factor(relation)?, JoinKind::Cross, on, using)
        }
        JoinOperator::Semi(_)
        | JoinOperator::LeftSemi(_)
        | JoinOperator::RightSemi(_)
        | JoinOperator::Anti(_)
        | JoinOperator::LeftAnti(_)
        | JoinOperator::RightAnti(_)
        | JoinOperator::StraightJoin(_)
        | JoinOperator::CrossApply
        | JoinOperator::OuterApply
        | JoinOperator::AsOf { .. }
        | JoinOperator::ArrayJoin
        | JoinOperator::LeftArrayJoin
        | JoinOperator::InnerArrayJoin => {
            return Err(SqlError::unsupported("SEMI/ANTI/STRAIGHT/APPLY joins"))
        }
    };
    Ok(TableRef::Join {
        left: Box::new(left),
        right: Box::new(right),
        kind,
        on,
        using,
    })
}

/// ON expr and USING column list of one join constraint (ON and USING
/// are mutually exclusive per grammar; NATURAL needs schema knowledge
/// and stays rejected).
fn constraint_parts(c: &JoinConstraint) -> SqlResult<(Option<Expr>, Vec<String>)> {
    match c {
        JoinConstraint::On(e) => Ok((translate_expr(e).map(Some)?, Vec::new())),
        JoinConstraint::None => Ok((None, Vec::new())),
        JoinConstraint::Using(cols) => Ok((
            None,
            cols.iter()
                .map(object_name)
                .collect::<SqlResult<Vec<_>>>()?,
        )),
        JoinConstraint::Natural => Err(SqlError::unsupported("NATURAL JOIN")),
    }
}

fn translate_index_hints(hints: &[sqlparser::ast::TableIndexHints]) -> SqlResult<IndexHint> {
    let mut out = IndexHint::Auto;
    for h in hints {
        match h.hint_type {
            TableIndexHintType::Ignore => {
                if h.index_names
                    .iter()
                    .any(|n| n.value.eq_ignore_ascii_case(NOT_INDEXED_SENTINEL))
                {
                    out = IndexHint::NotIndexed;
                }
            }
            TableIndexHintType::Force | TableIndexHintType::Use => {
                let first = h
                    .index_names
                    .first()
                    .ok_or_else(|| SqlError::parse("INDEXED BY requires an index name"))?;
                out = IndexHint::IndexedBy(first.value.clone());
            }
        }
    }
    Ok(out)
}
