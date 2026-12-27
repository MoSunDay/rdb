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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use opensrv_mysql::{
    AsyncMysqlShim, ErrorKind, InitWriter, ParamParser, QueryResultWriter, StatementMetaWriter,
};
use tokio::io::AsyncWrite;
use tokio::sync::Mutex;

use crate::sql::exec::{self, select_fast, ColMeta, SqlSession};
use crate::sql::storage::schema::TableSchema;
use crate::sql::front::{auth, conv, conv_bin};
use crate::sql::parse::ast::Statement;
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

#[path = "shim_catalog.rs"]
mod shim_catalog;
pub use self::shim_catalog::{connection_id, intermediary_options};
use self::shim_catalog::{
    alloc_connection_id, is_known_db, run_statement, serve_user_of, wire_insert_id, write_outcome,
};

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

#[cfg(test)]
mod tests {
    use super::shim_catalog::CachedMysqlCols;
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
