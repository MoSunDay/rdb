//! Lazy MVCC-safe columnar snapshot materialization for automatic SQL HTAP (`19-4`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;

use crate::sql::parse::error::SqlError;
use crate::sql::storage::latest::{decode_shadow, LATEST_ROW_TAG};
use crate::sql::storage::row;
use crate::sql::storage::schema::{SqlType, TableSchema, Value};
use crate::store::{self, ops, Store};

use super::{HtapCol, HtapTable, HTAP_MIN_ROWS, MAX_CACHED_TABLES};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TableKey {
    store_ptr: usize,
    path_hash: u64,
    table_id: u32,
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(super) fn table_key(store: &Store, table_id: u32) -> TableKey {
    let path_str = store::db_path(store).to_string_lossy();
    TableKey {
        store_ptr: (store as *const Store) as usize,
        path_hash: fnv64(path_str.as_bytes()),
        table_id,
    }
}

fn epochs() -> &'static DashMap<TableKey, Arc<AtomicU64>> {
    static EPOCHS: OnceLock<DashMap<TableKey, Arc<AtomicU64>>> = OnceLock::new();
    EPOCHS.get_or_init(DashMap::new)
}

pub(super) fn cache() -> &'static DashMap<TableKey, Arc<HtapTable>> {
    static CACHE: OnceLock<DashMap<TableKey, Arc<HtapTable>>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

/// Atomically bump `table_id`'s write epoch and evict any stale columnar snapshot.
pub fn invalidate_table(store: &Store, table_id: u32) {
    let key = table_key(store, table_id);
    if let Some(ep) = epochs().get(&key) {
        ep.fetch_add(1, Ordering::AcqRel);
    } else {
        epochs().entry(key).or_insert_with(|| Arc::new(AtomicU64::new(1))).fetch_add(1, Ordering::AcqRel);
    }
    if !cache().is_empty() {
        cache().remove(&key);
    }
}

/// Bump epoch, remove `epochs()` + `cache()` entries, and evict `fast_wire_cache`
/// for a dropped/truncated table so repeated CREATE/DROP cycles never leak (`20-3`).
pub fn evict_dropped_table(store: &Store, table_id: u32) {
    let key = table_key(store, table_id);
    if let Some((_, ep)) = epochs().remove(&key) {
        ep.fetch_add(1, Ordering::AcqRel);
    }
    cache().remove(&key);
    crate::sql::front::fast_wire_cache::evict_table(store, table_id);
}

/// Evict all cached HTAP snapshots belonging to `store` (used on global DDL/DROP).
pub fn invalidate_store(store: &Store) {
    let ptr = (store as *const Store) as usize;
    let ph = fnv64(store::db_path(store).to_string_lossy().as_bytes());
    cache().retain(|k, _| !(k.store_ptr == ptr && k.path_hash == ph));
    for entry in epochs().iter() {
        if entry.key().store_ptr == ptr && entry.key().path_hash == ph {
            entry.value().fetch_add(1, Ordering::AcqRel);
        }
    }
    crate::sql::front::fast_wire_cache::evict_store(store);
}

pub fn table_epoch_handle(store: &Store, table_id: u32) -> Arc<AtomicU64> {
    let key = table_key(store, table_id);
    if let Some(ep) = epochs().get(&key) {
        return Arc::clone(ep.value());
    }
    Arc::clone(epochs().entry(key).or_insert_with(|| Arc::new(AtomicU64::new(0))).value())
}

pub fn current_table_epoch(store: &Store, table_id: u32) -> u64 {
    current_epoch(table_key(store, table_id))
}

pub(super) fn current_epoch(key: TableKey) -> u64 {
    epochs()
        .get(&key)
        .map_or(0, |e| e.load(Ordering::Acquire))
}


pub(super) fn get_or_build_snapshot(store: &Store, schema: &TableSchema, read_ts: u64) -> Option<Arc<HtapTable>> {
    let key = table_key(store, schema.id);
    let ep0 = current_epoch(key);
    if let Some(hit) = cache().get(&key) {
        if hit.write_epoch == ep0 && hit.cols.len() == schema.columns.len() {
            return Some(Arc::clone(hit.value()));
        }
    }
    let snap = build_snapshot(store, schema, read_ts, ep0).ok()??;
    if snap.nrows < HTAP_MIN_ROWS {
        return None;
    }
    // Race guard: only install if no DML occurred during the build scan.
    if current_epoch(key) != ep0 {
        return None;
    }
    let arc = Arc::new(snap);
    if cache().len() >= MAX_CACHED_TABLES {
        if let Some(first_key) = cache().iter().next().map(|e| *e.key()) {
            cache().remove(&first_key);
        }
    }
    cache().insert(key, Arc::clone(&arc));
    Some(arc)
}

fn build_snapshot(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    write_epoch: u64,
) -> Result<Option<HtapTable>, SqlError> {
    let mut prefix = Vec::with_capacity(5);
    prefix.push(LATEST_ROW_TAG);
    prefix.extend_from_slice(&schema.id.to_be_bytes());

    let ncols = schema.columns.len();
    let mut cols: Vec<HtapCol> = schema
        .columns
        .iter()
        .map(|c| match c.sql_type {
            SqlType::Int => HtapCol::Int {
                vals: Vec::new(),
                valid: Vec::new(),
                min_v: i64::MAX,
                max_v: i64::MIN,
            },
            SqlType::Double => HtapCol::Double {
                vals: Vec::new(),
                valid: Vec::new(),
            },
            SqlType::VarChar => HtapCol::Text {
                ids: Vec::new(),
                dict: Vec::new(),
            },
            _ => HtapCol::Unsupported,
        })
        .collect();
    let mut dicts: Vec<HashMap<String, u32>> = (0..ncols).map(|_| HashMap::new()).collect();
    let mut nrows = 0usize;
    let mut abort_mvcc = false;

    let prefixes = [prefix];
    ops::for_each_prefix(store, &prefixes, &mut |_k, v| {
        let Some((ts, raw)) = decode_shadow(v) else {
            abort_mvcc = true;
            return false;
        };
        if ts > read_ts || row::is_prepared(raw) {
            abort_mvcc = true;
            return false;
        }
        let Ok((hdr, vals)) = row::decode_version(schema, raw) else {
            abort_mvcc = true;
            return false;
        };
        if hdr != row::HEADER_LIVE {
            return true;
        }
        for (ci, col) in cols.iter_mut().enumerate() {
            let val = vals.get(ci).unwrap_or(&Value::Null);
            match col {
                HtapCol::Int { vals: cv, valid, min_v, max_v } => match val {
                    Value::Int(i) => {
                        cv.push(*i);
                        valid.push(1);
                        if *i < *min_v { *min_v = *i; }
                        if *i > *max_v { *max_v = *i; }
                    }
                    _ => {
                        cv.push(0);
                        valid.push(0);
                    }
                },
                HtapCol::Double { vals: cv, valid } => match val {
                    Value::Double(f) => { cv.push(*f); valid.push(1); }
                    Value::Int(i) => { cv.push(*i as f64); valid.push(1); }
                    _ => { cv.push(0.0); valid.push(0); }
                },
                HtapCol::Text { ids, dict } => match val {
                    Value::Str(s) => {
                        let id = if let Some(&id) = dicts[ci].get(s.as_str()) {
                            Some(id)
                        } else if dict.len() < 16_384 {
                            let id = dict.len() as u32;
                            dict.push(s.clone());
                            dicts[ci].insert(s.clone(), id);
                            Some(id)
                        } else {
                            None
                        };
                        if let Some(id) = id {
                            ids.push(id);
                        } else {
                            dicts[ci] = HashMap::new();
                            *col = HtapCol::Unsupported;
                        }
                    }
                    _ => ids.push(u32::MAX),
                },
                HtapCol::Unsupported => {}
            }
        }
        nrows += 1;
        true
    })
    .map_err(SqlError::from)?;

    if abort_mvcc {
        return Ok(None);
    }
    Ok(Some(HtapTable { write_epoch, nrows, cols }))
}

