//! `sqlite3_bind_*` and `sqlite3_column_*` C-ABI exports for `rdb-sqlite-proxy` (`11-4`).
#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::ptr;
use std::slice;

use rdb_sql_client::RdbValue;

use crate::cabi::{
    Sqlite3Stmt, SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_MISUSE, SQLITE_NULL, SQLITE_OK,
    SQLITE_TEXT,
};

fn ensure_param_slot(stmt: &mut Sqlite3Stmt, idx: c_int, val: RdbValue) -> c_int {
    if idx < 1 {
        return SQLITE_MISUSE;
    }
    let pos = (idx - 1) as usize;
    if stmt.params.len() <= pos {
        stmt.params.resize(pos + 1, RdbValue::Null);
    }
    stmt.params[pos] = val;
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_int(stmt: *mut Sqlite3Stmt, idx: c_int, v: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    ensure_param_slot(&mut *stmt, idx, RdbValue::Integer(i64::from(v)))
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_int64(stmt: *mut Sqlite3Stmt, idx: c_int, v: i64) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    ensure_param_slot(&mut *stmt, idx, RdbValue::Integer(v))
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_double(
    stmt: *mut Sqlite3Stmt,
    idx: c_int,
    v: c_double,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    ensure_param_slot(&mut *stmt, idx, RdbValue::Real(v))
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_null(stmt: *mut Sqlite3Stmt, idx: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    ensure_param_slot(&mut *stmt, idx, RdbValue::Null)
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_text(
    stmt: *mut Sqlite3Stmt,
    idx: c_int,
    text: *const c_char,
    n_bytes: c_int,
    _destructor: *const c_void,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    if text.is_null() {
        return ensure_param_slot(&mut *stmt, idx, RdbValue::Null);
    }
    let bytes = if n_bytes < 0 {
        CStr::from_ptr(text).to_bytes()
    } else {
        slice::from_raw_parts(text as *const u8, n_bytes as usize)
    };
    let s = String::from_utf8_lossy(bytes).into_owned();
    ensure_param_slot(&mut *stmt, idx, RdbValue::Text(s))
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_clear_bindings(stmt: *mut Sqlite3Stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    (*stmt).params.clear();
    SQLITE_OK
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_bind_blob(
    stmt: *mut Sqlite3Stmt,
    idx: c_int,
    data: *const c_void,
    n_bytes: c_int,
    _destructor: *const c_void,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    if data.is_null() || n_bytes < 0 {
        return ensure_param_slot(&mut *stmt, idx, RdbValue::Null);
    }
    let bytes = slice::from_raw_parts(data as *const u8, n_bytes as usize).to_vec();
    ensure_param_slot(&mut *stmt, idx, RdbValue::Blob(bytes))
}

fn current_cell(st: &Sqlite3Stmt, col: c_int) -> Option<&RdbValue> {
    if col < 0 || st.row_idx < 0 {
        return None;
    }
    st.result
        .as_ref()?
        .rows
        .get(st.row_idx as usize)?
        .get(col as usize)
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_count(stmt: *mut Sqlite3Stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    (*stmt).col_names.len() as c_int
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_name(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_char {
    if stmt.is_null() || col < 0 {
        return ptr::null();
    }
    let st = &*stmt;
    st.col_names
        .get(col as usize)
        .map_or(ptr::null(), |c| c.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_type(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_NULL;
    }
    match current_cell(&*stmt, col) {
        Some(RdbValue::Integer(_)) => SQLITE_INTEGER,
        Some(RdbValue::Real(_)) => SQLITE_FLOAT,
        Some(RdbValue::Text(_)) => SQLITE_TEXT,
        Some(RdbValue::Blob(_)) => SQLITE_BLOB,
        _ => SQLITE_NULL,
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_int(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int {
    sqlite3_column_int64(stmt, col) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_int64(stmt: *mut Sqlite3Stmt, col: c_int) -> i64 {
    if stmt.is_null() {
        return 0;
    }
    match current_cell(&*stmt, col) {
        Some(RdbValue::Integer(i)) => *i,
        Some(RdbValue::Real(f)) => *f as i64,
        Some(RdbValue::Text(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_double(stmt: *mut Sqlite3Stmt, col: c_int) -> c_double {
    if stmt.is_null() {
        return 0.0;
    }
    match current_cell(&*stmt, col) {
        Some(RdbValue::Real(f)) => *f,
        Some(RdbValue::Integer(i)) => *i as f64,
        Some(RdbValue::Text(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_text(stmt: *mut Sqlite3Stmt, col: c_int) -> *const u8 {
    if stmt.is_null() || col < 0 {
        return ptr::null();
    }
    let st = &mut *stmt;
    let cidx = col as usize;
    let Some(val) = current_cell(st, col).cloned() else {
        return ptr::null();
    };
    let Some(cs) = value_to_cstring(&val) else {
        return ptr::null();
    };
    if st.text_cache.len() <= cidx {
        st.text_cache.resize(cidx + 1, None);
    }
    let ptr = cs.as_ptr() as *const u8;
    st.text_cache[cidx] = Some(cs);
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_blob(stmt: *mut Sqlite3Stmt, col: c_int) -> *const c_void {
    if stmt.is_null() {
        return ptr::null();
    }
    static EMPTY_BLOB: [u8; 1] = [0];
    match current_cell(&*stmt, col) {
        Some(RdbValue::Blob(b)) if b.is_empty() => EMPTY_BLOB.as_ptr() as *const c_void,
        Some(RdbValue::Blob(b)) => b.as_ptr() as *const c_void,
        Some(RdbValue::Text(_)) => sqlite3_column_text(stmt, col) as *const c_void,
        _ => ptr::null(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sqlite3_column_bytes(stmt: *mut Sqlite3Stmt, col: c_int) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    match current_cell(&*stmt, col) {
        Some(RdbValue::Blob(b)) => b.len() as c_int,
        Some(RdbValue::Text(s)) => s.len() as c_int,
        Some(v) => value_to_cstring(v).map_or(0, |c| c.as_bytes().len() as c_int),
        None => 0,
    }
}

pub(crate) fn value_to_cstring(v: &RdbValue) -> Option<CString> {
    let s = match v {
        RdbValue::Null => return None,
        RdbValue::Integer(i) => i.to_string(),
        RdbValue::Real(f) => f.to_string(),
        RdbValue::Text(t) => t.clone(),
        RdbValue::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    };
    CString::new(s.replace('\0', "")).ok()
}

pub(crate) fn split_first_stmt(input: &str) -> (String, usize) {
    crate::sql_lex::split_first_stmt(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cabi::{sqlite3_reset, sqlite3_step, Sqlite3Stmt};
    use crate::session::ProxyQueryResult;

    #[test]
    fn reset_preserves_bindings_and_clear_bindings_empties_them() {
        let mut st = Sqlite3Stmt {
            db: ptr::null_mut(),
            sql: "SELECT ?".into(),
            params: Vec::new(),
            executed: true,
            result: None,
            row_idx: 0,
            col_names: Vec::new(),
            text_cache: Vec::new(),
        };
        unsafe {
            assert_eq!(sqlite3_bind_int(&mut st, 1, 42), SQLITE_OK);
            assert_eq!(sqlite3_reset(&mut st), SQLITE_OK);
            assert_eq!(st.params, vec![RdbValue::Integer(42)]);
            assert!(!st.executed);
            assert_eq!(sqlite3_clear_bindings(&mut st), SQLITE_OK);
            assert!(st.params.is_empty());
            // NULL handle safety
            assert_eq!(sqlite3_step(ptr::null_mut()), SQLITE_MISUSE);
            assert_eq!(sqlite3_step(&mut st), SQLITE_MISUSE);
            assert_eq!(sqlite3_reset(ptr::null_mut()), SQLITE_MISUSE);
            assert_eq!(sqlite3_clear_bindings(ptr::null_mut()), SQLITE_MISUSE);
            // Empty BLOB returns non-null pointer with 0 bytes
            st.result = Some(ProxyQueryResult {
                columns: vec!["b".into()],
                rows: vec![vec![RdbValue::Blob(Vec::new())]],
                affected: 0,
                last_insert_rowid: None,
            });
            st.row_idx = 0;
            assert!(!sqlite3_column_blob(&mut st, 0).is_null());
            assert_eq!(sqlite3_column_bytes(&mut st, 0), 0);
        }
    }
}
