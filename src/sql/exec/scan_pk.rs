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
