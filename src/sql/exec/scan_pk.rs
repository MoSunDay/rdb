//! Batched PK lookup helper extracted from `scan.rs` to keep every modified
//! file strictly `<= 800` lines.

use std::collections::{BTreeMap, HashSet};

use crate::sql::index;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::row;
use crate::sql::storage::schema::{TableSchema, Value};
use crate::store::{ops, Store};

use super::{keyspace_estimate, INTERVAL_WALK_MIN_KEYS};

pub(crate) fn rows_by_pks(
    store: &Store,
    schema: &TableSchema,
    pks: &[Vec<u8>],
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    if pks.len() <= 1 {
        let mut rows = Vec::with_capacity(pks.len());
        for pk in pks {
            if let Some(values) =
                index::visible_row_at_pk(store, schema, pk, read_ts).map_err(SqlError::from)?
            {
                rows.push(values);
            }
        }
        return Ok(rows);
    }
    let mut best: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    if pks.len() > 64 && schema.ordered_native {
        let wanted: HashSet<&[u8]> = pks.iter().map(Vec::as_slice).collect();
        let lo = crate::storage_port::keyspace::ordered_table_prefix(schema.id);
        let hi = crate::store::key_upper_bound(&lo).unwrap_or_default();
        ops::for_each_range(store, &lo, &hi, &mut |key, val| {
            if let Some((_, tid, pk, ts)) = row::parse_version_key(key) {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && wanted.contains(pk.as_slice())
                    && !best.contains_key(&pk)
                {
                    best.insert(pk, val.to_vec());
                }
            }
            true
        })
        .map_err(SqlError::from)?;
    } else if pks.len() > 64 && keyspace_estimate(store) < INTERVAL_WALK_MIN_KEYS {
        let wanted: HashSet<&[u8]> = pks.iter().map(Vec::as_slice).collect();
        let mut newest: BTreeMap<Vec<u8>, (u64, Vec<u8>)> = BTreeMap::new();
        ops::for_each_from(store, b"0/", false, &mut |key, val| {
            if let Some((_, tid, pk, ts)) = row::parse_version_key(key) {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && wanted.contains(pk.as_slice())
                    && newest.get(&pk).is_none_or(|(prev, _)| ts > *prev)
                {
                    newest.insert(pk, (ts, val.to_vec()));
                }
            }
            true
        })
        .map_err(SqlError::from)?;
        for (pk, (_, raw)) in newest {
            best.insert(pk, raw);
        }
    } else {
        let mut prefixes: Vec<Vec<u8>> = pks
            .iter()
            .map(|pk| row::version_prefix_for(schema, pk))
            .collect();
        prefixes.sort();
        prefixes.dedup();
        ops::for_each_prefix(store, &prefixes, &mut |key, val| {
            if let Some((_, tid, pk, ts)) = row::parse_version_key(key) {
                if tid == schema.id
                    && ts <= read_ts
                    && !row::is_prepared(val)
                    && !best.contains_key(&pk)
                {
                    best.insert(pk, val.to_vec());
                }
            }
            true
        })
        .map_err(SqlError::from)?;
    }
    let mut rows = Vec::with_capacity(pks.len());
    for pk in pks {
        if let Some(raw) = best.get(pk) {
            let (header, values) = row::decode_version(schema, raw).map_err(SqlError::from)?;
            if header == row::HEADER_LIVE {
                rows.push(values);
            }
        }
    }
    Ok(rows)
}

/// Single-seek bounded PK range scan for `ordered_native` tables (06-3).
pub(crate) fn rows_by_pk_range(
    store: &Store,
    schema: &TableSchema,
    lo_key: &[u8],
    hi_key: &[u8],
    limit: Option<usize>,
    read_ts: u64,
) -> SqlResult<Vec<Vec<Value>>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(limit.unwrap_or(64).min(4096));
    let mut last_pk: Vec<u8> = Vec::new();
    let mut have_pk = false;
    let mut decode_err: Option<SqlError> = None;
    ops::for_each_range(store, lo_key, hi_key, &mut |key, val| {
        let Some((_, tid, pk, ts)) = row::parse_version_key(key) else {
            return true;
        };
        if tid != schema.id || ts > read_ts || row::is_prepared(val) {
            return true;
        }
        if have_pk && pk == last_pk {
            return true;
        }
        last_pk = pk;
        have_pk = true;
        match row::decode_version(schema, val) {
            Ok((header, values)) => {
                if header == row::HEADER_LIVE {
                    rows.push(values);
                    if let Some(lim) = limit {
                        if rows.len() >= lim {
                            return false;
                        }
                    }
                }
            }
            Err(e) => {
                decode_err = Some(SqlError::from(e));
                return false;
            }
        }
        true
    })
    .map_err(SqlError::from)?;
    if let Some(e) = decode_err {
        return Err(e);
    }
    Ok(rows)
}
