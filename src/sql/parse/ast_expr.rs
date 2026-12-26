//! Expression, binary-operator & cast AST definitions (split from `ast.rs` in `20-4`).

use super::{AggFunc, CompoundQuery, Statement};
use crate::sql::storage::schema::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Col {
        table: Option<String>,
        name: String,
    },
    Lit(Value),
    /// `?` placeholder; bound to a value before execution.
    Placeholder,
    /// SQLite numbered placeholder `?1`, `?2`, ... (1-based index) (03-3).
    IndexedPlaceholder(usize),
    BinaryOp {
        left: Box<Expr>,
        op: BinOp,
        right: Box<Expr>,
    },
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// Pre-indexed HashSet `IN` / `NOT IN` (materialized from uncorrelated IN
    /// subqueries such as `IN (SELECT value FROM json_each(?))`) (03-3).
    InHashSet {
        expr: Box<Expr>,
        set: std::sync::Arc<crate::sql::exec::tvf_json::InHashSet>,
        negated: bool,
    },
    /// Scalar subquery `(SELECT ...)`: single column, at most one
    /// row (empty -> NULL). Pre-materialized before row evaluation.
    Subquery(Box<CompoundQuery>),
    /// `expr [NOT] IN (SELECT ...)`: pre-materialized into an
    /// `InList` before row evaluation (uncorrelated only).
    InSubquery {
        expr: Box<Expr>,
        query: Box<CompoundQuery>,
        negated: bool,
    },
    /// `[NOT] EXISTS (SELECT ...)`: true iff the subquery yields at
    /// least one row. Uncorrelated forms fold to a literal at
    /// rewrite time; correlated ones become [`Expr::Correlated`].
    Exists {
        query: Box<CompoundQuery>,
        negated: bool,
    },
    /// A correlated subquery's result, pre-computed per distinct
    /// outer-row binding by `exec::correlated::bind` (pure data, no
    /// storage access at evaluation time). `keys` are outer-scope
    /// expressions; evaluating them against the current row picks the
    /// matching `cases` entry (entries were computed for every key
    /// tuple the outer rows produce, so a miss falls back to the
    /// SQL default: NULL scalar / false EXISTS / empty IN set).
    Correlated {
        kind: CorrelatedKind,
        keys: Vec<Expr>,
        cases: Vec<(Vec<Value>, CorrelatedOut)>,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END` (both forms).
    /// `operand` present = simple CASE (WHEN values compare `=`);
    /// absent = searched CASE (WHEN conditions must be true).
    Case {
        operand: Option<Box<Expr>>,
        /// (WHEN condition-or-value, THEN result) pairs, in order.
        branches: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    /// `CAST(expr AS spec)` / `CONVERT(expr, spec)`. `spec` is the
    /// narrow MySQL cast target set the storage layer can express.
    Cast {
        expr: Box<Expr>,
        to: CastSpec,
    },
    /// `expr [NOT] REGEXP|RLIKE pattern` (byte-oriented regex match).
    Regexp {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    Agg {
        func: AggFunc,
        arg: Option<Box<Expr>>,
        distinct: bool,
        /// GROUP_CONCAT separator (default `,` when None); other
        /// aggregates ignore it.
        sep: Option<String>,
    },
    Func {
        name: String,
        args: Vec<Expr>,
    },
    /// `VALUES(col)` inside an ON DUPLICATE KEY UPDATE assignment: the
    /// INCOMING row's value of `col`. Only `parse::translate_dml`
    /// produces it (a `VALUES()` call anywhere else is a parse error)
    /// and only the upsert path evaluates it -- by substituting the
    /// incoming row's literal before generic evaluation.
    InsertValues(String),
}

/// Which subquery flavor a [`Expr::Correlated`] node replaced; the
/// kind decides how a binding's pre-computed output maps to a value.
#[derive(Debug, Clone, PartialEq)]
pub enum CorrelatedKind {
    /// `(SELECT ...)`: single column, at most one row per binding
    /// (empty -> NULL, more -> MySQL 1242 style error at bind time).
    Scalar,
    /// `[NOT] EXISTS (...)`: rows-nonempty test.
    Exists { negated: bool },
    /// `lhs [NOT] IN (SELECT ...)`: `lhs` evaluates in the OUTER
    /// scope per row; the binding contributes the member set.
    In { lhs: Box<Expr>, negated: bool },
}

/// One binding's subquery output.
#[derive(Debug, Clone, PartialEq)]
pub enum CorrelatedOut {
    /// Scalar result (exactly the one cell).
    Scalar(Value),
    /// First-column values of the subquery rows (IN / EXISTS).
    Rows(Vec<Value>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq,
    /// `<=>`: NULL-safe equality (NULL <=> NULL is TRUE).
    NullSafeEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    /// `XOR` keyword: three-valued logical exclusion.
    LogicalXor,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    /// `&`, `|`, `^`: 64-bit unsigned semantics on Int (u64 wrap).
    BitAnd,
    BitOr,
    BitXor,
    /// `<<` / `>>`: u64 shifts; a shift >= 64 yields 0 (MySQL).
    Shl,
    Shr,
}

/// Target of `CAST(x AS spec)` / `CONVERT(x, spec)`: the MySQL cast
/// types the storage layer can express (SIGNED/UNSIGNED integers,
/// CHAR(n) strings, DECIMAL(p,s) exact fixed-point).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastSpec {
    Signed,
    Unsigned,
    /// `CHAR(n)` / `TEXT`: n is the optional length in characters (truncate).
    Char(Option<u32>),
    Decimal {
        precision: u8,
        scale: u8,
    },
    /// SQLite `CAST(... AS REAL)`.
    Real,
    /// SQLite `CAST(... AS BLOB)`.
    Blob,
}

impl Statement {
    /// Monitor label for `rdb_sql_query_latency`.
    pub fn metric_kind(&self) -> &'static str {
        match self {
            Statement::CreateTable { .. }
            | Statement::DropTable { .. }
            | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::TruncateTable { .. }
            | Statement::RenameTable { .. }
            | Statement::AddColumn { .. }
            | Statement::DropColumn { .. }
            | Statement::RenameColumn { .. }
            | Statement::CreateDatabase { .. }
            | Statement::DropDatabase { .. }
            | Statement::CreateTrigger { .. }
            | Statement::DropTrigger { .. } => "ddl",
            Statement::Select(_) => "select",
            Statement::Insert { .. } => "insert",
            Statement::Update { .. } => "update",
            Statement::Delete { .. } => "delete",
            Statement::Explain(_) | Statement::ExplainQueryPlan(_) => "explain",
            Statement::Pragma { .. } => "pragma",
            Statement::VacuumInto { .. } => "vacuum",
            _ => "other",
        }
    }
}
