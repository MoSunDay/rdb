//! Minimal, safe, strictly read-only FFI wrapper around system `libsqlite3`
//! (`SQLITE_OPEN_READONLY`) for constant-memory streaming table scans.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int, c_void};
use std::path::Path;
use std::ptr;

use rdb_sql_client::RdbValue;

#[repr(C)]
struct Sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3Stmt {
    _private: [u8; 0],
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;

const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_TEXT: c_int = 3;
const SQLITE_BLOB: c_int = 4;
const SQLITE_NULL: c_int = 5;

extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut Sqlite3,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char;
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3Stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int;
    fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, i_col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, i_col: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut Sqlite3Stmt, i_col: c_int) -> c_double;
    fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, i_col: c_int) -> *const u8;
    fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, i_col: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, i_col: c_int) -> c_int;
}

/// Strictly read-only SQLite 3 database handle.
pub struct SqliteRoDb {
    raw: *mut Sqlite3,
}

// SQLite handle opened with SQLITE_OPEN_NOMUTEX is safe to move across await
// points when accessed exclusively through `&SqliteRoDb` cursor steps one at a time.
unsafe impl Send for SqliteRoDb {}

impl Drop for SqliteRoDb {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                sqlite3_close_v2(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// Streaming read-only cursor over one prepared SQLite query.
pub struct SqliteCursor<'a> {
    db: &'a SqliteRoDb,
    stmt: *mut Sqlite3Stmt,
    col_count: c_int,
    done: bool,
}

impl Drop for SqliteCursor<'_> {
    fn drop(&mut self) {
        if !self.stmt.is_null() {
            unsafe {
                sqlite3_finalize(self.stmt);
            }
            self.stmt = ptr::null_mut();
        }
    }
}

/// Open an existing SQLite database file in strictly read-only mode.
pub fn open_readonly(path: &Path) -> Result<SqliteRoDb, String> {
    let c_path = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "source path contains interior NUL byte".to_string())?;
    let mut raw: *mut Sqlite3 = ptr::null_mut();
    let rc = unsafe {
        sqlite3_open_v2(
            c_path.as_ptr(),
            &mut raw,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX,
            ptr::null(),
        )
    };
    if rc != SQLITE_OK {
        let msg = if raw.is_null() {
            format!("sqlite3_open_v2 failed with code {rc}")
        } else {
            let m = last_err(raw);
            unsafe {
                sqlite3_close_v2(raw);
            }
            m
        };
        return Err(format!("open sqlite {}: {msg}", path.display()));
    }
    Ok(SqliteRoDb { raw })
}

/// Prepare a streaming cursor for `sql`.
pub fn open_cursor<'a>(db: &'a SqliteRoDb, sql: &str) -> Result<SqliteCursor<'a>, String> {
    let c_sql = CString::new(sql).map_err(|_| "SQL contains NUL byte".to_string())?;
    let mut stmt: *mut Sqlite3Stmt = ptr::null_mut();
    let rc = unsafe { sqlite3_prepare_v2(db.raw, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if rc != SQLITE_OK {
        return Err(format!("sqlite prepare '{sql}': {}", last_err(db.raw)));
    }
    let col_count = unsafe { sqlite3_column_count(stmt) };
    Ok(SqliteCursor {
        db,
        stmt,
        col_count,
        done: false,
    })
}

/// Pull up to `limit` rows from a streaming [`SqliteCursor`] in O(limit) memory.
pub fn next_batch(
    cursor: &mut SqliteCursor<'_>,
    limit: usize,
) -> Result<Vec<Vec<RdbValue>>, String> {
    if cursor.done {
        return Ok(Vec::new());
    }
    let mut rows = Vec::with_capacity(limit.min(5000));
    while rows.len() < limit {
        let rc = unsafe { sqlite3_step(cursor.stmt) };
        match rc {
            SQLITE_ROW => rows.push(read_current_row(cursor.stmt, cursor.col_count)),
            SQLITE_DONE => {
                cursor.done = true;
                break;
            }
            _ => return Err(format!("sqlite step error: {}", last_err(cursor.db.raw))),
        }
    }
    Ok(rows)
}

/// Materialize a small metadata query (`sqlite_master`, `PRAGMA ...`).
pub fn query_all(db: &SqliteRoDb, sql: &str) -> Result<Vec<Vec<RdbValue>>, String> {
    let mut cur = open_cursor(db, sql)?;
    let mut all = Vec::new();
    loop {
        let batch = next_batch(&mut cur, 1024)?;
        if batch.is_empty() {
            break;
        }
        all.extend(batch);
    }
    Ok(all)
}

fn read_current_row(stmt: *mut Sqlite3Stmt, col_count: c_int) -> Vec<RdbValue> {
    let mut row = Vec::with_capacity(col_count as usize);
    for i in 0..col_count {
        let ty = unsafe { sqlite3_column_type(stmt, i) };
        let val = match ty {
            SQLITE_NULL => RdbValue::Null,
            SQLITE_INTEGER => RdbValue::Integer(unsafe { sqlite3_column_int64(stmt, i) }),
            SQLITE_FLOAT => RdbValue::Real(unsafe { sqlite3_column_double(stmt, i) }),
            SQLITE_TEXT => {
                let ptr = unsafe { sqlite3_column_text(stmt, i) };
                let len = unsafe { sqlite3_column_bytes(stmt, i) } as usize;
                if ptr.is_null() || len == 0 {
                    RdbValue::Text(String::new())
                } else {
                    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                    RdbValue::Text(String::from_utf8_lossy(slice).into_owned())
                }
            }
            SQLITE_BLOB => {
                let ptr = unsafe { sqlite3_column_blob(stmt, i) } as *const u8;
                let len = unsafe { sqlite3_column_bytes(stmt, i) } as usize;
                if ptr.is_null() || len == 0 {
                    RdbValue::Blob(Vec::new())
                } else {
                    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                    RdbValue::Blob(slice.to_vec())
                }
            }
            _ => RdbValue::Null,
        };
        row.push(val);
    }
    row
}

fn last_err(db: *mut Sqlite3) -> String {
    unsafe {
        let p = sqlite3_errmsg(db);
        if p.is_null() {
            "unknown sqlite error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}
