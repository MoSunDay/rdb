//! Strong-consistent, `write_epoch`-validated MySQL wire row-payload cache (`19-4`).
//!
//! Lazily materializes pre-encoded MySQL text-protocol row payloads (body only,
//! without the 4-byte framing header) for dense integer-PK `ordered_native` tables
//! (`<= 65,536` span) after repeated range scans, validated on every read against
//! `select_htap::current_table_epoch(store, table_id)` so any DML/DDL invalidates
//! instantaneously with zero stale reads.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::{BufMut, BytesMut};
use dashmap::DashMap;

use crate::sql::exec::select_htap;
use crate::sql::storage::latest::{decode_shadow, LATEST_ROW_TAG};
use crate::sql::storage::row;
use crate::sql::storage::schema::{SqlType, TableSchema};
use crate::store::{self, ops, Store};

use super::fast_wire::encode_raw_row_payload;

const MAX_DENSE_SPAN: i64 = 65_536;
const MAX_CACHED_TABLES: usize = 32;
const WARMUP_RANGE_HITS: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct WireCacheKey {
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

fn cache_key(store: &Store, table_id: u32) -> WireCacheKey {
    let ps = store::db_path(store).to_string_lossy();
    WireCacheKey {
        store_ptr: (store as *const Store) as usize,
        path_hash: fnv64(ps.as_bytes()),
        table_id,
    }
}

/// Dense pre-encoded MySQL row payload snapshot for `[min_pk ..= min_pk + offsets.len() - 1]`.
pub(super) struct DenseWireRows {
    pub(super) table_id: u32,
    schema_ptr: usize,
    write_epoch: u64,
    epoch_cell: Arc<AtomicU64>,
    min_pk: i64,
    /// Flat concatenated row payloads.
    data: Vec<u8>,
    /// `(offset, len)` per `pk - min_pk`; `len == u32::MAX` denotes absent/tombstone.
    slots: Vec<(u32, u32)>,
}

fn table_cache() -> &'static DashMap<WireCacheKey, Arc<DenseWireRows>> {
    static CACHE: OnceLock<DashMap<WireCacheKey, Arc<DenseWireRows>>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

fn range_hits() -> &'static DashMap<WireCacheKey, AtomicU32> {
    static HITS: OnceLock<DashMap<WireCacheKey, AtomicU32>> = OnceLock::new();
    HITS.get_or_init(DashMap::new)
}

/// Evict cached pre-encoded wire rows for a dropped/truncated table (`20-3`).
pub(crate) fn evict_table(store: &Store, table_id: u32) {
    crate::sql::pg::fast_wire_cache::evict_table(store, table_id);
    let key = cache_key(store, table_id);
    table_cache().remove(&key);
    range_hits().remove(&key);
}

/// Evict all cached pre-encoded wire rows belonging to `store` (`20-3`).
pub(crate) fn evict_store(store: &Store) {
    crate::sql::pg::fast_wire_cache::evict_store(store);
    let ptr = (store as *const Store) as usize;
    let ph = fnv64(store::db_path(store).to_string_lossy().as_bytes());
    table_cache().retain(|k, _| !(k.store_ptr == ptr && k.path_hash == ph));
    range_hits().retain(|k, _| !(k.store_ptr == ptr && k.path_hash == ph));
}

/// Try serving `[lo..=hi]` directly from a `write_epoch`-valid pre-encoded MySQL row cache.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_append_cached_range(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    lo: i64,
    hi: i64,
    seq: &mut u8,
    out: &mut BytesMut,
    conn_slot: &mut Option<Arc<DenseWireRows>>,
) -> bool {
    let schema_ptr = (schema as *const TableSchema) as usize;
    let snap = if let Some(local) = conn_slot.as_ref() {
        if local.table_id == schema.id
            && local.schema_ptr == schema_ptr
            && local.epoch_cell.load(Ordering::Acquire) == local.write_epoch
        {
            Some(Arc::clone(local))
        } else {
            None
        }
    } else {
        None
    };
    let snap = match snap {
        Some(s) => Some(s),
        None => {
            if lo == hi && table_cache().is_empty() {
                return false;
            }
            let key = cache_key(store, schema.id);
            let ep = select_htap::current_table_epoch(store, schema.id);
            if let Some(hit) = table_cache().get(&key) {
                if hit.write_epoch == ep && hit.schema_ptr == schema_ptr {
                    let s = Arc::clone(hit.value());
                    *conn_slot = Some(Arc::clone(&s));
                    Some(s)
                } else {
                    drop(hit);
                    table_cache().remove(&key);
                    None
                }
            } else {
                None
            }
        }
    };

    let snap = match snap {
        Some(s) => s,
        None => {
            if lo == hi {
                return false;
            }
            let key = cache_key(store, schema.id);
            let ep = select_htap::current_table_epoch(store, schema.id);
            let hits = range_hits()
                .entry(key)
                .or_insert_with(|| AtomicU32::new(0))
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if hits < WARMUP_RANGE_HITS {
                return false;
            }
            let Some(built) = build_dense_wire_rows(store, schema, read_ts, ep) else {
                return false;
            };
            if select_htap::current_table_epoch(store, schema.id) != ep {
                return false;
            }
            let arc = Arc::new(built);
            if table_cache().len() >= MAX_CACHED_TABLES {
                if let Some(first) = table_cache().iter().next().map(|e| *e.key()) {
                    table_cache().remove(&first);
                }
            }
            table_cache().insert(key, Arc::clone(&arc));
            *conn_slot = Some(Arc::clone(&arc));
            arc
        }
    };

    if hi < lo {
        return true;
    }
    let max_pk = snap.min_pk + (snap.slots.len() as i64) - 1;
    let start_pk = lo.max(snap.min_pk);
    let end_pk = hi.min(max_pk);
    if start_pk > end_pk {
        return true;
    }
    let start_idx = (start_pk - snap.min_pk) as usize;
    let end_idx = (end_pk - snap.min_pk) as usize;
    // Reserve upfront for the whole range reply (~64 B/row) so `out` never reallocates mid-loop.
    out.reserve((end_idx - start_idx + 1) * 64);
    for &(off, len) in &snap.slots[start_idx..=end_idx] {
        if len == u32::MAX {
            continue;
        }
        let ulen = len as usize;
        let uoff = off as usize;
        out.put_u8((ulen & 0xFF) as u8);
        out.put_u8(((ulen >> 8) & 0xFF) as u8);
        out.put_u8(((ulen >> 16) & 0xFF) as u8);
        out.put_u8(*seq);
        *seq = seq.wrapping_add(1);
        out.extend_from_slice(&snap.data[uoff..uoff + ulen]);
    }
    true
}

fn build_dense_wire_rows(
    store: &Store,
    schema: &TableSchema,
    read_ts: u64,
    write_epoch: u64,
) -> Option<DenseWireRows> {
    let pk_idx = schema.column_index(&schema.pk[0])?;
    if schema.columns[pk_idx].sql_type != SqlType::Int {
        return None;
    }
    let mut prefix = Vec::with_capacity(5);
    prefix.push(LATEST_ROW_TAG);
    prefix.extend_from_slice(&schema.id.to_be_bytes());
    let prefixes = [prefix];

    let mut entries: Vec<(i64, u32, u32)> = Vec::new();
    let mut data: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut row_tmp = BytesMut::with_capacity(256);
    let mut min_pk = i64::MAX;
    let mut max_pk = i64::MIN;
    let mut abort = false;

    let res = ops::for_each_prefix(store, &prefixes, &mut |k, v| {
        if k.len() != 14 || k[5] != 0x02 {
            abort = true;
            return false;
        }
        let Some((ts, raw)) = decode_shadow(v) else {
            abort = true;
            return false;
        };
        if ts > read_ts || row::is_prepared(raw) {
            abort = true;
            return false;
        }
        let enc = u64::from_be_bytes([k[6], k[7], k[8], k[9], k[10], k[11], k[12], k[13]]);
        let pk = (enc ^ (1u64 << 63)) as i64;
        row_tmp.clear();
        match encode_raw_row_payload(schema, raw, &mut row_tmp) {
            Ok(true) => {
                if row_tmp.len() >= 0x00FF_FFFF {
                    abort = true;
                    return false;
                }
                let off = data.len() as u32;
                let len = row_tmp.len() as u32;
                data.extend_from_slice(&row_tmp);
                entries.push((pk, off, len));
                if pk < min_pk { min_pk = pk; }
                if pk > max_pk { max_pk = pk; }
                if entries.len() > MAX_DENSE_SPAN as usize {
                    abort = true;
                    return false;
                }
            }
            Ok(false) => {}
            Err(()) => {
                abort = true;
                return false;
            }
        }
        true
    });
    if res.is_err() || abort || entries.is_empty() {
        return None;
    }
    let span = max_pk.checked_sub(min_pk)?;
    if !(0..MAX_DENSE_SPAN).contains(&span) {
        return None;
    }
    let mut slots = vec![(0u32, u32::MAX); (span as usize) + 1];
    for (pk, off, len) in entries {
        slots[(pk - min_pk) as usize] = (off, len);
    }
    Some(DenseWireRows {
        table_id: schema.id,
        schema_ptr: (schema as *const TableSchema) as usize,
        write_epoch,
        epoch_cell: select_htap::table_epoch_handle(store, schema.id),
        min_pk,
        data,
        slots,
    })
}
