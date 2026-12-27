//! The per-connection MySQL shim: opensrv callbacks -> engine calls.
//!
//! This layer is deliberately THIN: it translates protocol events
//! (handshake auth, COM_QUERY, COM_PREPARE/EXECUTE/CLOSE, COM_INIT_DB)
//! into `parse_statement` / `execute` calls and writes the resulting
//! [`ExecOutcome`] back. Every SQL semantic lives in `sql::exec`; nothing
//! here inspects statement contents beyond placeholder bookkeeping.

use std::collections::HashMap;
use std::io;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use opensrv_mysql::{
    AsyncMysqlShim, ErrorKind, InitWriter, IntermediaryOptions, OkResponse, ParamParser,
    QueryResultWriter, StatementMetaWriter,
};
use tokio::io::AsyncWrite;
use tokio::sync::Mutex;

use crate::sql::exec::{self, select_fast, ColMeta, ExecOutcome, SqlSession};
use crate::sql::storage::schema::TableSchema;
use crate::sql::front::{auth, conv, conv_bin, vars};
use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::{ast_cache, bind_placeholders};
use crate::state::Shared;

/// Auth plugin this frontend offers (the only one it can verify).
pub const AUTH_PLUGIN: &str = "mysql_native_password";

/// Server version advertised in the handshake and `@@version`.
pub const SERVER_VERSION: &str = "8.0.32-rdb";

/// Per-connection protocol state. Generic in the write half only so the
/// `AsyncMysqlShim<W>` impl can be written once; `PhantomData<W>` carries
/// no runtime state.
type FastWireCols = Option<(Arc<TableSchema>, Option<Vec<usize>>, Vec<opensrv_mysql::Column>)>;

pub struct SqlShim<W> {
    shared: Arc<Shared>,
    user: String,
    password: String,
    /// USE target and the open explicit transaction. Behind an Arc so
    /// the connection runner can still release the txn snapshot after
    /// the packet loop ends (the intermediary consumes the shim).
    sess: Arc<Mutex<SqlSession>>,
    /// Client-assigned id -> parsed-but-unbound statement.
    prepared: HashMap<u32, Statement>,
    next_id: u32,
    /// Per-connection handshake scramble.
    salt: [u8; auth::SCRAMBLE_LEN],
    /// Per-connection id shown to the client.
    id: u32,
    /// Single-slot column-metadata wire cache avoiding repeated Column allocs (`15-5`).
    last_cols: Option<(Vec<ColMeta>, Vec<opensrv_mysql::Column>)>,
    fast_wire_cols: FastWireCols,
    authed: Arc<AtomicBool>,
    _ph: PhantomData<W>,
}

/// Build a shim for one connection. `seed` drives the handshake salt
/// (see [`auth::salt_from_seed`]); the connection id comes from the
/// process-wide allocator [`alloc_connection_id`]; `peer_host` feeds
/// the immutable session identity (`USER()` = `user@peer_host`,
/// `CONNECTION_ID()` = the handshake's connection id).
pub fn new_shim<W>(
    shared: Arc<Shared>,
    user: String,
    password: String,
    seed: u64,
    peer_host: String,
) -> SqlShim<W> {
    let id = alloc_connection_id();
    let login = serve_user_of(&user).to_string();
    SqlShim {
        shared,
        user,
        password,
        sess: Arc::new(Mutex::new(SqlSession {
            info: crate::sql::exec::SessionInfo {
                user: format!("{}@{}", login, peer_host),
                connection_id: i64::from(id),
            },
            ..SqlSession::default()
        })),
        prepared: HashMap::new(),
        next_id: 1,
        salt: auth::salt_from_seed(seed),
        id,
        last_cols: None,
        fast_wire_cols: None,
        authed: Arc::new(AtomicBool::new(false)),
        _ph: PhantomData,
    }
}

/// Derive a connection id from the unix-epoch-second base and the
/// connection's sequence number within that second. Connections in one
/// second differ in `seq`; a restart at least one second later derives
/// from a higher base, so pre-restart ids are never reissued while a
/// second's connection burst stays below the restart gap in seconds
/// (MySQL's own persisted counter is out of scope here). Wraps at
/// u32::MAX; 0 is never handed out (MySQL ids start at 1).
pub fn connection_id(epoch_secs: u32, seq: u32) -> u32 {
    match epoch_secs.wrapping_add(seq) {
        0 => 1,
        id => id,
    }
}

/// Last issued connection id: the compare-and-swap source of truth of
/// [`alloc_connection_id`], keeping concurrent accepts strictly
/// increasing (never a shared id) within the process.
static LAST_CONN_ID: AtomicU32 = AtomicU32::new(0);

/// Fresh connection id for one incoming connection (see
/// [`connection_id`]). A new epoch second rebases the sequence at 0,
/// so ids hug the clock instead of drifting upwards with the
/// process lifetime's connection count.
fn alloc_connection_id() -> u32 {
    let mut last = LAST_CONN_ID.load(Ordering::Relaxed);
    loop {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32);
        // Ids already issued in this second occupy seq 0..gap; an id
        // from an earlier second restarts the sequence.
        let seq = last.checked_sub(now).map_or(0, |gap| gap + 1);
        let next = connection_id(now, seq);
        match LAST_CONN_ID.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(cur) => last = cur,
        }
    }
}

/// `USER()` renders the EFFECTIVE login user ("root" for the empty
/// configured name), matching `serve::effective_user`.
fn serve_user_of(user: &str) -> &str {
    if user.is_empty() {
        "root"
    } else {
        user
    }
}

impl<W> SqlShim<W> {
    /// Handle to the session outliving the packet loop (the connection
    /// runner uses it for disconnect cleanup).
    pub fn session_handle(&self) -> Arc<Mutex<SqlSession>> {
        Arc::clone(&self.sess)
    }
    pub fn authed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.authed)
    }
}

/// The databases this engine hosts: the executor's [`exec::DEFAULT_DB`]
/// always, plus any `turso_*` library FILE while the embedded turso
/// engine is enabled (the name prefix IS the engine marker; see
/// `sql::turso`). Turso libraries must EXIST: auto-creation happens
/// only via CREATE DATABASE, so USE of a never-created name keeps the
/// unknown-database error.
fn is_known_db(conf: &crate::conf::Config, db: &str) -> bool {
    exec::is_known_db(conf, db)
}

/// Intermediary options: `USE` is routed to `on_init` (not parsed as a
/// query), and connections without a database name are accepted -- the
/// engine is single-(default-)database, `sess.db` starts empty.
pub fn intermediary_options() -> IntermediaryOptions {
    IntermediaryOptions {
        process_use_statement_on_query: false,
        reject_connection_on_dbname_absence: false,
    }
}

#[async_trait]
impl<W> AsyncMysqlShim<W> for SqlShim<W>
where
    W: AsyncWrite + Send + Sync + Unpin,
{
    type Error = io::Error;

    fn version(&self) -> String {
        "8.0.32-rdb".to_string()
    }

    fn connect_id(&self) -> u32 {
        self.id
    }

    fn salt(&self) -> [u8; 20] {
        self.salt
    }

    async fn authenticate(
        &self,
        plugin: &str,
        username: &[u8],
        salt: &[u8],
        auth_data: &[u8],
    ) -> bool {
        let ok = plugin == AUTH_PLUGIN
            && username == self.user.as_bytes()
            && auth::native_password_matches(salt, &self.password, auth_data);
        if ok {
            self.authed.store(true, Ordering::Release);
        }
        ok
    }

    async fn on_query<'a>(
        &'a mut self,
        query: &'a str,
        results: QueryResultWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        let trimmed = query.trim().trim_end_matches(';').trim();
        let fast_hit = {
            let sess = match self.sess.try_lock() {
                Ok(g) => g,
                Err(_) => self.sess.lock().await,
            };
            select_fast::try_fast_wire_read(&self.shared, &sess, trimmed)
        };
        if let Some(res) = fast_hit {
            return match res {
                Ok((schema, proj, rows)) => {
                    let hit = self
                        .fast_wire_cols
                        .as_ref()
                        .is_some_and(|(s, p, _)| Arc::ptr_eq(s, &schema) && *p == proj);
                    let cols = if let Some((_, _, c)) = self.fast_wire_cols.as_ref().filter(|_| hit) {
                        c
                    } else {
                        let metas = select_fast::col_metas_for_wire(&schema, proj.as_deref());
                        &self.fast_wire_cols.insert((schema, proj, conv::colmetas_to_columns(&metas))).2
                    };
                    let mut w = results.start(cols).await?;
                    for row in rows {
                        for cell in &row {
                            conv_bin::write_value(&mut w, cell)?;
                        }
                        w.end_row().await?;
                    }
                    w.finish().await
                }
                Err(e) => results.error(e.kind(), e.msg.as_bytes()).await,
            };
        }
        let (out, insert_id) = {
            let mut sess = match self.sess.try_lock() {
                Ok(g) => g,
                Err(_) => self.sess.lock().await,
            };
            let (out, is_insert) = run_statement(&self.shared, &mut sess, query).await;
            let insert_id = if is_insert { wire_insert_id(&sess) } else { 0 };
            (out, insert_id)
        };
        write_outcome(&mut self.last_cols, results, out, insert_id, false).await
    }

    async fn on_prepare<'a>(
        &'a mut self,
        query: &'a str,
        info: StatementMetaWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        const MAX_PREPARED_STMTS: usize = 1024;
        if self.prepared.len() >= MAX_PREPARED_STMTS {
            info.error(
                ErrorKind::ER_MAX_PREPARED_STMT_COUNT_REACHED,
                b"Can't create more than max_prepared_stmt_count statements",
            )
            .await?;
            return Ok(());
        }
        let cached = match ast_cache::get_or_parse(
            crate::state::sql_ast_cache(&self.shared),
            query.trim(),
        ) {
            Ok(c) => c,
            Err(e) => {
                info.error(e.kind(), e.msg.as_bytes()).await?;
                return Ok(());
            }
        };
        // The text form of USE is routed to the validated on_init by
        // the intermediary options, and MySQL does not offer USE to
        // the prepared-statement protocol either; admitting it here
        // would bypass the 1049 database check on EXECUTE.
        if matches!(cached.stmt.as_ref(), Statement::Use(_)) {
            info.error(
                ErrorKind::ER_NOT_SUPPORTED_YET,
                b"USE is not supported in the prepared statement protocol",
            )
            .await?;
            return Ok(());
        }
        // Output columns are unknown until EXECUTE (they depend on the
        // projection); the protocol allows an empty prepare-time list,
        // the execute response carries the real column set.
        let params = conv::placeholder_columns(cached.placeholders);
        let id = self.alloc_stmt_id();
        self.prepared.insert(id, (*cached.stmt).clone());
        info.reply(
            id,
            params.iter(),
            std::iter::empty::<&opensrv_mysql::Column>(),
        )
        .await?;
        Ok(())
    }

    async fn on_execute<'a>(
        &'a mut self,
        id: u32,
        params: ParamParser<'a>,
        results: QueryResultWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        if !self.prepared.contains_key(&id) {
            results
                .error(
                    ErrorKind::ER_UNKNOWN_STMT_HANDLER,
                    format!("unknown prepared statement {id}").as_bytes(),
                )
                .await?;
            return Ok(());
        }
        let mut values = Vec::new();
        for pv in params {
            match conv::param_to_value(&pv) {
                Ok(v) => values.push(v),
                Err(m) => {
                    results
                        .error(ErrorKind::ER_NOT_SUPPORTED_YET, m.as_bytes())
                        .await?;
                    return Ok(());
                }
            }
        }
        let (out, insert_id) = if values.is_empty() {
            let stmt_ref = &self.prepared[&id];
            let mut sess = self.sess.lock().await;
            let is_insert = matches!(stmt_ref, Statement::Insert { .. });
            let out = exec::execute_ref(&self.shared, &mut sess, stmt_ref).await;
            let insert_id = if is_insert { wire_insert_id(&sess) } else { 0 };
            (out, insert_id)
        } else {
            let stmt_ref = &self.prepared[&id];
            let mut sess = match self.sess.try_lock() {
                Ok(g) => g,
                Err(_) => self.sess.lock().await,
            };
            let is_insert = matches!(stmt_ref, Statement::Insert { .. });
            match exec::param_fast::try_execute_param_fast(
                &self.shared,
                &mut sess,
                stmt_ref,
                &values,
            )
            .await
            {
                Ok(Some(fast_out)) => {
                    let insert_id = if is_insert { wire_insert_id(&sess) } else { 0 };
                    (Ok(fast_out), insert_id)
                }
                Err(e) => (Err(e), 0),
                Ok(None) => {
                let mut stmt = stmt_ref.clone();
                if let Err(e) = bind_placeholders(&mut stmt, &values) {
                    results.error(e.kind(), e.msg.as_bytes()).await?;
                    return Ok(());
                }
                    let out = exec::execute(&self.shared, &mut sess, stmt).await;
                    let insert_id = if is_insert { wire_insert_id(&sess) } else { 0 };
                    (out, insert_id)
                }
            }
        };
        write_outcome(&mut self.last_cols, results, out, insert_id, true).await
    }

    async fn on_close(&mut self, stmt: u32) {
        self.prepared.remove(&stmt);
    }

    async fn on_init<'a>(
        &'a mut self,
        db: &'a str,
        w: InitWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        // Host database plus (configured) turso libraries: any other
        // USE target answers MySQL's 1049 instead of silently
        // registering a phantom database.
        if !is_known_db(&self.shared.conf, db) {
            let msg = format!("Unknown database '{db}'");
            w.error(ErrorKind::ER_BAD_DB_ERROR, msg.as_bytes()).await?;
            return Ok(());
        }
        // Turso session inside an open engine transaction: switching
        // to a different library would strand the old connection's
        // transaction; 1235 with the escape hatch (same-db USE passes,
        // host-engine sessions never engage the check).
        #[cfg(feature = "turso-engine")]
        {
            let sess = self.sess.lock().await;
            if let Err(e) = crate::sql::turso::check_use(&sess, db).await {
                w.error(e.kind(), e.msg.as_bytes()).await?;
                return Ok(());
            }
        }
        self.sess.lock().await.db = db.to_string();
        self.last_cols = None;
        self.fast_wire_cols = None;
        w.ok().await
    }
}

impl<W> SqlShim<W> {
    fn alloc_stmt_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }
}

/// Parse + execute one query text (shared by on_query's direct path).
/// Returns the outcome plus whether the statement was an INSERT (the
/// caller gates the OK packet's `last_insert_id` on it). `SELECT @@...`
/// system-variable probes are answered by the frontend's compatibility
/// table before the engine sees them (see `vars.rs`).
async fn run_statement(
    shared: &Shared,
    sess: &mut SqlSession,
    query: &str,
) -> (SqlResult<ExecOutcome>, bool) {
    let trimmed = query.trim().trim_end_matches(';').trim();
    if let Some(stmt) = ast_cache::try_fast_literal_point(trimmed) {
        let is_insert = matches!(stmt, Statement::Insert { .. });
        return (exec::execute(shared, sess, stmt).await, is_insert);
    }
    if trimmed.contains("@@") || trimmed.contains('(') {
        if let Some(names) = vars::parse_sysvar_query(trimmed) {
            let session_vars = vars::SessionVars {
                isolation: sess.isolation.clone(),
            };
            return (
                vars::sysvar_outcome(&names, SERVER_VERSION, &session_vars),
                false,
            );
        }
    }
    match ast_cache::get_or_parse(crate::state::sql_ast_cache(shared), trimmed) {
        Ok(cached) => {
            let is_insert = matches!(cached.stmt.as_ref(), Statement::Insert { .. });
            (
                exec::execute_ref(shared, sess, cached.stmt.as_ref()).await,
                is_insert,
            )
        }
        Err(e) => (Err(e), false),
    }
}

/// OK-packet insert id: the id this connection's most recent INSERT
/// generated (u64 on the wire; 0 when the session value is out of the
/// wire field's range).
fn wire_insert_id(sess: &SqlSession) -> u64 {
    u64::try_from(sess.last_insert_id).unwrap_or(0)
}

/// Encode one executor outcome (or error) as a MySQL response. Shared by
/// the text and binary (prepared) paths. `insert_id` rides the OK
/// packet's `last_insert_id` field (0 for non-INSERT statements).
///
/// `binary` marks the prepared path: the binary resultset is
/// type-tagged by the announced columns, so before any resultset bytes
/// go out every cell is pre-flighted against its column (see
/// `conv_bin::preflight_binary`) -- a runtime value without a faithful
/// spelling (the static result typing is best-effort) answers a loud
/// 1292 ERR instead of an encoder io error dropping the connection;
/// encodable mismatches coerce compatibly (an Int bound into a
/// VAR_STRING placeholder column ships as the text "42").
type CachedMysqlCols = Option<(Vec<ColMeta>, Vec<opensrv_mysql::Column>)>;

async fn write_outcome<W>(
    last_cols: &mut CachedMysqlCols,
    results: QueryResultWriter<'_, W>,
    out: SqlResult<ExecOutcome>,
    insert_id: u64,
    binary: bool,
) -> io::Result<()>
where
    W: AsyncWrite + Send + Unpin,
{
    match out {
        Ok(ExecOutcome::Ok) => {
            results
                .completed(OkResponse {
                    last_insert_id: insert_id,
                    ..Default::default()
                })
                .await
        }
        Ok(ExecOutcome::Affected(n)) => {
            results
                .completed(OkResponse {
                    affected_rows: n,
                    last_insert_id: insert_id,
                    ..Default::default()
                })
                .await
        }
        Ok(ExecOutcome::Rows { columns, rows }) => {
            let hit = last_cols.as_ref().is_some_and(|(m, _)| *m == columns);
            let cols = if let Some((_, c)) = last_cols.as_ref().filter(|_| hit) {
                c
            } else {
                let built = conv::colmetas_to_columns(&columns);
                &last_cols.insert((columns, built)).1
            };
            if binary {
                if let Err(e) = conv_bin::preflight_binary(&rows, cols) {
                    results
                        .error(
                            ErrorKind::ER_TRUNCATED_WRONG_VALUE,
                            e.to_string().as_bytes(),
                        )
                        .await?;
                    return Ok(());
                }
            }
            let mut w = results.start(cols).await?;
            for row in rows {
                for cell in &row {
                    conv_bin::write_value(&mut w, cell)?;
                }
                w.end_row().await?;
            }
            w.finish().await
        }
        Err(e) => results.error(e.kind(), e.msg.as_bytes()).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_ids_within_one_second_are_distinct() {
        let ids: Vec<u32> = (0..4)
            .map(|seq| connection_id(1_700_000_000, seq))
            .collect();
        for i in 0..ids.len() {
            for j in i + 1..ids.len() {
                assert_ne!(ids[i], ids[j], "seq {i} vs {j}");
            }
        }
    }

    #[test]
    fn mysql_last_cols_cache_invalidates_on_ddl_type_or_column_change() {
        use crate::sql::storage::schema::SqlType;
        let mk = |t: &str, n: &str, ty: SqlType, nu: bool, pk: bool| ColMeta {
            table: t.into(),
            name: n.into(),
            sql_type: ty,
            nullable: nu,
            primary: pk,
        };
        let c1 = vec![
            mk("items", "id", SqlType::Int, false, true),
            mk("items", "val", SqlType::Int, true, false),
        ];
        let mut last_cols: CachedMysqlCols = Some((c1.clone(), conv::colmetas_to_columns(&c1)));
        // Same schema hits cache.
        assert!(last_cols.as_ref().is_some_and(|(m, _)| *m == c1));
        // ALTER TABLE ADD COLUMN invalidates cache.
        let c2 = vec![
            mk("items", "id", SqlType::Int, false, true),
            mk("items", "val", SqlType::Int, true, false),
            mk("items", "extra", SqlType::VarChar, true, false),
        ];
        assert!(!last_cols.as_ref().is_some_and(|(m, _)| *m == c2));
        // DROP+CREATE changing column type (same name `val`: Int -> VarChar) invalidates cache.
        let c3 = vec![
            mk("items", "id", SqlType::Int, false, true),
            mk("items", "val", SqlType::VarChar, true, false),
        ];
        assert!(!last_cols.as_ref().is_some_and(|(m, _)| *m == c3));
        last_cols = Some((c3.clone(), conv::colmetas_to_columns(&c3)));
        assert_eq!(
            last_cols.as_ref().unwrap().1[1].coltype,
            opensrv_mysql::ColumnType::MYSQL_TYPE_VAR_STRING
        );
    }

    #[test]
    fn connection_id_rebases_across_seconds_and_restarts() {
        // Same sequence index, a second later: the base moves the id.
        for seq in 0..4 {
            assert_ne!(
                connection_id(1_700_000_000, seq),
                connection_id(1_700_000_001, seq),
                "seq {seq}"
            );
        }
        // One connection in the final pre-restart second, restart one
        // second later: every new id sits strictly above it.
        let pre = connection_id(1_700_000_000, 0);
        for seq in 0..3 {
            assert_ne!(connection_id(1_700_000_001, seq), pre);
        }
    }

    #[test]
    fn connection_id_is_never_zero_and_wraps() {
        assert_eq!(connection_id(0, 0), 1, "the 0 slot skips to 1");
        assert_eq!(connection_id(u32::MAX, 0), u32::MAX);
        assert_eq!(connection_id(u32::MAX, 1), 1, "wrap skips 0 again");
        assert_ne!(connection_id(u32::MAX, 7), 0);
    }

    #[test]
    fn allocator_hands_out_distinct_nonzero_ids() {
        let a = alloc_connection_id();
        let b = alloc_connection_id();
        assert_ne!(a, b);
        assert_ne!(a, 0);
        assert_ne!(b, 0);
    }

    #[test]
    fn use_accepts_only_the_canonical_database() {
        let conf = crate::conf::Config::default();
        assert!(is_known_db(&conf, "rdb"));
        // Case-blind, the way SHOW DATABASES dedupes the session db.
        assert!(is_known_db(&conf, "RDB"));
        assert!(!is_known_db(&conf, ""));
        assert!(!is_known_db(&conf, "nodb"));
        assert!(!is_known_db(&conf, "mydb"));
    }
}
