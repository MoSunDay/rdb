//! M3 read path over columnar segments: decode the Live segments the
//! registry tracks for a table and concatenate them into plain rows.
//!
//! Visibility is segment-level: a scan returns every `Live` segment
//! with `commit_ts <= read_ts` plus, for an open txn, its own staged
//! appends. Prepared 2PC segments never reach the registry, hence
//! never appear here. Columnar tables have no pk ordering: rows come
//! back in segment order, insertion order within a segment.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use crate::sql::columnar::decode;

const SEGMENT_CACHE_CAP: usize = 64;

type SegmentKey = (PathBuf, u32, u64);
type CachedRows = Arc<Vec<Vec<Value>>>;

#[derive(Default)]
struct SegmentCache {
    entries: HashMap<SegmentKey, (CachedRows, u64)>,
    clock: u64,
}

static SEGMENT_CACHE: OnceLock<Mutex<SegmentCache>> = OnceLock::new();

fn seg_cache() -> &'static Mutex<SegmentCache> {
    SEGMENT_CACHE.get_or_init(|| Mutex::new(SegmentCache::default()))
}

fn cache_get(key: &(PathBuf, u32, u64)) -> Option<Arc<Vec<Vec<Value>>>> {
    let mut guard = seg_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let c = &mut *guard;
    let next_tick = c.clock.wrapping_add(1);
    if let Some((rows, tick)) = c.entries.get_mut(key) {
        c.clock = next_tick;
        *tick = next_tick;
        return Some(Arc::clone(rows));
    }
    None
}

fn cache_put(key: (PathBuf, u32, u64), rows: Arc<Vec<Vec<Value>>>) {
    let mut guard = seg_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let c = &mut *guard;
    c.clock = c.clock.wrapping_add(1);
    let tick = c.clock;
    if !c.entries.contains_key(&key) && c.entries.len() >= SEGMENT_CACHE_CAP {
        if let Some(evict) = c
            .entries
            .iter()
            .min_by_key(|(_, (_, t))| *t)
            .map(|(k, _)| k.clone())
        {
            c.entries.remove(&evict);
        }
    }
    c.entries.insert(key, (rows, tick));
}
use crate::sql::columnar::meta::SegmentState;
use crate::sql::columnar::registry_of;
use crate::sql::columnar::writer;
use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::catalog;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::state::Shared;

/// Decode one segment file's bytes into full-width rows (schema order).
pub fn decode_segment(bytes: &[u8], schema: &TableSchema) -> SqlResult<Vec<Vec<Value>>> {
    let (footer, _region) =
        decode::open(bytes).map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
    if footer.columns.len() != schema.columns.len() {
        return Err(SqlError::new(
            ErrorCode::Unknown,
            format!(
                "columnar segment width mismatch: file has {} columns, table '{}' has {}",
                footer.columns.len(),
                schema.name,
                schema.columns.len()
            ),
        ));
    }
    let num_rows = usize::try_from(footer.num_rows)
        .map_err(|e| SqlError::new(ErrorCode::Unknown, e.to_string()))?;
    let mut columns = Vec::with_capacity(footer.columns.len());
    for (col, def) in footer.columns.iter().zip(&schema.columns) {
        // Columns decode by POSITION with the schema's type for that
        // ordinal; a ragged column is a corrupt segment.
        let values = decode::decode_column(bytes, col, def.sql_type)
            .map_err(|e| SqlError::new(ErrorCode::Unknown, e))?;
        if values.len() != num_rows {
            return Err(SqlError::new(
                ErrorCode::Unknown,
                format!(
                    "columnar segment column '{}' is ragged: {} values for {} rows",
                    col.name,
                    values.len(),
                    num_rows
                ),
            ));
        }
        columns.push(values);
    }
    let mut rows = Vec::with_capacity(num_rows);
    for r in 0..num_rows {
        rows.push(columns.iter().map(|c| c[r].clone()).collect());
    }
    Ok(rows)
}

/// Locally visible rows of one columnar table at `read_ts`; `overlay`
/// (the open txn's staged appends for this table, if any) is appended
/// last.
///
/// Every `Live` segment with `commit_ts <= read_ts` contributes its
/// rows, segments ordered by `(commit_ts, segment_id)`, rows within a
/// segment in insertion order. Note the registry insert happens just
/// after the commit batch lands, so a same-node reader can miss a
/// just-committed segment for a few µs (benign: a brief miss of
/// committed data, never uncommitted data).
pub fn scan_local(
    shared: &Shared,
    schema: &TableSchema,
    read_ts: u64,
    overlay: Option<&[Vec<Value>]>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut metas: Vec<_> = registry_of(shared)
        .segments(schema.id)
        .into_iter()
        .filter(|m| m.state == SegmentState::Live && m.commit_ts <= read_ts)
        .collect();
    metas.sort_by_key(|m| (m.commit_ts, m.segment_id));
    let dir = writer::columnar_dir(&shared.conf);
    let mut rows = Vec::new();
    for m in &metas {
        let seg_path = dir.join(&m.file);
        let cache_key = (seg_path.clone(), m.table_id, m.segment_id);
        if let Some(cached) = cache_get(&cache_key) {
            rows.extend(cached.iter().cloned());
            continue;
        }
        let bytes = std::fs::read(&seg_path).map_err(|e| {
            SqlError::new(
                ErrorCode::Unknown,
                format!("columnar segment {}: {e}", m.file),
            )
        })?;
        let decoded = Arc::new(decode_segment(&bytes, schema)?);
        cache_put(cache_key, Arc::clone(&decoded));
        rows.extend(decoded.iter().cloned());
    }
    if let Some(ov) = overlay {
        rows.extend(ov.iter().cloned());
    }
    Ok(rows)
}

/// Participant-side answer to `ScanColumnar`: schema by id (like
/// `scan::band_rows`), must be columnar, local scan without overlay.
pub fn table_rows(shared: &Shared, table_id: u32, read_ts: u64) -> SqlResult<Vec<Vec<Value>>> {
    let schema = catalog::list_tables(shared)
        .into_iter()
        .find(|s| s.id == table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    if !schema.engine.is_columnar() {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("table '{}' is not columnar", schema.name),
        ));
    }
    scan_local(shared, &schema, read_ts, None)
}

const COLUMNAR_BLOCKING_DECODE_THRESHOLD: usize = 256 * 1024;

/// Non-blocking async scan of locally visible columnar segments at `read_ts`.
/// Uses `tokio::fs::read` and offloads large segment decodes to the blocking pool
/// so tokio worker threads are never stalled.
pub async fn scan_local_async(
    shared: &Shared,
    schema: &TableSchema,
    read_ts: u64,
    overlay: Option<&[Vec<Value>]>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut metas: Vec<_> = registry_of(shared)
        .segments(schema.id)
        .into_iter()
        .filter(|m| m.state == SegmentState::Live && m.commit_ts <= read_ts)
        .collect();
    metas.sort_by_key(|m| (m.commit_ts, m.segment_id));
    let dir = writer::columnar_dir(&shared.conf);
    let mut rows = Vec::new();
    for m in &metas {
        let seg_path = dir.join(&m.file);
        let cache_key = (seg_path.clone(), m.table_id, m.segment_id);
        if let Some(cached) = cache_get(&cache_key) {
            rows.extend(cached.iter().cloned());
            continue;
        }
        let bytes = tokio::fs::read(&seg_path).await.map_err(|e| {
            SqlError::new(
                ErrorCode::Unknown,
                format!("columnar segment {}: {e}", m.file),
            )
        })?;
        let decoded = if bytes.len() >= COLUMNAR_BLOCKING_DECODE_THRESHOLD {
            let schema_owned = schema.clone();
            tokio::task::spawn_blocking(move || decode_segment(&bytes, &schema_owned))
                .await
                .map_err(|e| {
                    SqlError::new(ErrorCode::Unknown, format!("columnar decode join: {e}"))
                })??
        } else {
            decode_segment(&bytes, schema)?
        };
        let arc = Arc::new(decoded);
        cache_put(cache_key, Arc::clone(&arc));
        rows.extend(arc.iter().cloned());
    }
    if let Some(ov) = overlay {
        rows.extend(ov.iter().cloned());
    }
    Ok(rows)
}

/// Async participant-side answer to `ScanColumnar`.
pub async fn table_rows_async(
    shared: &Shared,
    table_id: u32,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    let schema = catalog::list_tables(shared)
        .into_iter()
        .find(|s| s.id == table_id)
        .ok_or_else(|| SqlError::new(ErrorCode::Unknown, format!("table id {table_id} unknown")))?;
    if !schema.engine.is_columnar() {
        return Err(SqlError::new(
            ErrorCode::NotSupported,
            format!("table '{}' is not columnar", schema.name),
        ));
    }
    scan_local_async(shared, &schema, read_ts, None).await
}
