//! Internal SQL IR: a narrow, executor-friendly projection of the
//! sqlparser AST. Only what the v1 engine can actually run survives
//! translation; anything wider fails with an explicit unsupported error.

use crate::sql::storage::schema::Value;

/// One parsed statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnSpec>,
        /// Primary-key columns in declaration order: one element for
        /// the classic single-column pk, more for `PRIMARY KEY(a,b)`.
        pk: Vec<String>,
        engine: crate::sql::storage::schema::Engine,
        /// StarRocks table model lifted by the pre-parser (`None` for
        /// plain MySQL DDL; see `parse::starrocks`).
        starrocks: Option<crate::sql::parse::starrocks::StarRocksModel>,
        /// Inline `KEY idx (col)` / `UNIQUE KEY uq (col)` constraints:
        /// single-column indexes declared with the table. They land as
        /// real index entries right after the schema put (same path as
        /// CREATE INDEX; the fresh table has nothing to backfill).
        indexes: Vec<InlineIndex>,
        checks: Vec<crate::sql::storage::schema::CheckDef>,
        foreign_keys: Vec<crate::sql::storage::schema::ForeignKeyDef>,
        raw_sql: Option<String>,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateIndex {
        table: String,
        name: String,
        column: String,
        columns: Vec<crate::sql::storage::schema::IndexColDef>,
        unique: bool,
        predicate: Option<String>,
        if_not_exists: bool,
        raw_sql: Option<String>,
    },
    /// `CREATE VECTOR INDEX name ON t (col) [WITH (...)`: the ANN
    /// family (kind 0x24-0x26). metric defaults to 'cosine', nprobe
    /// to 4.
    CreateVectorIndex {
        table: String,
        name: String,
        column: String,
        metric: crate::sql::index::vector::Metric,
        nprobe: u16,
        if_not_exists: bool,
    },
    DropIndex {
        table: String,
        name: String,
        if_exists: bool,
    },
    /// `TRUNCATE [TABLE] t`: DDL semantics (decision point 5 of the
    /// mysql-gap plan) -- rejected inside an open txn like every DDL,
    /// not rollbackable, wipes rows/indexes/columnar segments and
    /// resets AUTO_INCREMENT (implemented as a same-name table-id
    /// swap, see `exec::ddl_alter`).
    TruncateTable {
        name: String,
    },
    /// `RENAME TABLE a TO b` / `ALTER TABLE a RENAME [TO|AS] b`:
    /// catalog-only rename; `table_id` and every physical key stay
    /// put, so data/indexes/auto-increment survive in place.
    RenameTable {
        from: String,
        to: String,
    },
    /// `ALTER TABLE <table> ADD [COLUMN] [IF NOT EXISTS] <column>` (03-2).
    AddColumn {
        table: String,
        column: ColumnSpec,
        if_not_exists: bool,
    },
    DropColumn {
        table: String,
        column: String,
        if_exists: bool,
    },
    RenameColumn {
        table: String,
        old_name: String,
        new_name: String,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        source: InsertSource,
        conflict: ConflictAction,
        returning: Vec<SelectItem>,
    },
    Select(Query),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
        order_by: Vec<OrderKey>,
        limit: Option<LimitValue>,
        returning: Vec<SelectItem>,
        or_ignore: bool,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
        order_by: Vec<OrderKey>,
        limit: Option<LimitValue>,
        returning: Vec<SelectItem>,
    },
    Explain(Box<Statement>),
    ExplainQueryPlan(Box<Statement>),
    Begin,
    Commit,
    Rollback,
    /// `SAVEPOINT name` (no-op without an open txn; MySQL errors only
    /// on ROLLBACK TO -- same laxness here).
    Savepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name`: undo staged writes back to the
    /// savepoint's snapshot of the write set, keep the txn open.
    RollbackTo {
        name: String,
    },
    /// `RELEASE [SAVEPOINT] name`: forget the savepoint (no row undo).
    ReleaseSavepoint {
        name: String,
    },
    /// `SET [SESSION|GLOBAL] TRANSACTION ISOLATION LEVEL ...`: accepted
    /// and mapped onto the engine's snapshot isolation, which already
    /// provides REPEATABLE READ (the MySQL default) semantics.
    SetIsolation {
        level: String,
    },
    Use(String),
    ShowTables,
    ShowColumns(String),
    ShowFullColumns(String),
    /// SHOW INDEX FROM <table> (sqlparser parses it as ShowVariable).
    ShowIndexes(String),
    /// SHOW CREATE TABLE <table>: canonical MySQL-style DDL rendered
    /// from the stored schema (re-executable round trip).
    ShowCreateTable(String),
    /// SHOW DATABASES: the single-database model lists the default db
    /// (plus the USE target when the session picked one).
    ShowDatabases,
    /// `SHOW [GLOBAL|SESSION] VARIABLES [LIKE 'pat']` (the scope
    /// keywords are accepted and ignored -- variables are static).
    ShowVariables {
        like: Option<String>,
    },
    /// `SHOW [GLOBAL|SESSION] STATUS [LIKE 'pat']` over the minimal
    /// honest status subset (no fabricated load counters).
    ShowStatus {
        like: Option<String>,
    },
    /// `CREATE DATABASE [IF NOT EXISTS] name`: only `turso_*` names
    /// exist as explicit database objects (one embedded-engine library
    /// file each); the host database `rdb` is implicit and cannot be
    /// created. The name prefix IS the engine marker (sqlparser's
    /// CreateDatabase carries no ENGINE clause).
    CreateDatabase {
        name: String,
        if_not_exists: bool,
    },
    /// `DROP DATABASE [IF EXISTS] name`: deletes the turso library
    /// file plus its raft-catalog existence entry. Dropping `rdb` is
    /// refused (it is implicit, not an object).
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    /// SET ...: accepted and ignored (no session variables in v1).
    SetIgnored,
    /// A compound query: optional CTEs, a set-operation body
    /// (UNION [ALL]) or a single SELECT, plus trailing ORDER BY /
    /// LIMIT that apply to the whole compound.
    SelectCompound(Box<CompoundQuery>),
    /// SQLite/Turso `PRAGMA name [= arg | (arg)]` (03-3).
    Pragma {
        name: String,
        arg: Option<Expr>,
        is_set: bool,
    },
    /// SQLite/Turso `VACUUM` or `VACUUM INTO <expr>` online checkpoint (03-3).
    VacuumInto {
        target: Option<Expr>,
    },
    CreateTrigger {
        name: String,
        if_not_exists: bool,
        table: String,
        timing: crate::sql::storage::schema::TriggerTiming,
        event: crate::sql::storage::schema::TriggerEvent,
        update_columns: Vec<String>,
        when_sql: Option<String>,
        body_stmts: Vec<String>,
        raw_sql: String,
    },
    DropTrigger {
        name: String,
        if_exists: bool,
    },
}

/// One inline CREATE TABLE index constraint (`KEY` / `UNIQUE KEY`).
#[derive(Debug, Clone, PartialEq)]
pub struct InlineIndex {
    pub name: String,
    pub column: String,
    pub columns: Vec<crate::sql::storage::schema::IndexColDef>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub sql_type: crate::sql::storage::schema::SqlType,
    pub nullable: bool,
    pub auto_increment: bool,
    pub default: Option<crate::sql::storage::schema::ColumnDefault>,
    pub checks: Vec<crate::sql::storage::schema::CheckDef>,
    pub foreign_keys: Vec<crate::sql::storage::schema::ForeignKeyDef>,
}

/// Row source of an INSERT. `INSERT ... SET c = e` normalizes to one
/// [`InsertSource::Values`] row at translate time (the SET form is
/// exactly a named single-row VALUES list).
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (e, ...), (e, ...)`: per-row expressions, evaluated
    /// with no row context (column references reject).
    Values(Vec<Vec<Expr>>),
    /// Fast-path pre-evaluated literal rows (`15-1`): skips Expr wrapping & session_funcs walk.
    LiteralValues(Vec<Vec<Value>>),
    /// `INSERT ... SELECT ...`: a compound query materialized to
    /// completion BEFORE any write of the statement lands, so
    /// `INSERT INTO t SELECT ... FROM t` reads the pre-statement
    /// snapshot.
    Select(Box<CompoundQuery>),
}

/// Action taken when an `ON CONFLICT` target matches an existing row (03-2).
#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictDo {
    DoNothing,
    DoUpdate {
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
}

/// Parsed SQLite/Postgres `ON CONFLICT [(cols)] DO NOTHING | DO UPDATE` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflictClause {
    pub target_columns: Vec<String>,
    pub action: OnConflictDo,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConflictAction {
    Error,
    Ignore,
    OnDuplicate(Vec<(String, Expr)>),
    OnConflict(OnConflictClause),
    Replace,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub items: Vec<SelectItem>,
    pub from: TableRef,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderKey>,
    pub limit: Option<LimitValue>,
    pub offset: LimitValue,
    pub distinct: bool,
    /// Trailing locking clause (`FOR UPDATE` / `FOR SHARE`): metadata
    /// only -- the result shape is unchanged; the executor takes row
    /// latches on the matched pks (see `tx::latch`).
    pub lock: Option<LockRead>,
}

/// Locking-read mode parsed off `FOR UPDATE` / `FOR SHARE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockRead {
    ForUpdate,
    ForShare,
}

/// LIMIT / OFFSET value: a numeric literal, or a `?` placeholder that
/// survives `bind_placeholders` (which turns it into a bound literal)
/// and is coerced to u64 once, at execution time -- MySQL
/// prepared-statement `LIMIT ?` / `OFFSET ?`.
#[derive(Debug, Clone, PartialEq)]
pub enum LimitValue {
    Const(u64),
    /// Boxed: `Statement::Select(Query)` must not grow past the
    /// variant-size lint threshold (clippy -D warnings in CI).
    Param(Box<Expr>),
}

impl LimitValue {
    /// LIMIT/OFFSET absent: the zero placeholder every query without
    /// an OFFSET clause carries.
    pub fn zero() -> LimitValue {
        LimitValue::Const(0)
    }
}

impl ConflictAction {
    pub fn assignments(&self) -> Option<&[(String, Expr)]> {
        match self {
            ConflictAction::OnDuplicate(a) => Some(a),
            ConflictAction::OnConflict(OnConflictClause {
                action: OnConflictDo::DoUpdate { assignments, .. },
                ..
            }) => Some(assignments),
            _ => None,
        }
    }

    pub fn filter(&self) -> Option<&Expr> {
        match self {
            ConflictAction::OnConflict(OnConflictClause {
                action: OnConflictDo::DoUpdate { filter, .. },
                ..
            }) => filter.as_ref(),
            _ => None,
        }
    }

    pub fn assignments_mut(&mut self) -> Option<&mut Vec<(String, Expr)>> {
        match self {
            ConflictAction::OnDuplicate(a) => Some(a),
            ConflictAction::OnConflict(OnConflictClause {
                action: OnConflictDo::DoUpdate { assignments, .. },
                ..
            }) => Some(assignments),
            _ => None,
        }
    }

    pub fn filter_mut(&mut self) -> Option<&mut Expr> {
        match self {
            ConflictAction::OnConflict(OnConflictClause {
                action: OnConflictDo::DoUpdate { filter, .. },
                ..
            }) => filter.as_mut(),
            _ => None,
        }
    }
}

/// Top-level query expression: CTE scope, set-operation body, and
/// the trailing ORDER BY / LIMIT / OFFSET owned by the outermost
/// query (inner operands carry none).
#[derive(Debug, Clone, PartialEq)]
pub struct CompoundQuery {
    /// `WITH name AS (...)` definitions visible to the body (and to
    /// later definitions); `RECURSIVE` is rejected at parse time.
    pub ctes: Vec<Cte>,
    pub body: QueryBody,
    pub order_by: Vec<OrderKey>,
    pub limit: Option<LimitValue>,
    pub offset: LimitValue,
}

/// Set-operation tree over plain SELECTs: UNION / INTERSECT / EXCEPT,
/// each `[ALL]` (plain = DISTINCT). MySQL has no INTERSECT precedence
/// rule: mixed chains evaluate exactly as the parser nests them
/// (sqlparser folds same-precedence chains left-to-right).
#[derive(Debug, Clone, PartialEq)]
pub enum QueryBody {
    Select(Box<Query>),
    /// A parenthesized full query `(SELECT ... ORDER BY ... LIMIT
    /// ...)`: evaluated as its own compound, own trailing clauses.
    Nested(Box<CompoundQuery>),
    SetOp {
        op: SetOp,
        left: Box<QueryBody>,
        right: Box<QueryBody>,
        /// `... ALL` keeps duplicates; plain / `DISTINCT` dedups.
        all: bool,
    },
}

/// One set operator. `MINUS` stays rejected at parse time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

impl std::fmt::Display for SetOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SetOp::Union => "UNION",
            SetOp::Intersect => "INTERSECT",
            SetOp::Except => "EXCEPT",
        })
    }
}

/// One non-recursive common table expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    /// Optional column alias list (`WITH x (a, b) AS ...`); applied
    /// positionally to the CTE output columns.
    pub column_aliases: Vec<String>,
    pub query: Box<CompoundQuery>,
}

/// SQLite `INDEXED BY` / `NOT INDEXED` & MySQL `FORCE`/`IGNORE INDEX` hint (03-1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum IndexHint {
    #[default]
    Auto,
    IndexedBy(String),
    NotIndexed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableRef {
    Table {
        name: String,
        alias: Option<String>,
        index_hint: IndexHint,
    },
    /// `SELECT 1` / `SELECT (subquery)`: no FROM clause. Materializes
    /// as exactly one empty row with an empty resolution scope.
    NoTable,
    /// Table-valued function in FROM (`json_each(doc[, path]) AS alias`) (03-3).
    TableFunction {
        name: String,
        args: Vec<Expr>,
        alias: Option<String>,
    },
    Join {
        left: Box<TableRef>,
        right: Box<TableRef>,
        kind: JoinKind,
        /// Join condition; `None` for cross joins.
        on: Option<Expr>,
        /// `JOIN ... USING (cols)`: equality on each same-named column
        /// of both sides, resolved at materialization time (the AST
        /// layer knows no schemas).
        using: Vec<String>,
    },
    /// Derived table: `FROM (SELECT ...) alias`. Materialized once
    /// per query into an in-memory relation.
    Derived {
        query: Box<CompoundQuery>,
        alias: String,
    },
}

/// The join flavors the executor understands (OUTER sides null-extend).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    /// Explicit `CROSS JOIN`: same evaluation as `Inner` with no ON.
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderKey {
    pub expr: Expr,
    pub asc: bool,
}

/// Aggregate functions (M2 eval, but parsed from M1 so errors are early).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    /// GROUP_CONCAT: `sep` rides on the [`Expr::Agg`] node (a call
    /// property, not a function kind).
    GroupConcat,
}

#[path = "ast_expr.rs"]
mod ast_expr;
pub use self::ast_expr::{BinOp, CastSpec, CorrelatedKind, CorrelatedOut, Expr};
