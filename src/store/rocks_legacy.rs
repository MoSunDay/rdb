//! Optional legacy RocksDB backend (`--features backend-rocksdb`).
//!
//! Retired as the default backend in Stage 2 (`06-1`) in favor of ORkv; retained
//! strictly behind `backend-rocksdb` for A/B benchmarking and rollback drills.

use std::path::Path;

use rocksdb::{BlockBasedOptions, Direction, IteratorMode, Options, ReadOptions, WriteOptions, DB};

use super::batch::{into_rocks_batch, WriteBatch};
use super::ops::KvPairs;
use super::rocksdb::key_upper_bound;

pub struct RocksStore {
    pub(crate) db: DB,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<RocksStore>();
};

pub(crate) fn sync_write_opts() -> WriteOptions {
    let mut wo = WriteOptions::default();
    wo.set_sync(true);
    wo
}

pub fn open(path: &str) -> Result<RocksStore, String> {
    let mut opts = Options::default();
    opts.create_if_missing(true);
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    opts.increase_parallelism(cpus as i32);
    opts.set_write_buffer_size(64 << 20);
    opts.set_enable_pipelined_write(true);
    opts.set_max_write_buffer_number(4);
    let mut table_opts = BlockBasedOptions::default();
    table_opts.set_bloom_filter(10.0, false);
    opts.set_block_based_table_factory(&table_opts);
    DB::open(&opts, path)
        .map(|db| RocksStore { db })
        .map_err(|e| e.to_string())
}

pub fn open_read_only(path: &str) -> Result<RocksStore, String> {
    let opts = Options::default();
    DB::open_for_read_only(&opts, path, false)
        .map(|db| RocksStore { db })
        .map_err(|e| e.to_string())
}

pub fn open_secondary(path: &str, secondary_path: &str) -> Result<RocksStore, String> {
    let mut opts = Options::default();
    opts.set_max_open_files(-1);
    DB::open_as_secondary(&opts, path, secondary_path)
        .map(|db| RocksStore { db })
        .map_err(|e| e.to_string())
}

pub fn try_catch_up(store: &RocksStore) -> Result<(), String> {
    store
        .db
        .try_catch_up_with_primary()
        .map_err(|e| e.to_string())
}

pub fn db_path(store: &RocksStore) -> &Path {
    store.db.path()
}

pub fn latest_sequence_number(store: &RocksStore) -> u64 {
    store.db.latest_sequence_number()
}

fn prefixed(prefix: &[u8], key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + key.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(key);
    out
}

pub fn get(store: &RocksStore, prefix: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>, String> {
    store
        .db
        .get(prefixed(prefix, key))
        .map_err(|e| e.to_string())
}

pub fn get_physical(store: &RocksStore, physical: &[u8]) -> Result<Option<Vec<u8>>, String> {
    store.db.get(physical).map_err(|e| e.to_string())
}

pub fn set(store: &RocksStore, prefix: &[u8], key: &[u8], val: &[u8]) -> Result<(), String> {
    store
        .db
        .put_opt(prefixed(prefix, key), val, &sync_write_opts())
        .map_err(|e| e.to_string())
}

pub fn del(store: &RocksStore, prefix: &[u8], key: &[u8]) -> Result<bool, String> {
    let item = prefixed(prefix, key);
    let existed = store.db.get(&item).map_err(|e| e.to_string())?.is_some();
    if existed {
        store
            .db
            .delete_opt(&item, &sync_write_opts())
            .map_err(|e| e.to_string())?;
    }
    Ok(existed)
}

pub fn mget(store: &RocksStore, prefix: &[u8], keys: &[Vec<u8>]) -> Vec<Vec<u8>> {
    keys.iter()
        .map(|k| get(store, prefix, k).ok().flatten().unwrap_or_default())
        .collect()
}

pub fn multi_get_physical(
    store: &RocksStore,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Vec<u8>>>, String> {
    let raw = store.db.multi_get(keys);
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        out.push(item.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

pub fn mset(store: &RocksStore, prefix: &[u8], pairs: &[Vec<u8>]) -> Result<(), String> {
    let mut wb = rocksdb::WriteBatch::default();
    for pair in pairs.as_chunks::<2>().0 {
        wb.put(prefixed(prefix, &pair[0]), &pair[1]);
    }
    store
        .db
        .write_opt(wb, &sync_write_opts())
        .map_err(|e| e.to_string())
}

pub fn size(store: &RocksStore) -> u64 {
    store
        .db
        .property_value("rocksdb.estimate-num-keys")
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

pub fn iter_prefix(store: &RocksStore, prefix: &[u8]) -> KvPairs {
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_lower_bound(prefix.to_vec());
    if let Some(upper) = key_upper_bound(prefix) {
        ropts.set_iterate_upper_bound(upper);
    }
    store
        .db
        .iterator_opt(IteratorMode::From(prefix, Direction::Forward), ropts)
        .map_while(Result::ok)
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect()
}

pub fn batch_write(store: &RocksStore, batch: WriteBatch) -> Result<(), String> {
    store
        .db
        .write_opt(into_rocks_batch(batch), &sync_write_opts())
        .map_err(|e| e.to_string())
}

pub fn delete_range(store: &RocksStore, lower: &[u8], upper: &[u8]) -> Result<(), String> {
    if upper.is_empty() {
        let mut batch = WriteBatch::default();
        for_each_from(store, lower, false, &mut |k, _| {
            batch.delete(k);
            true
        })?;
        return batch_write(store, batch);
    }
    let mut batch = WriteBatch::default();
    batch.delete_range(lower, upper);
    batch_write(store, batch)
}

pub fn for_each_prefix(
    store: &RocksStore,
    prefixes: &[Vec<u8>],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    let mut iter = store.db.raw_iterator_opt(ReadOptions::default());
    for prefix in prefixes {
        iter.seek(prefix.as_slice());
        while iter.valid() {
            let (Some(k), Some(v)) = (iter.key(), iter.value()) else {
                break;
            };
            if !k.starts_with(prefix.as_slice()) {
                break;
            }
            if !f(k, v) {
                return Ok(());
            }
            iter.next();
        }
    }
    Ok(())
}

pub fn for_each_from(
    store: &RocksStore,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_lower_bound(from.to_vec());
    let mut iter = store
        .db
        .iterator_opt(IteratorMode::From(from, Direction::Forward), ropts);
    let mut skip_leading = excl_from;
    for item in &mut iter {
        let (k, v) = item.map_err(|e| e.to_string())?;
        if skip_leading {
            skip_leading = false;
            if k.as_ref() == from {
                continue;
            }
        }
        if !f(&k, &v) {
            break;
        }
    }
    Ok(())
}

pub fn for_each_down_from(
    store: &RocksStore,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    let mut upper = from.to_vec();
    upper.push(0);
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_upper_bound(upper);
    let mut iter = store
        .db
        .iterator_opt(IteratorMode::From(from, Direction::Reverse), ropts);
    let mut skip_leading = excl_from;
    for item in &mut iter {
        let (k, v) = item.map_err(|e| e.to_string())?;
        if skip_leading {
            skip_leading = false;
            if k.as_ref() == from {
                continue;
            }
        }
        if !f(&k, &v) {
            break;
        }
    }
    Ok(())
}

pub fn prefix_iter_collect(
    store: &RocksStore,
    prefix: &[u8],
    limit: usize,
) -> Result<KvPairs, String> {
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_lower_bound(prefix.to_vec());
    if let Some(upper) = key_upper_bound(prefix) {
        ropts.set_iterate_upper_bound(upper);
    }
    let mut out = Vec::new();
    for item in store
        .db
        .iterator_opt(IteratorMode::From(prefix, Direction::Forward), ropts)
    {
        let Ok((k, v)) = item else { break };
        out.push((k.to_vec(), v.to_vec()));
        if limit != 0 && out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

pub fn prefix_keys_collect(store: &RocksStore, prefix: &[u8], limit: usize) -> Vec<Vec<u8>> {
    prefix_iter_collect(store, prefix, limit)
        .map(|pairs| pairs.into_iter().map(|(k, _)| k).collect())
        .unwrap_or_default()
}

pub fn first_key_from(store: &RocksStore, from: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_lower_bound(from.to_vec());
    let mut it = store
        .db
        .iterator_opt(IteratorMode::From(from, Direction::Forward), ropts);
    Ok(it.next().and_then(Result::ok).map(|(k, _)| k.to_vec()))
}

pub fn for_each_range(
    store: &RocksStore,
    lower: &[u8],
    upper: &[u8],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    let mut ropts = ReadOptions::default();
    ropts.set_iterate_lower_bound(lower.to_vec());
    if !upper.is_empty() {
        ropts.set_iterate_upper_bound(upper.to_vec());
    }
    let iter = store
        .db
        .iterator_opt(IteratorMode::From(lower, Direction::Forward), ropts);
    for item in iter {
        let (k, v) = item.map_err(|e| e.to_string())?;
        if !f(&k, &v) {
            break;
        }
    }
    Ok(())
}
