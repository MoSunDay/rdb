# COMPAT.sql.md — SQL data plane contract & deviation ledger (Rust-only)

Split out of `COMPAT.md` (2026-10-06, MySQL-gap M0-M5 doc sync) when the section
outgrew that file's size budget; conventions unchanged. The Go implementation never
had a SQL data plane, so every item here is a Rust-vs-**MySQL** contract. Module map:
`agents/rust/sql.md`; feature summary: `features/sql-dataplane.md`; program record:
`plans/2026-10-06-mysql-gap/` + `features/changelog/2026-10-06/mysql-m*.md`.

## SQL data plane (MySQL wire, Rust-only)

The Rust tree adds a SQL data plane the Go implementation never had. Summary of the
contract; module map lives in `agents/rust/sql.md`.

- **Access**: `mysql_bind` listener (opensrv-mysql; native-password only, `mysql_user`/
  `mysql_password` from config; any other account is rejected at handshake). `USE db`
  sets the session default database, validated against the known set (`rdb` — the
  implicit default, case-insensitive; anything else fails with MySQL 1049 "Unknown
  database 'x'"; a prepared USE rejects 1235). `DATABASE()` and `SHOW DATABASES`
  reflect it, and cosmetic SET
  (`sql_mode`, `wait_timeout`, ...) are tolerated no-ops; SET statements
  that change session/transaction semantics (autocommit, NAMES, TIME_ZONE, ROLE, ...)
  are REJECTED loudly (MySQL 1235) rather than silently ignored. `SET [SESSION]
  TRANSACTION ISOLATION LEVEL ...` is accepted and echoed per session by
  `@@transaction_isolation`/`@@tx_isolation` (default `REPEATABLE-READ`, MySQL's
  default — and factually the engine's only isolation, since snapshot reads are
  repeatable); the engine never changes behavior on it. `SELECT @@var` is intercepted
  server-side.
- **MVCC rows**: physical key `<slot>/ 0x20 table_id(BE u32) pk_key ts(BE !ts)` — newest
  version first per pk; value = header (0x01 live, 0x00 tombstone, 0x02 2PC-prepared) +
  null bitmap + typed payloads. Slot = `crc16(table_id BE ++ pk_key) % 16384` (same 16384
  slot space as RESP; SQL is not subject to RESP MOVED — routing is node-internal).
- **Timestamps**: node-local atomic oracle when the cluster is not ready; once
  `CLUSTER INIT` lands, block allocation through the raft leader (`sql_ts_cursor`,
  HTTP `/sql/ts?n=` on the leader, 4096-ts blocks, cursor persisted via raft BEFORE a
  block is served). `CLUSTER INIT` itself seeds the leader's binds into the raft
  `sql_nodes` registry through a second apply awaited inside the same `+done` reply
  window (region-metadata-style: peers resolve the ts authority the moment the FSM
  entry replicates), and the registration loop fast-polls (250ms) the `cluster_ready`
  edge. Intentional deviation (TSO discipline): a commit whose write set spans remote
  slot owners (2PC) FAILS FAST with MySQL 1213 (retryable) when the ts authority
  cannot lease a block above the write frontier — it never stamps locally-bumped GAP
  ranges, because no later cursor ride can cover them and newest-ts-wins would bury
  the write silently. Purely local writes keep the degraded fallback above the last
  known global watermark (monotonicity over availability of strict ordering); a
  same-node refill re-anchors them.
- **Transactions**: `BEGIN`/`COMMIT`/`ROLLBACK` snapshot isolation — reads pinned at the
  txn read_ts (registered with the oracle), writes staged in a per-session write set,
  first-committer-wins write-write validation (MySQL error 1213). DDL inside a txn is
  rejected. Disconnect rolls back. Autocommit statements skip staging (single batch).
  `SAVEPOINT`/`ROLLBACK TO`/`RELEASE SAVEPOINT` operate on the staged write set (a bare
  SAVEPOINT opens an implicit txn): a marker snapshots the whole write map + append-buffer
  lengths + latches held at that moment; `ROLLBACK TO` restores that state, keeps the
  marker (repeatable) and pre-marker latches, and releases post-marker latches with the
  undone writes; `RELEASE` drops the marker and every later one; a reused name shadows
  (case-insensitive, latest wins); unknown names are 1305.
  One transaction writes ONE engine: staging a row-store write after a columnar append
  (or vice versa) is rejected at the statement (MySQL 1235, "a transaction cannot mix
  row-store and columnar writes"); mixed reads across engines remain legal.
- **DDL atomicity**: a DDL statement's table-id allocation and its catalog mutations
  (table/index entries, schema, CREATE INDEX backfill) are decided inside ONE raft
  write-guard window (`catalog_txn`/`DdlPlan`) and applied together, so concurrent
  `CREATE TABLE`s across sessions can never collide on table ids — the loser observes
  the winner's committed name and fails with 1050 (table exists), not a duplicate id.
  A plan that drained no mutations is a no-op (`changed` flag), which keeps backfill
  from being skipped on re-parse paths.
- **DDL & session surface** (MySQL-gap M4): TRUNCATE TABLE keeps the schema byte-for-
  byte but allocates a FRESH table_id and tombstones the old one — physically DROP +
  same-definition re-CREATE, so ONE raft decision truncates cluster-wide (rows and
  secondary/unique entries are keyed by table_id and become unreachable immediately;
  MVCC GC reclaims them in the background; the AUTO_INCREMENT counter resets to 1 in
  the same window); rejected inside a txn (1235), never rollbackable. RENAME TABLE
  (and `ALTER TABLE ... RENAME [TO|AS]`) is a catalog-only rename — table_id and the
  physical key encoding are untouched (data/index zero-copy) and the
  `sql_sequence/<name>` counter moves verbatim (auto-increment CONTINUES across
  renames, possibly above the reserved batch — a MySQL-style gap accepted); the old
  name gets an id-less `""` tombstone (NEVER a dropped-id entry — the id stays live
  under the new name, so background GC cannot eat the renamed table) and 1146s immediately, including re-EXECUTE of prepared statements against it
  (execute re-parses the catalog, so it errors cleanly instead of hanging); rejects:
  occupied target 1050 (case-insensitive compare; case-only renames allowed), missing
  source 1146, multi-pair and cross-db forms 1235. `ALTER TABLE ADD [UNIQUE] INDEX` /
  `DROP INDEX`, `CREATE [UNIQUE] INDEX`, `DROP INDEX`, and inline `KEY`/`UNIQUE KEY`
  in CREATE TABLE all converge on the same index executor as CREATE-TIME indexes
  (still single-column per index — composite/prefix reject 1235, P2; two indexes
  sharing one column sweep each other's entries); every other ALTER operation names
  its "P2 deferred" refusal loudly. SHOW CREATE TABLE renders deterministic MySQL-
  style DDL from the schema (round-trips into an equivalent schema; ENGINE= reports
  InnoDB for row tables, columnar for columnar tables); SHOW DATABASES lists the
  implicit `rdb` plus the USE target (single-db model); `SHOW [GLOBAL|SESSION]
  VARIABLES [LIKE 'pat']` shares the 25-entry sysvar table with @@-queries — LIKE is
  case-insensitive with `%`/`_` wildcards HERE while data LIKE stays byte-wise, and a
  WHERE filter rejects (1235); SHOW STATUS answers only honest counters (`Uptime`),
  never fabricated load numbers. DATABASE()/SCHEMA()/USER()/CURRENT_USER()/
  SESSION_USER()/CONNECTION_ID() bind once per execution at the executor entry (a
  PREPARE before USE re-reads the new database on every EXECUTE; one snapshot per
  statement), keeping the expression evaluator session-free; `SessionInfo`
  (user, connection id) is threaded from the handshake through `SqlSession`; ids come
  from a per-process atomic counter seeded with epoch seconds (epoch + seq, wrapping,
  skipping 0, nothing persisted — a restart >= 1s apart never re-issues an id).
- **Locking reads**: `SELECT ... FOR UPDATE / FOR SHARE [OF tbl]` latches the matched
  (post-filter) rows in a node-local registry keyed `(table_id, pk)`. FOR UPDATE is
  exclusive, FOR SHARE composes; re-acquiring with the same owner — including a FOR
  SHARE -> FOR UPDATE upgrade inside one txn — is a no-op (MySQL own-lock upgrade).
  Acquisition is all-or-nothing per statement and conflicts fail FAST with MySQL 1205
  ("Lock wait timeout exceeded; try restarting transaction"): rdb never blocks, has no
  lock-timeout knob and no deadlock detection, and `NOWAIT`/`SKIP LOCKED` are rejected
  (1235). DML writes (`INSERT`/`UPDATE`/`DELETE` and `COMMIT`) enforce
  `latch::check_write_conflict` against active row latches held by other owners (failing
  fast with 1205). Explicit-txn latches release at COMMIT/ROLLBACK; autocommit locking reads are
  ephemeral (released at statement end). Multi-node clusters veto the statement (1235):
  latches are process-local and the gather path cannot lock remote bands — the statement
  is refused rather than silently degraded.
- **Secondary indexes**: `0x21` secondary (`slot/ 0x21 table_id col_pos key(val) pk`), `0x22`
  unique (`slot/ 0x22 table_id col_pos key(val)` -> pk). Index slot = `crc16(table_id ++
  col_pos)` so one index is contiguous in one slot band. NULLs unindexed. Unique is
  enforced at write/commit (1062); `CREATE UNIQUE INDEX` pre-checks existing rows (a race
  window vs concurrent writers is accepted and documented in-code). Single-column only.
- **AUTO_INCREMENT**: one integer pk column per table, and that column must be the
  entire (single-column) pk — a composite pk containing the auto column rejects with
  MySQL 1075. The counter is
  raft-replicated catalog state (`sql_sequence/<table>` = decimal next value; seeded at 1
  by CREATE, cleared by DROP), so ids survive restarts and leadership changes. Allocation
  is a serialized leader-only read-modify-write (same raft write guard as DDL — a
  non-leader INSERT that must allocate ids fails with "AUTO_INCREMENT allocation requires
  the raft leader"). Missing column / NULL / 0 auto-assign (MySQL default sql_mode: 0
  means auto); an explicit value >= the running floor bumps the floor to value+1
  immediately (later rows of the same statement continue above it); below-floor and
  non-positive explicit values are kept verbatim (except 0). Every auto-allocating
  statement reserves a batch of 64 ids ahead (gaps accepted, like MySQL); explicit-only
  statements persist exactly value+1. `LAST_INSERT_ID()` returns the first id the
  connection auto-generated and `LAST_INSERT_ID(n)` sets-and-returns n; execution wraps
  each statement in a per-session `tokio::task_local!` cell synced with
  `SqlSession::last_insert_id` (2026-12-09 WP5 `b7c729e`, resolving the earlier
  process-wide mirror deviation so concurrent connections are isolated).
  `LAST_INSERT_ID()` result metadata is BIGINT, like MySQL. The OK packet of a
  statement that ran an INSERT carries the session's last-insert-id in its
  `last_insert_id` field; every non-INSERT statement's OK packet carries 0 (resultset
  terminators do too — do not read the value after a SELECT).
- **Temporal types**: `DATE` = days since epoch (i64), `DATETIME`/`TIMESTAMP` =
  microseconds (i64); TIMESTAMP is a plain DATETIME alias (no time-zone semantics) and
  `(fsp)` is parsed and ignored (full microsecond precision; the fraction renders only
  when nonzero). Literals accept canonical `YYYY-MM-DD[ HH:MM:SS[.ffffff]]` and compact
  digit-only forms, plus MySQL's loose 1–2 digit month/day (`'2020-1-1'` works) with
  fraction digits beyond 6 truncating; Str <-> temporal coercion applies at write and in comparisons, and
  an Int compares as the compact numeric value. Garbage (and the MySQL zero date
  `'0000-00-00'`, which is unrepresentable) rejects the whole statement loudly with
  "Incorrect DATE value: '...'" with MySQL's own errno 1292. No temporal
  arithmetic; SUM/AVG over temporal is NULL. `NOW()`/`CURRENT_TIMESTAMP()`/`CURDATE()`
  are typed functions. Wire: text results are canonical strings; the binary protocol
  emits MYSQL_TYPE_DATE (4-byte) and MYSQL_TYPE_DATETIME (7/11-byte) cells and accepts
  string or binary date/datetime statement parameters (TIME stays 1235).
  Storage codec tags `0x06` (Date) / `0x07` (DateTime) appear in payloads and index
  keys. Rollout gate: SqlType travels in the catalog JSON, columnar segment
  footers/meta, and the ColumnarRows RPC — mixed-version clusters cannot decode a new
  catalog/segment/RPC, so nodes upgrade together.
- **Decimal type**: `DECIMAL(p,s)` / `NUMERIC(p,s)`, p 1..=38, s <= p, i128 fixed-point
  mantissa (effective digits are bounded by i128, not p). Literals and prepared
  parameters parse exactly — never through double. Arithmetic is exact: `+`/`-` align to
  the coarser scale, `*` multiplies mantissae and adds scales, `%` aligns, all checked
  (overflow is loud); `/` is MySQL-style long division — quotient at dividend
  scale+4 (`div_precision_increment=4`), remainder rounded half away from zero; any
  DOUBLE operand coarsens the whole expression to double. `Int / Int` stays INTEGER
  division — MySQL's `/` returns a decimal quotient (known divergence, listed with the
  SQL dataplane limitations); a decimal quotient needs a DECIMAL operand on either side. Decimal/Decimal (cross-scale)
  and Decimal/Int comparisons are exact in i128; comparisons against DOUBLE/strings go
  through f64/parse (explicit downgrade). `SUM(decimal)` stays DECIMAL at the column
  scale; `AVG` divides the exact sum at scale+4 — `AVG(int)` types as DECIMAL(38,4),
  `AVG(decimal)` as DECIMAL(38, scale+4); result-column metadata for decimal
  arithmetic/aggregates is MYSQL_TYPE_NEWDECIMAL (mislabeling them DOUBLE once made SDKs
  read the exact cell "0.60" as 0.6 and the binary encoder reject the cells — fixed).
  Writes coerce to the column scale (half away from zero); an integer part wider than
  p-s rejects the statement with MySQL 1292. Wire type is MYSQL_TYPE_NEWDECIMAL (text
  cells are canonical fixed-point strings). Storage codec tag `0x08` (payload and
  order-preserving fixed-width key encoding — byte order equals value order, negatives
  included — so DECIMAL columns take secondary/unique indexes and ORDER BY). Trims
  (1235, loud): a DECIMAL column cannot be a primary key (single-column pks too), and
  DECIMAL columns are rejected on columnar tables (segment pages have no decimal
  encoding).
- **Composite primary keys**: `PRIMARY KEY(a,b,...)` is accepted. Column types are
  narrowed to what concatenates unambiguously in an order-preserving key: TINYINT/
  SMALLINT/INT/BIGINT (all engine-internal Int), VARCHAR, DATE, DATETIME — BOOL,
  DOUBLE, BLOB and DECIMAL reject with 1235. Multi-column pks encode as the
  declaration-ordered concatenation of per-column key codecs (var-length components
  NUL-escape 0x00 -> 0x00 0xFF and terminate with 0x00, so the split is unique and byte
  order equals tuple order); secondary/unique index entries, 2PC write sets, locking-read
  latches and row probes all carry the full pk tuple. AUTO_INCREMENT must still be the
  ENTIRE single-column pk: a composite pk containing the auto column rejects with MySQL
  1075. Catalog shape: `TableSchema.pk` widened String -> Vec<String>, serialized as an
  array; old catalog JSON that carried the bare string `"pk":"id"` deserializes as the
  one-element vector (`de_string_or_vec`), and the new DECIMAL `SqlType` variant is
  additive — old binaries simply never see either (they cannot decode the new shape),
  which is exactly the co-upgrade gate above: mixed-version clusters are unsupported,
  nodes upgrade together in one batch. Rehearsal evidence:
  `scrtips/e2e_scenarios/upgrade_rehearsal.sh` (stop-the-world c22ff37 -> HEAD swap,
  94 assertions, run twice) — see `scrtips/e2e_scenarios/RESULTS.md`.
- **Local ts floor (single-node durability)**: every durable batch that stamps MVCC
  records also stamps ONE store-reserved key `\x00sql_ts_floor` (the batch's highest ts,
  riding the batch's existing fsync — no extra write); boot replays it into the oracle
  (`advance_to`, on both the normal and backup listener paths), so a kill -9 restart can
  never run the clock backwards (a backwards clock makes every previously committed row
  invisible and shadows same-pk rewrites with stale higher-ts versions). The key has no
  `"N/"` slot prefix and classifies as Foreign: FLUSHDB preserves it and DBSIZE/INFO
  never count it. In-place upgrade from a pre-floor binary: when the key is ABSENT, the
  first boot runs ONE full-keyspace scan (row-version keys with a crc16 slot
  cross-check, plus columnar segment commit_ts from the 0x23 metas), takes the max ts
  and stamps the key immediately — no later boot ever scans again (fresh stores return
  instantly). A mid-scan iterator error keeps the partial max (still a floor) and logs.
  Cluster mode is fenced by the raft-replicated `sql_ts_cursor` either way; the floor
  is the single-machine equivalent and also covers a cluster node's local writes before
  the cluster forms.
- **Planner**: sargable `=`/`IN`/`BETWEEN` on an indexed column -> pk lookup (>1000 pks or
  no index -> SeqScan). In cluster mode the index path is disabled (v1) and EXPLAIN shows
  `Gather(bands=N)` over `SeqScan`.
- **Query language**: `UNION [ALL]` / `INTERSECT [DISTINCT|ALL]` / `EXCEPT [DISTINCT|ALL]`
  over SELECTs (column arity checked, INT|DOUBLE columns widen to DOUBLE, DISTINCT
  dedups with NULLs equal, ALL is multiset min / subtraction, result names from the
  left operand; INTERSECT binds tighter than UNION/EXCEPT and same-precedence chains
  fold left — standard SQL), non-recursive `WITH` CTEs (case-insensitive, later
  definitions shadow, optional column alias list), derived tables
  (`FROM (SELECT ...) alias`), scalar / `IN` / `EXISTS` subqueries — uncorrelated ones
  hoist and materialize before execution, correlated ones run a defer-then-bind second
  pass once the outer FROM is materialized (outer references substituted as literals
  per DISTINCT outer key, memoized; evaluation itself stays storage-free: an empty
  scalar is NULL, >1 rows is a 1242-style error, `NOT IN` over an empty member set
  keeps every row and is never true once a NULL member appears) — and FROM-less SELECT
  (`SELECT 1`) / `FROM DUAL` are supported; every operand runs through the normal
  pipeline, so in a ready cluster each operand gathers cluster-wide before the
  coordinator composes. Trailing ORDER BY (ordinals allowed)/LIMIT/OFFSET apply to the
  whole compound. ORDER BY / GROUP BY bare unsigned integers are 1-based output-column
  ordinals (out-of-range / 0 -> MySQL 1054 wording; an ordinal pointing into a `*` or
  `?` projection is a loud 1235; `'1'`, `-1`, `1+1` stay constant keys), and ORDER BY /
  HAVING bare identifiers resolve SELECT aliases first (case-insensitive, the alias
  beats a same-named FROM column, no chained substitution) before FROM scope (unknown
  -> 1054); GROUP BY bare identifiers do the inverse — the FROM column wins and the
  SELECT alias is only a fallback. `LIMIT ?` / `OFFSET ?` placeholders are validated at bind time
  (non-negative integer, else 1064 — prepare does not check; the binary protocol binds
  limit-then-offset, the text order of `LIMIT ? OFFSET ?`). The ambiguous comma form
  `LIMIT ?, ?` with TWO placeholders is a loud 1064 (its text order is offset-first,
  which the shared limit-then-offset binder would silently swap); single-placeholder
  comma forms (`LIMIT ?, 5` / `LIMIT 5, ?`) bind positionally and stay supported. Loudly rejected (MySQL 1235): MINUS, `BY NAME` set quantifiers,
  `WITH RECURSIVE`, LATERAL derived tables, derived tables without an alias, correlated
  subqueries in JOIN conditions, outer references inside derived-table bodies, and the
  two-placeholder `LIMIT ?, ?` comma form (bind-order ambiguity — see LIMIT above);
  skip-level outer references honestly name the unbindable column (1054). Expressions
  follow SQL three-valued logic:
  comparisons with NULL yield NULL, `NOT NULL` is NULL, and `IN`/`NOT IN` short-circuit
  on the first equality hit, otherwise return NULL once any NULL operand was seen
  (`2 IN (NULL, 1)` is NULL, not FALSE — as in MySQL). Scalar `length()` counts BYTES
  while `char_length()` counts characters.
- **Expressions & functions** (MySQL-gap M1): 51 scalar function entries (incl.
  aliases) behind a pure family dispatch `control -> string -> numeric -> datetime`
  (`exec/func/`, no registry state): strings CONCAT/CONCAT_WS/SUBSTRING/LEFT/RIGHT/
  LPAD/RPAD/REPEAT (exact result byte length pre-checked against the 1<<24 wire
  cap — over -> NULL, no allocation)/LOCATE (NULL-first)/INSTR/POSITION/REPLACE/TRIM
  (no-remstr forms default to ' ')/REVERSE/HEX/UNHEX/UPPER/LOWER/LENGTH/CHAR_LENGTH; numerics ROUND (exact half-away-from-zero on DECIMAL incl.
  negative-digit scaling, f64 on Double)/CEIL/CEILING/FLOOR (call AND keyword forms;
  the `TO <unit>` form rejects)/TRUNCATE/MOD/POW/POWER/SQRT (SQRT negative -> NULL; POW exponent outside
  [-30, 30] or non-finite result -> NULL — never a clamped wrong value)/SIGN/
  GREATEST/LEAST/ABS; datetimes DATE/YEAR/MONTH/DAY/DAYOFMONTH/HOUR/MINUTE/SECOND
  (malformed spelling -> NULL)/DATE_ADD/DATE_SUB/ADDDATE/SUBDATE (INTERVAL units
  YEAR..MICROSECOND with month/leap-day clamping; time units promote DATE to DATETIME;
  the `d +/- INTERVAL n unit` operator form works too)/DATEDIFF/DATE_FORMAT/
  UNIX_TIMESTAMP/FROM_UNIXTIME/NOW/SYSDATE/CURDATE/CURTIME; control IF/IFNULL/NULLIF/
  COALESCE (lazy — untaken branches never evaluate)/VERSION/LAST_INSERT_ID. Plus
  searched and simple CASE (short-circuit, NULL never matches), CAST/CONVERT
  (`CONVERT ... USING` only utf8/utf8mb4), 9 new operators — `<=>`, REGEXP/RLIKE,
  `& | ^ << >>` (u64 semantics: negatives shift as two's-complement words, shift >= 64
  -> 0, no masking), logical XOR — and the GROUP_CONCAT aggregate ([DISTINCT] expr
  [SEPARATOR s], several args concatenate): skips NULLs, defaults to `,`, joins in
  first-seen-per-group order (an all-NULL group is the empty string); the inner
  ORDER BY form rejects (1235, P2). Arity is checked at PREPARE against a signature
  table (MySQL 1582 wording). Result-column metadata comes from a pure name->SqlType
  table (CHAR_LENGTH->LONGLONG, ROUND(DECIMAL)->NEWDECIMAL(d), NOW->DATETIME,
  CURDATE->DATE, UNHEX->BLOB, ...). Intentional deviations: comparisons, LIKE, and
  REGEXP are byte-wise case-sensitive with NO collation (MySQL's default utf8mb4 is
  case-insensitive) and REGEXP speaks the Rust `regex` dialect (no backreferences/
  lookaround); clock functions run UTC with no session time zone; GREATEST/LEAST
  reject mixed string/numeric arguments and ROUND/SIGN reject string arguments loudly
  (MySQL would attempt implicit casts).
- **Column metadata**: column definitions (SHOW COLUMNS and the wire protocol) carry
  NOT_NULL_FLAG / PRI_KEY_FLAG from `ColMeta.nullable`/`ColMeta.primary`; a
  DUPLICATE-model schema-only pk gets no key flag.
- **DML conflict paths** (MySQL-gap M2): `INSERT ... ON DUPLICATE KEY UPDATE` reports
  MySQL's affected rows 1/2/0 (insert / conflicting row changed / identical — the
  whole row is compared before any write; multi-row statements accumulate, e.g.
  [new, changed, identical] -> 3). Inside assignments a bare column reads the EXISTING
  row while `VALUES(col)` reads the INCOMING row (`c = c + VALUES(c)` works) and
  columns absent from the assignment list keep the existing row's value; `VALUES()` is
  legal only there (1064 in the INSERT tuple, 1235 elsewhere). The conflict snapshot
  is taken purely before anything lands (autocommit: frontier-synced now; txn: pinned
  read_ts merged with the txn's staged writes), probed pk-first then unique indexes in
  column order; per-unique-index value->owner maps are maintained as a live overlay
  (every decided write releases/releases-and-claims its entries), so later rows of one
  statement see earlier rows' effects exactly — a unique value freed by an earlier
  ODKU/REPLACE row no longer conflicts, an ODKU/REPLACE that moves the pk onto another
  live row fails with 1062 (plain `UPDATE` moving the pk onto a live row does too);
  an ODKU that changes the pk itself migrates row + index entries in the same write.
  REPLACE deletes the pk plus every unique-index hit (deduped) then
  inserts — affected = deletions + 1. `INSERT ... SELECT` materializes the source
  under one snapshot before any write (same-table read sees the pre-statement
  snapshot; in cluster the SELECT gathers once and the row writes go 2PC — it works
  everywhere ODKU/REPLACE do not). `INSERT ... SET` normalizes to a named single-row
  VALUES. AUTO_INCREMENT ids are allocated for every incoming row BEFORE the conflict
  decision, so an ODKU update branch still burns ids (MySQL's gap semantics). Columnar
  tables reject ODKU/REPLACE/INSERT..SELECT with 1235 (append-only, same gate as
  UPDATE/DELETE). Cluster mode rejects ODKU/REPLACE loudly — see the MySQL-gap ledger
  below. `UPDATE`/`DELETE` take trailing ORDER BY plus `LIMIT <n|?>` (a single value,
  no OFFSET); their `?` placeholders bind in statement text order
  SET -> WHERE -> ORDER BY -> LIMIT.
- **2PC writes**: any node accepts DML; the coordinator groups the pre-encoded batch by
  slot-band owner, PREPAREs (0x02 headers + unique entries + durable participant marker,
  one atomic RocksDB batch per participant), durably records the decision, then DECIDEs
  (commit flips 0x02->0x01 + applies secondary index entries; abort deletes). A commit
  whose outcome cannot be persisted fails CLOSED: no Decide leaves the coordinator
  (best-effort abort broadcast instead) and the client gets a retryable WriteConflict.
  In-doubt markers resolve via `/sql2pc/status?id=` on the coordinator, presumed-abort
  after a 60s lease; the answer carries ONLY the requesting node's mapped index ops
  (outcome records map ops per node -- a participant under its own bind; `own_ops` is
  local-replay state and never crosses the wire). Readers never see 0x02 rows.
- **Scatter-gather reads**: single-table scans fan out per slot band over the internal
  `sql_rpc_bind` TCP protocol (length-prefixed JSON), merged at the coordinator and then
  filtered/ordered/aggregated there. A dead band owner fails the query loudly (no partial
  results). JOINs materialize every side gather-aware (row tables per band, columnar tables
  to every member; `Gather(join)` in EXPLAIN) and run the shared nested loop on the
  coordinator -- a join silently reading only the local node's slice was a correctness bug
  and is fixed. Index paths stay local-only (v1).
- **GC**: a 30s sweep deletes versions at or below the oracle watermark except each pk's
  newest (live) anchor; tombstone anchors take their whole prefix with them. Prepared
  (0x02) versions are never swept. DROPPED tables are reclaimed too: every node's sweep
  reads the raft catalog's dropped-id set (ids retire under id-keyed side entries
  `sql_dropped/<id>`; the name-keyed tombstone is an id-less `""` so a same-name
  recreate — TRUNCATE's Drop+Put, DROP+re-CREATE — can never erase the record, and
  RENAME's old-name tombstone never marks the still-live id as dropped; pre-upgrade
  decimal-valued tombstones are still honored) and deletes ALL versions and
  `0x21`/`0x22` index entries of those ids —
  ids are never reused (allocation is max(live, dropped)+1, monotone across restarts),
  so a recreated table can never alias orphaned rows and the bytes are pure garbage.
- **MySQL-gap deviation ledger** (2026-10-06, M0-M5 — intentional deviations, marked):
  (1) a plain INSERT hitting a duplicate pk silently upserts (last-writer-wins — the
  StarRocks PRIMARY KEY import path depends on it) where MySQL reports 1062; ODKU and
  REPLACE are the explicit conflict paths and unique-index hits still reject 1062;
  (2) comparisons/LIKE/REGEXP are byte-wise case-sensitive, no collation; (3) `Int /
  Int` stays integer division (MySQL's `/` yields a decimal quotient — a DECIMAL
  operand on either side gives the decimal path); (4) ODKU and REPLACE — including
  ODKU on an INSERT..SELECT — are loudly rejected with 1235 ("not supported in
  cluster mode") from EVERY node whenever the write would go 2PC
  (`cluster_spans_remote`): the conflict decision needs the existing row and the coordinator-local
  snapshot cannot see remote slot owners; a correct cluster conflict read is a
  per-key gather before 2PC, beyond the point-read RPC budget (plan decision 1b —
  single-node and single-band-cluster writes are unaffected, plain INSERT..SELECT
  stays available); (5) GROUP_CONCAT has no inner ORDER BY. Deferred on purpose (P2,
  tracked in `plans/2026-10-06-mysql-gap/gap-matrix.md`): composite/prefix secondary
  indexes, ALTER ADD/MODIFY/DROP COLUMN (schema migration is its own project), WITH
  RECURSIVE, window functions, KILL, multi-statement batches. Protocol follow-up
  CLOSED (2026-10-08, was the M5 open follow-up — see
  `features/changelog/2026-10-08/mysql-m5-prepared-numeric-bind.md`): the prepared
  binary protocol is type-tagged by the announced column while the static result
  typing is best-effort (a `?` placeholder types as VAR_STRING until EXECUTE binds),
  so a runtime cell can disagree with the promised column. Such cells now encode IN
  the announced column's wire form wherever a faithful spelling exists
  (`src/sql/front/conv_bin.rs` compatible coercion: a numeric bound into a
  text-typed placeholder column ships as its canonical text, byte-identical to the
  text protocol; numerics into DOUBLE/FLOAT, Date<->DateTime cross forms, integer
  width narrowing likewise). A combination with no faithful spelling (e.g. a string
  cell against a numeric column, NULL against an announced NOT NULL column) is
  pre-flighted before the resultset starts and answers a loud 1292 ERR packet —
  the connection survives instead of dying on a mid-row encoder io error.
- **Numeric overflow & integer widths** (2026-10-07, mysql-hardening H0 review 问五 —
  intentional deviations, marked; numbering continues the ledger above): (6) integer
  overflow travels the WRONG error channel: engine integer arithmetic — Add/Sub/Mul/
  Neg/ABS, integer `SUM`, and `MIN / -1` — is fully checked and errors LOUDLY with
  MySQL-1690 WORDING ("BIGINT value is out of range in '...'"), but the wire errno/
  SQLSTATE ride the 1292 / 22007 channel (ER_TRUNCATED_WRONG_VALUE) instead of
  MySQL's 1690 / 22003 — clients keying on errno will misclassify the error;
  (7) `SUM(decimal)` mantissa overflow rejects with 1235 (NotSupported, "decimal SUM
  overflow") instead of MySQL's out-of-range wording; (8) `SUM(double)` may saturate
  to ±inf silently (the f64 path has no loud overflow check); (9) integer column
  types — ALL widths TINYINT/SMALLINT/INT/BIGINT — collapse to ONE signed 64-bit
  engine Int: declared display width and per-width ranges are not enforced (a
  TINYINT column silently stores 200), and UNSIGNED integer column types (e.g.
  BIGINT UNSIGNED) are rejected LOUDLY with 1235 at CREATE TABLE (sqlparser's
  Unsigned variants fall to the unsupported catch-all), so there is no unsigned
  domain anywhere — the silent part is only the width collapse, the UNSIGNED trim
  is an explicit reject.


## Vector capability & deviations (VECTOR type, functions, KNN, ANN — 2026-11-02)

MySQL-face only, modeled on libsql's reference behavior (turso pin d8bc862d) where
MySQL 9.0's own semantics are unverified. Full decision ledger: `plans/2026-11-02-turso-ref/`.

- **Type & literals** — `VECTOR(N)`, N in 1..=4096 (MySQL's exact cap unverified; narrowed
  to the SQ8/SPANN pipeline's limit — deviation (a) below). Literals are text `'[x,y,...]'`;
  element whitespace is stripped and concatenated (`'[1 2]'` = one element `12`, libsql
  behavior); `inf`/`nan` spellings rejected; overflow to ±Inf accepted; `'[]'` rejected
  (dims ≥ 1); dim mismatch at INSERT/compare → 1292. `DESCRIBE` renders lowercase
  `vector(3)`.
- **Functions** — `STRING_TO_VECTOR`/`TO_VECTOR` (aliases), `VECTOR_TO_STRING`/`VEC_TO_TEXT`
  (aliases), `VECTOR_DIM` (also accepts vector literals). Rendering is f32
  shortest-round-trip text (`[1,2,3]`, no forced `.0`). No libsql-only surface
  (`vector()`, `vector_distance_cos`, `vector_top_k` TVF, blob literals, `FLOAT32(N)`).
- **KNN** — exact via `ORDER BY DISTANCE(v, q, 'cosine'|'euclidean'|'dot') [ASC] LIMIT k`
  (3-arg form only). `dot` = NEGATED inner product (HeatWave convention — larger inner
  product sorts first). Cosine with a zero vector yields distance 1.0 (rdb `vecmath`
  semantics; libsql yields NaN). VECTOR columns are never pk and never a b-tree index
  key (plain `CREATE INDEX` on a VECTOR column rejects; use VECTOR INDEX below).
- **ANN (P4)** — `CREATE [IF NOT EXISTS] VECTOR INDEX n ON t (col) [WITH (METRIC
  'cosine'|'euclidean'|'dot', NPROBE n)]` and `DROP INDEX n ON t` (non-standard DDL,
  SQL-ecosystem-external like libsql's own `libsql_vector_idx`). Implementation: k-means
  (seed 7, 8 iters, centroid count = clamp(isqrt(rows),1,64)) + SQ8-quantized postings
  per centroid; probe ranks centroids, opens `nprobe` partitions (default 4), SQ8 coarse
  ranking into a shortlist capped at max(4·window, window+16), then re-reads candidate
  rows by pk (`rows_by_pks`) so MVCC visibility adjudicates exactly like a scan.
  DML maintains the index synchronously in the same write batch (libsql's same-transaction
  discipline). A query takes the ANN path only when the KNN shape matches AND the index
  metric literal matches; everything else falls back to the exact scan.

### Vector deviation ledger (a)–(j) + ANN

- (a) dim cap 4096 (MySQL's suspected 16383 unverified) — deliberate narrowing.
- (b) wire: VECTOR returns as `MYSQL_TYPE_VAR_STRING` text `'[..]'`; binary protocol
  `MYSQL_TYPE_VECTOR` (242?) never emitted.
- (c) VECTOR not pk / not b-tree-indexable (MySQL-aligned restriction; rdb errno/wording
  may differ: dup index → 1062, unknown column → 1054, non-VECTOR column → 1235).
- (d) `'[]'` rejected (libsql accepts dims=0; MySQL unverified).
- (e) inf/nan literals rejected; ±Inf overflow accepted (MySQL unverified).
- (f) element whitespace stripping (`'[1 2]'` = `[12]`), libsql behavior.
- (g) `dot` = negated inner product (HeatWave convention; flip on real-MySQL verification).
- (h) cosine of zero vector = 1.0 (libsql = NaN).
- (i) no libsql function surface / TVF / blob vectors — MySQL shape only.
- (j) ANN DDL is non-standard `CREATE VECTOR INDEX` (replaces libsql's
  `CREATE INDEX ... (libsql_vector_idx(...))`); decided by plan 02.
- ANN deviations: **approximate recall** (shortlist truncation may drop true neighbors;
  tested parity only on cluster-separable data); **local-batch backfill/drop** — the
  build runs as a leader-local WriteBatch (`batch_write_async`), not the distributed
  2PC route `backfill_index` uses (multi-node deployments must build per node until a
  distributed backfill lands); postings are read-modify-write state, so DML
  transitions, backfill, and the drop sweep serialize per index through the node's
  key latches (`vector::lock_schema_indexes`) — no lost entries under concurrent
  writers, but also no cross-node coordination; **NPROBE is DDL-fixed** (no runtime hint); EXPLAIN has
  no dedicated ANN line (the access annotation lives in the access line only).
  Turso posture: "usable" there = exact KNN + the full function family (parity
  e2e'd, `turso_vector_e2e`); ANN DDL stays 1235 on turso as an explicit
  non-goal (rocks carries SQ8/SPANN; a turso-side ANN is its own plan); vector
  blobs also cross the file-level SQLite channel per ledger (z3).

## turso engine (turso-engine feature, 2026-11-09)

A second, embedded SQL engine behind the same MySQL wire frontend: the pure-Rust
`tursodatabase/turso` crate pinned `=0.9.0-pre.2` (pre-1.0 API churn — upgrades are a
dedicated mini-plan), SQLite file-format compatible (files + dialect + C API,
tracking SQLite 3.50.4). Compiled in via cargo feature `turso-engine` (member of
`full`), then runtime-gated by conf `turso_engine: true` AND a non-empty
`turso_db_dir` (either key alone changes nothing; feature-less builds and disabled
nodes keep the single-engine behavior bit for bit). Routing key is the session's
logical database NAME: `turso_*` (case-sensitive prefix) rides the embedded engine,
one library file per database (`<turso_db_dir>/<name>.db`, created only by CREATE
DATABASE — USE never auto-creates, unknown names answer 1049); `rdb` and every
non-prefixed name stay on the rocks engine. sqlparser's `CreateDatabase` carries no
ENGINE clause, so the prefix IS the engine marker (deviation (y)). Anything
engine-bound but unimplemented rejects with the uniform 1235 ("... on turso engine
(see COMPAT.sql.md)"). Decisions/research: `plans/2026-11-09-turso-engine/`.

**Cluster exemption** — turso libraries are NODE-LOCAL files: no MVCC chains, no
2PC, no slot routing/MOVED, no raft schema replication. Only a catalog existence
entry (`sql_db/<name>` = `"turso"`, the `sql_sequence/` queue_put_kv precedent,
leader-only) rides raft next to the file; physical rows are as node-local as the
library file itself. One statement can never span engines or libraries: `db.table`
qualified names reject at parse (object names are single-segment, 1235), so a JOIN,
subquery or set operation on a turso session renders wholly against that session's
library — cross-engine or cross-library combinations are therefore a loud 1235,
never silent wrong data answered from the other engine's tables.

### Statement matrix (rocks vs turso)

| Statement surface | rocks | turso | dev |
| --- | --- | --- | --- |
| USE / SHOW DATABASES | `rdb` implicit default (case-insensitive); SHOW DATABASES lists it | USE `turso_x` validates the library file (else 1049, incl. nodes with the engine off); SHOW DATABASES merges `rdb` + every `*.db` stem in `turso_db_dir` | — |
| CREATE / DROP DATABASE | not an object (1235) | `turso_*` only: raft existence entry + library file, 1007/1008 + IF [NOT] EXISTS shapes; non-prefixed name → 1235; DROP `rdb` → 1235 | (y) |
| SHOW TABLES / DESCRIBE / SHOW CREATE TABLE | raft-catalog schema | the library's own sqlite_master / PRAGMA table_info (no shadow schema); SHOW INDEXES → 1235 | (o),(p) |
| CREATE TABLE (types incl. VECTOR(n), AUTO_INCREMENT, inline KEY, UNSIGNED, ENGINE=) | full SqlType set; AUTO_INCREMENT = raft `sql_sequence/` counter | type map BOOL/INT→INTEGER, DOUBLE/**DECIMAL→REAL**, VARCHAR→TEXT, DATE/DATETIME/TIMESTAMP→TEXT, BLOB, `vector(n)` verbatim lowercase (stored BLOB); AUTO_INCREMENT = `INTEGER PRIMARY KEY AUTOINCREMENT` (single int pk only — a bad auto-column definition rejects 1235 where rocks answers MySQL 1075/1063; watermark = engine sequence table); inline KEY/UNIQUE → follow-up CREATE INDEX named `<table>_<name>` (SQLite index names per-library vs MySQL per-table; DROP INDEX drops by name only); UNSIGNED → 1235 on BOTH engines (parse surface); ENGINE=columnar / StarRocks models → 1235 (rocks-only table models), ENGINE=InnoDB etc. ignored | (k) |
| CREATE / DROP INDEX | single-column, per-table scoping | single-column passthrough; per-library name scoping (row above) | — |
| CREATE VECTOR INDEX (ANN) | yes (SQ8/SPANN, P4) | 1235 "exact KNN only; ANN is rocks-engine only" | — |
| SELECT trunk (WHERE / ORDER BY / LIMIT incl. `LIMIT o,n` / aggregates / GROUP BY+HAVING) | yes | yes (IR renderer → SQLite; `LIMIT o,n` normalized to `LIMIT n OFFSET o`); SELECT DISTINCT and locking clauses (FOR UPDATE/FOR SHARE) → 1235; DECIMAL/AVG renderings drift | (k) |
| JOIN / UNION / subquery / CTE | yes | yes (allowlist batch 1, 2026-11-10): JOIN trees INNER/LEFT/RIGHT/FULL OUTER/CROSS with ON or USING (every kind verified executing in turso 0.9.0-pre.2 — RIGHT/FULL are native), expression subqueries `[NOT] IN (SELECT…)`/`[NOT] EXISTS`/scalar `(SELECT…)` (correlation resolved natively), UNION [ALL]/INTERSECT/EXCEPT with the parsed tree shape (parenthesized operands render as a derived-table wrap — SQLite's compound grammar rejects parens), WITH prefixes incl. column aliases and chained CTEs, set-op + trailing ORDER BY/LIMIT; leftover 1235: `INTERSECT ALL`/`EXCEPT ALL` (engine grammar takes ALL on UNION only), derived tables (`FROM (SELECT …)`) | (z1),(z2) |
| INSERT / UPDATE / DELETE / TRUNCATE | full surface (ODKU/REPLACE, INSERT…SELECT, ORDER BY/LIMIT forms) | multi-row literal VALUES + optional column list; ODKU/REPLACE/INSERT…SELECT/UPDATE|DELETE with ORDER BY|LIMIT → 1235; TRUNCATE = DELETE FROM (0 affected) | (l),(m),(n) |
| Transactions (BEGIN/COMMIT/ROLLBACK/SAVEPOINT) | host MVCC txn (`sess.txn`) + SAVEPOINT; DDL in txn rejected 1235 | BEGIN/COMMIT/ROLLBACK passthrough on pinned engine connection; MySQL BEGIN-implies-commit emulated; SAVEPOINT/ROLLBACK TO/RELEASE SAVEPOINT explicitly rejected 1235 (WP6 `85284a3`); DDL in txn native (SQLite semantics) | (t),(v),(w) |
| Prepared statements | IR-stored, params bound then re-executed | same path (params bind into rdb's IR, then the router renders); prepared USE → 1235 on both | — |
| SET TRANSACTION ISOLATION LEVEL | accepted+echoed; engine always snapshot RR | accepted+echoed; engine ignores (SQLite connection-level locking) | (u) |
| Vector functions (STRING_TO_VECTOR / VECTOR_TO_STRING / VECTOR_DIM / DISTANCE cos·euclidean·dot; KNN) | rdb vecmath (f64), exact KNN + ANN | mapped onto turso built-ins (`vector32`/`vector_extract`/`length(vector32())/4`/`vector_distance_{cos,l2}` + sign-flipped dot); exact KNN only; wire text `'[..]'` on both engines; dim/format validated app-side (D6) | (q),(r),(s) |

### turso deviation ledger (k)–(z), (z1)–(z2)

Multi-letter entries continue the single-letter series spreadsheet-style (the file
never used one; (z1)/(z2) keep the suffix inside the turso block's letter space).

- (k) DECIMAL/NUMERIC rides REAL (SQLite has no exact decimals): value formatting
  drifts (`10.50` → `10.5`); AVG over exact ints renders `2.5` where rocks renders
  the decimal `2.5000`.
- (l) no-op UPDATE (`SET x = x`): turso reports MATCHED rows (1); MySQL default and
  rocks report CHANGED (0).
- (m) multi-row INSERT last-insert id: turso reports the LAST rowid (OK packet and
  `LAST_INSERT_ID()` alike — the pinned connection's `last_insert_rowid()`),
  MySQL/rocks report the FIRST generated id (session-isolated since WP5 `b7c729e`). An explicit-id INSERT also echoes that rowid on
  turso where MySQL keeps the previous value.
- (n) TRUNCATE keeps the AUTOINCREMENT watermark (engine sequence table); rocks
  resets the counter to 1 in the truncating raft window.
- (o) SHOW CREATE TABLE returns the sqlite_master `sql` text verbatim (quoted
  identifiers, SQLite spellings), not a MySQL-style rendering.
- (p) DESCRIBE is best-effort: Type = lowercased SQLite declared type (`integer`,
  not `int`); Null = NO for pk columns; Key = PRI or empty (no unique/secondary
  key reporting); Default/Extra minimal. A declared `vector(N)` is re-dimensioned
  from the CREATE TABLE text (turso's table_info normalizes `vector(3)` to bare
  `vector`; the bare spelling survives only when the dim is unrecoverable, e.g.
  odd external files); an externally BLOB-typed vector column shows `blob`.
- (q) DISTANCE 'dot': turso = TRUE inner product (the wrapper flips turso's
  negated simsimd convention); rocks = NEGATED (HeatWave convention, vector ledger
  (g), pending real-MySQL verification) — the same ORDER BY yields mirrored
  orderings and cross-engine value comparison diverges.
- (r) cosine of identical vectors ≈ 1.79e-7 (simsimd f32 accumulation), rocks
  exact 0 — comparisons need an epsilon (e2e uses 1e-6); distance columns are
  f32 on turso vs f64 on rocks.
- (s) unknown DISTANCE metric: turso 1235 ("DISTANCE metric '...' on turso
  engine"), rocks 1292 from its own metric parser.
- (t) DDL inside an open transaction: native on turso (SQLite semantics — the
  host's `sess.txn` DDL guard never sees turso sessions); rejected 1235 on rocks.
- (u) SET TRANSACTION ISOLATION LEVEL on a turso session: accepted and echoed via
  `@@transaction_isolation` but ignored — actual behavior is SQLite
  connection-level locking; the echoed value is a session-side record only.
- (v) USE of a different database inside an open turso transaction → 1235
  ("switching database inside a turso transaction (COMMIT or ROLLBACK first)");
  MySQL allows USE mid-transaction.
- (w) write/write contention between turso sessions: 5s busy-timeout on the
  pinned connection, then 1205 (ER_LOCK_WAIT_TIMEOUT) with the engine's message;
  the read path is WAL-style snapshot isolation — no dirty reads across
  connections (two-connection e2e check).
- (x) read-only libraries are decided by the FILE MODE BITS (`mode & 0o222 == 0`),
  read directly instead of probing with open(2) — a privileged process (root)
  bypasses permission checks and would otherwise keep writing a 0444 library;
  writes against one answer 1290 ("turso database file is read-only: <name>.db").
- (y) `CREATE DATABASE x ENGINE=turso` does not exist (sqlparser's
  CreateDatabase has no ENGINE field): the `turso_` name prefix IS the marker;
  non-prefixed CREATE/DROP DATABASE → 1235 (only `turso_*` exist as explicit
  database objects; `rdb` is implicit).
- (z) NOW() renders `datetime('now')`: UTC on both engines (no session timezone
  exists anywhere), but turso truncates to whole seconds (TEXT) where rocks keeps
  microseconds.
- (z1) `SELECT *` over a `USING` join: turso coalesces the join column (it appears
  once, the MySQL shape) where rocks expands every side column (the join column
  appears twice); bare references to the USING column are likewise unambiguous on
  turso and `1054 ambiguous` on rocks. Projections qualify the column to stay
  engine-portable.
- (z2) `INTERSECT ALL` / `EXCEPT ALL`: rocks answers the multiset semantics
  (min / subtraction); turso 0.9.0-pre.2's grammar takes ALL on UNION only, so
  those two spellings keep the uniform 1235 on turso.
- (z3) file-level interop with stock SQLite is real and e2e'd against the host
  `sqlite3` CLI (version floor tested: 3.37.2; turso's private hrana/sqld wire
  protocol is not part of the contract). Access posture: while the rdb process
  is alive an external stock reader is REFUSED (`SQLITE_BUSY` "database is
  locked", persistent across a 3s busy-timeout — turso runs the WAL with no
  `-shm` file), so the library is writer-exclusive and rdb is the sole writer
  by construction; after rdb exits (graceful SIGTERM or hard kill) stock
  sqlite3 recovers the WAL on open and reads everything MySQL wrote, even
  checkpointing it away. Externally created files adopt via `CREATE DATABASE
  IF NOT EXISTS` (column-type and read-only consequences per (p)/(x)); vector
  blobs cross as raw LE f32 (`hex()` / `X'...'` literals round-trip both
  ways).
- Non-lettered posture notes: UNSIGNED column types reject 1235 on BOTH engines
  (shared parse surface, numbered ledger (9) — unchanged by the second engine);
  the dependency is `default-features = false` (turso's default `mimalloc`
  declares a process-wide `#[global_allocator]`, `fts` is unneeded) so the
  embedded engine can never swap rdb's allocator; the feature rides `full` only.
- Fixed rendering note (2026-11-28, `24d801b`): `IS NULL` / `IS NOT NULL` used to render
  `(x IS) NULL` and fail 1064 on turso (batch-14 #171; see
  `features/changelog/2026-11-27/batch14-defect-closure.md`). Both now render
  `({expr} IS NULL)` / `({expr} IS NOT NULL)` and are e2e'd on both engines with
  identical assertions; `<=>` keeps the uniform 1235 on turso.
- Fixed protocol/DDL note (2026-12-10, E2E closure): column-level `UNIQUE` in
  `CREATE TABLE (... col UNIQUE)` now emits a real inline unique index instead of being
  silently ignored, and the MySQL listener wraps reads in `SinglePacketReader`
  (`src/sql/front/serve.rs`) to neutralize `opensrv-mysql 0.7.0`'s multi-frame UAF on
  pipelined `COM_STMT_CLOSE` + `COM_STMT_PREPARE` traffic.
- Fixed security/rendering note (2026-12-09, WP6 `85284a3`): `Statement::Use` now shares
  `exec::is_known_db` + `validate_db_chars` with `on_init` (blocking `/*comment*/ USE`
  path traversal), `CREATE TABLE IF NOT EXISTS` places `IF NOT EXISTS` before the table
  name, `Expr::Neg` renders `(- (expr))` (preventing `--` SQLite comment injection on
  `-(-1)`), `SAVEPOINT` statements return 1235 on turso sessions, and process caches
  (`DBS` = 256, `table_columns_cache` = 4096, missing tables uncached) are bounded.

## rdb v1.0 · SQLite / Turso / libSQL Dialect Parity & Query Engine Upgrades (2026-12-24)

- **SQLite / Turso / libSQL Dialect Completeness**:
  - Multi-column & partial `ON CONFLICT(...) DO UPDATE SET ... WHERE ... RETURNING`,
    `INSERT OR IGNORE/REPLACE`, `UPDATE OR IGNORE/ABORT/ROLLBACK/FAIL`, `DEFAULT (expr)`
    (including `datetime('now')`, `strftime(...)`), zero-rewrite `ALTER TABLE ADD COLUMN`.
  - SQLite JSON1 functions & `json_each` TVF, O(1) HashSet `IN`/`NOT IN`, `IS`/`IS NOT`,
    `CAST`, `F32_BLOB`, `?N` indexed placeholders (ignoring unused trailing params per SQLite),
    `PRAGMA` (`foreign_keys` default ON, `journal_mode`, `busy_timeout`, `table_info`),
    `sqlite_master` / `sqlite_sequence` (atomic in-tx `sql_seq_floors` reservation),
    `BEGIN CONCURRENT`, and `VACUUM INTO`.
  - `CHECK` constraints, `CREATE/DROP TRIGGER` (`BEFORE`/`AFTER` `INSERT`/`UPDATE`/`DELETE`),
    atomic transactional DDL rollback (`CREATE/DROP/ALTER` inside `BEGIN...ROLLBACK`),
    and correlated subqueries in `SELECT`, `UPDATE SET`, and `UPDATE/DELETE WHERE`.
- **Planner & Execution Performance (verified on 244MB / 1.02M-row production dataset)**:
  - Composite, partial, covering (`CoveringIndexScan`, uncapped by `MAX_INDEX_PKS` with
    exhaustive subquery/`InHashSet` column guards), `INDEXED BY`, streaming Top-N heap sort,
    and O(N) Hash `GROUP BY` / `DISTINCT`.
  - Ordered `PkRange` with streaming filter pushdown and `LIMIT` early-stop (`edges::list_after`
    212k edges in 1,001 ms / 211.8k edges/s, 1.69x faster than SQLite).
  - `INNER JOIN` single-side predicate pushdown, O(1) in-transaction `ON CONFLICT` point-probe +
    staged-write overlay, and O(log N) indexed `ON DELETE CASCADE` with visited-PK skipping &
    O(1) `HashSet` parent-tuple matching (293k-row cascade delete in 7.03s, zero O(N*M) regression).
- **Modern SQL Wire Frontends**: Hrana HTTP v2/v3 (`P+11`) and PostgreSQL v3 Wire (`P+12`)
  share the exact same MVCC SQL engine alongside MySQL Wire (`P+5`) and `rdb::embedded`.
