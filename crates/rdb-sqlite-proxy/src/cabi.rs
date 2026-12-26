//! Drop-in `libsqlite3` C-ABI forwarding layer (`11-4`):
//! exports standard `sqlite3_*` C symbols backed by [`SqliteFileProxy`] over
//! `rdb` Server (ORkv), enabling Python `ctypes`, C/C++, Go, and legacy SQLite
//! clients to operate on local `.db` proxy paths with zero `libsqlite3` dependency.
#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::slice;

use rdb_sql_client::RdbValue;

use crate::cabi_bind::{split_first_stmt, value_to_cstring};
use crate::session::{ProxyQueryResult, SqliteFileProxy};

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_ERROR: c_int = 1;
pub const SQLITE_ABORT: c_int = 4;
pub const SQLITE_BUSY: c_int = 5;
pub const SQLITE_READONLY: c_int = 8;
pub const SQLITE_CANTOPEN: c_int = 14;
pub const SQLITE_MISUSE: c_int = 21;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;

pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;
pub const SQLITE_NULL: c_int = 5;

pub const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
pub const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
pub const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;

static LIBVERSION: &[u8] = b"3.45.0-rdb-orkv-proxy\0";
static EMPTY_CSTR: &[u8] = b"\0";

/// Opaque `sqlite3*` database handle.
pub struct Sqlite3Handle {
    proxy: SqliteFileProxy,
    last_errcode: c_int,
    last_errmsg: CString,
}

/// Opaque `sqlite3_stmt*` prepared statement handle.
pub struct Sqlite3Stmt {
    pub(crate) db: *mut Sqlite3Handle,
    pub(crate) sql: String,
    pub(crate) params: Vec<RdbValue>,
    pub(crate) executed: bool,
    pub(crate) result: Option<ProxyQueryResult>,
    pub(crate) row_idx: isize,
    pub(crate) col_names: Vec<CString>,
    pub(crate) text_cache: Vec<Option<CString>>,
}

type ExecCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

fn set_db_error(db: &mut Sqlite3Handle, code: c_int, msg: &str) -> c_int {
    db.last_errcode = code;
    db.last_errmsg =
        CString::new(msg.replace('\0', " ")).unwrap_or_else(|_| CString::new("error").unwrap());
    code
}

fn map_rdb_err(err: &rdb_sql_client::RdbError) -> c_int {
    let s = err.to_string();
    if s.contains("SQLITE_BUSY") || s.contains("busy") {
        SQLITE_BUSY
    } else if s.contains("SQLITE_READONLY") || s.contains("readonly") {
        SQLITE_READONLY
    } else if s.contains("SQLITE_CANTOPEN") {
        SQLITE_CANTOPEN
    } else {
        SQLITE_ERROR
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_libversion() -> *const c_char {
    LIBVERSION.as_ptr() as *const c_char
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_libversion_number() -> c_int {
    3_045_000
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_open(
    filename: *const c_char,
    pp_db: *mut *mut Sqlite3Handle,
) -> c_int {
    sqlite3_open_v2(
        filename,
        pp_db,
        SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
        ptr::null(),
    )
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_open_v2(
    filename: *const c_char,
    pp_db: *mut *mut Sqlite3Handle,
    flags: c_int,
    _z_vfs: *const c_char,
) -> c_int {
    if pp_db.is_null() {
        return SQLITE_MISUSE;
    }
    *pp_db = ptr::null_mut();
    let path = if filename.is_null() {
        ":memory:"
    } else {
        match CStr::from_ptr(filename).to_str() {
            Ok(s) => s,
            Err(_) => return SQLITE_CANTOPEN,
        }
    };
    let read_only = (flags & SQLITE_OPEN_READONLY) != 0 && (flags & SQLITE_OPEN_READWRITE) == 0;
    let create = (flags & SQLITE_OPEN_CREATE) != 0;
    match SqliteFileProxy::open(path, read_only, create) {
        Ok(proxy) => {
            let handle = Box::new(Sqlite3Handle {
                proxy,
                last_errcode: SQLITE_OK,
                last_errmsg: CString::new("not an error").unwrap(),
            });
            *pp_db = Box::into_raw(handle);
            SQLITE_OK
        }
        Err(e) => map_rdb_err(&e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_close(db: *mut Sqlite3Handle) -> c_int {
    sqlite3_close_v2(db)
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_close_v2(db: *mut Sqlite3Handle) -> c_int {
    if db.is_null() {
        return SQLITE_OK;
    }
    let handle = Box::from_raw(db);
    handle.proxy.close_sync();
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_busy_timeout(db: *mut Sqlite3Handle, ms: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    (*db).proxy.set_busy_timeout_ms(ms.max(0) as u64);
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_free(p: *mut c_void) {
    if !p.is_null() {
        let _ = CString::from_raw(p as *mut c_char);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_errmsg(db: *mut Sqlite3Handle) -> *const c_char {
    if db.is_null() {
        return EMPTY_CSTR.as_ptr() as *const c_char;
    }
    (*db).last_errmsg.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_errcode(db: *mut Sqlite3Handle) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    (*db).last_errcode
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_changes(db: *mut Sqlite3Handle) -> c_int {
    if db.is_null() {
        return 0;
    }
    (*db).proxy.changes().min(c_int::MAX as u64) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_last_insert_rowid(db: *mut Sqlite3Handle) -> i64 {
    if db.is_null() {
        return 0;
    }
    (*db).proxy.last_insert_rowid()
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_exec(
    db: *mut Sqlite3Handle,
    sql: *const c_char,
    callback: ExecCallback,
    arg: *mut c_void,
    errmsg: *mut *mut c_char,
) -> c_int {
    if !errmsg.is_null() {
        *errmsg = ptr::null_mut();
    }
    if db.is_null() || sql.is_null() {
        return SQLITE_MISUSE;
    }
    let Ok(script) = CStr::from_ptr(sql).to_str() else {
        return set_db_error(&mut *db, SQLITE_ERROR, "invalid UTF-8 SQL");
    };
    if let Some(cb) = callback {
        // Callback-bearing sqlite3_exec MUST execute statement-by-statement so a non-zero
        // callback abort returns SQLITE_ABORT (4) immediately without executing later statements (`16-1`).
        let stmts = crate::sql_lex::split_sql_statements(script);
        for stmt in stmts {
            let res = match (*db).proxy.execute_sync(&stmt, &[]) {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    if !errmsg.is_null() {
                        if let Ok(cs) = CString::new(msg.replace('\0', " ")) {
                            *errmsg = cs.into_raw();
                        }
                    }
                    return set_db_error(&mut *db, map_rdb_err(&e), &msg);
                }
            };
            let col_names: Vec<CString> = res
                .columns
                .iter()
                .map(|c| CString::new(c.as_str()).unwrap_or_else(|_| CString::new("").unwrap()))
                .collect();
            let mut col_ptrs: Vec<*mut c_char> = col_names
                .iter()
                .map(|c| c.as_ptr() as *mut c_char)
                .collect();
            for row in res.rows {
                let vals: Vec<Option<CString>> = row.iter().map(value_to_cstring).collect();
                let mut val_ptrs: Vec<*mut c_char> = vals
                    .iter()
                    .map(|o| {
                        o.as_ref()
                            .map_or(ptr::null_mut(), |c| c.as_ptr() as *mut c_char)
                    })
                    .collect();
                let rc = cb(
                    arg,
                    col_ptrs.len() as c_int,
                    val_ptrs.as_mut_ptr(),
                    col_ptrs.as_mut_ptr(),
                );
                if rc != 0 {
                    let msg = "query aborted";
                    if !errmsg.is_null() {
                        if let Ok(cs) = CString::new(msg) {
                            *errmsg = cs.into_raw();
                        }
                    }
                    return set_db_error(&mut *db, SQLITE_ABORT, msg);
                }
            }
        }
        (*db).last_errcode = SQLITE_OK;
        return SQLITE_OK;
    }

    match (*db).proxy.execute_batch_sync(script) {
        Ok(_) => {
            (*db).last_errcode = SQLITE_OK;
            SQLITE_OK
        }
        Err(e) => {
            let msg = e.to_string();
            if !errmsg.is_null() {
                if let Ok(cs) = CString::new(msg.replace('\0', " ")) {
                    *errmsg = cs.into_raw();
                }
            }
            set_db_error(&mut *db, map_rdb_err(&e), &msg)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_prepare_v2(
    db: *mut Sqlite3Handle,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut Sqlite3Stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    sqlite3_prepare_v3(db, z_sql, n_byte, 0, pp_stmt, pz_tail)
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_prepare_v3(
    db: *mut Sqlite3Handle,
    z_sql: *const c_char,
    n_byte: c_int,
    _prep_flags: u32,
    pp_stmt: *mut *mut Sqlite3Stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    if db.is_null() || pp_stmt.is_null() || z_sql.is_null() {
        return SQLITE_MISUSE;
    }
    *pp_stmt = ptr::null_mut();
    let raw = if n_byte < 0 {
        CStr::from_ptr(z_sql).to_bytes()
    } else {
        let s_raw = slice::from_raw_parts(z_sql as *const u8, n_byte as usize);
        let nul = s_raw.iter().position(|&b| b == 0).unwrap_or(s_raw.len());
        &s_raw[..nul]
    };
    let Ok(full) = std::str::from_utf8(raw) else {
        return set_db_error(&mut *db, SQLITE_ERROR, "invalid UTF-8 SQL");
    };
    let (first_sql, consumed) = split_first_stmt(full);
    if !pz_tail.is_null() {
        *pz_tail = z_sql.add(consumed);
    }
    if first_sql.is_empty() {
        return SQLITE_OK;
    }
    let stmt = Box::new(Sqlite3Stmt {
        db,
        sql: first_sql,
        params: Vec::new(),
        executed: false,
        result: None,
        row_idx: -1,
        col_names: Vec::new(),
        text_cache: Vec::new(),
    });
    *pp_stmt = Box::into_raw(stmt);
    (*db).last_errcode = SQLITE_OK;
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int {
    if stmt.is_null() || (*stmt).db.is_null() {
        return SQLITE_MISUSE;
    }
    let st = &mut *stmt;
    if !st.executed {
        let db = &mut *st.db;
        match db.proxy.execute_sync(&st.sql, &st.params) {
            Ok(res) => {
                if st.col_names.len() != res.columns.len() {
                    st.col_names = res
                        .columns
                        .iter()
                        .map(|c| CString::new(c.as_str()).unwrap_or_else(|_| CString::new("").unwrap()))
                        .collect();
                }
                if st.text_cache.len() != st.col_names.len() {
                    st.text_cache = vec![None; st.col_names.len()];
                } else {
                    st.text_cache.fill(None);
                }
                st.result = Some(res);
                st.executed = true;
                st.row_idx = -1;
                db.last_errcode = SQLITE_OK;
            }
            Err(e) => {
                let msg = e.to_string();
                return set_db_error(db, map_rdb_err(&e), &msg);
            }
        }
    }
    st.row_idx += 1;
    let total = st.result.as_ref().map_or(0, |r| r.rows.len());
    if (st.row_idx as usize) < total {
        st.text_cache.fill(None);
        SQLITE_ROW
    } else {
        SQLITE_DONE
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_reset(stmt: *mut Sqlite3Stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    let st = &mut *stmt;
    st.executed = false;
    st.result = None;
    st.row_idx = -1;
    st.text_cache.clear();
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int {
    if !stmt.is_null() {
        let _ = Box::from_raw(stmt);
    }
    SQLITE_OK
}
