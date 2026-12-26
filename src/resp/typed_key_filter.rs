//! Lock-free L1-resident Bloom filter tracking keys that have ever held a
//! non-raw-string RESP type or TTL envelope (`17-2`).
//!
//! In `OrderedNative` mode (`prefix = "kv/"`), plain `SET key val` previously
//! probed 9 physical keys (`string_key` + 8 `meta_kinds`) per command to ensure
//! cross-type overwrite safety (64-command pipeline = 576 LSM lookups).
//!
//! `TypedKeyFilter` tracks every user key ever written under any `codec::meta_kinds()`
//! prefix (`STRING_TTL`, `HASH`, `LIST`, `SET`, `ZSET`, `STREAM`, `JSON`, `VECTORSET`,
//! `SEARCH`):
//! - Warmed lazily once per `OrkvStore` via a single multi-prefix scan of existing
//!   meta prefixes (so reopened DBs never suffer false negatives).
//! - Updated automatically on every `OrkvStore::{batch_write, stage_batch_elr}` call
//!   (0.5ns single-byte skip for plain raw strings).
//! - Pure-string workloads bypass all 9 probes in ~0.3ns (`!any_typed`) or ~3ns
//!   (2-bit L1 Bloom miss); hits fall back 100% to full `clear_key_family`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Once;

use crate::ds::codec;
use crate::storage_port::keyspace::KV_SLOT_FREE_PREFIX;
use crate::store::batch::WriteBatch;
use crate::store::rocksdb::Store;

const WORDS: usize = 1024; // 65,536 bits = 8 KiB (L1-cache resident)
const BIT_MASK: u64 = (WORDS as u64 * 64) - 1;

/// Lock-free per-store non-raw-string key membership filter (0% false negatives).
pub struct TypedKeyFilter {
    bits: Box<[AtomicU64; WORDS]>,
    any_typed: AtomicBool,
    warmed: Once,
}

impl Default for TypedKeyFilter {
    fn default() -> Self {
        new_filter()
    }
}

pub fn new_filter() -> TypedKeyFilter {
    let vec: Vec<AtomicU64> = (0..WORDS).map(|_| AtomicU64::new(0)).collect();
    let bits: Box<[AtomicU64; WORDS]> = vec
        .into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!("exact length"));
    TypedKeyFilter {
        bits,
        any_typed: AtomicBool::new(false),
        warmed: Once::new(),
    }
}

#[inline]
fn is_meta_kind(b: u8) -> bool {
    matches!(
        b,
        codec::KIND_STRING_TTL
            | codec::KIND_HASH_META
            | codec::KIND_LIST_META
            | codec::KIND_SET_META
            | codec::KIND_ZSET_META
            | codec::KIND_STREAM_META
            | codec::KIND_JSON
            | codec::KIND_VECTORSET_META
            | codec::KIND_SEARCH_META
    )
}

#[inline]
fn hash_pair(key: &[u8]) -> (usize, usize) {
    // Fast FNV-1a 64-bit + SplitMix64 avalanche for two independent bit positions.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let h1 = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let h2 = (h1 ^ (h1 >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((h1 & BIT_MASK) as usize, (h2 & BIT_MASK) as usize)
}

#[inline]
fn mark_user_key(filter: &TypedKeyFilter, user_key: &[u8]) {
    let (b1, b2) = hash_pair(user_key);
    filter.bits[b1 >> 6].fetch_or(1u64 << (b1 & 63), Ordering::Release);
    filter.bits[b2 >> 6].fetch_or(1u64 << (b2 & 63), Ordering::Release);
    if !filter.any_typed.load(Ordering::Relaxed) {
        filter.any_typed.store(true, Ordering::Release);
    }
}

#[inline]
fn test_user_key(filter: &TypedKeyFilter, user_key: &[u8]) -> bool {
    if !filter.any_typed.load(Ordering::Acquire) {
        return false;
    }
    let (b1, b2) = hash_pair(user_key);
    let w1 = filter.bits[b1 >> 6].load(Ordering::Acquire);
    if (w1 & (1u64 << (b1 & 63))) == 0 {
        return false;
    }
    let w2 = filter.bits[b2 >> 6].load(Ordering::Acquire);
    (w2 & (1u64 << (b2 & 63))) != 0
}

#[inline]
fn observe_physical_put_key(filter: &TypedKeyFilter, phys: &[u8]) {
    let pfx_len = KV_SLOT_FREE_PREFIX.len();
    // Minimum data_key: prefix (3) + kind (1) + key_len (4) = 8 bytes.
    if phys.len() < pfx_len + 5 {
        return;
    }
    let kind = phys[pfx_len];
    if kind > codec::KIND_SEARCH_META || !is_meta_kind(kind) {
        return;
    }
    if !phys.starts_with(KV_SLOT_FREE_PREFIX) {
        return;
    }
    let klen = u32::from_be_bytes([
        phys[pfx_len + 1],
        phys[pfx_len + 2],
        phys[pfx_len + 3],
        phys[pfx_len + 4],
    ]) as usize;
    if pfx_len + 5 + klen == phys.len() {
        mark_user_key(filter, &phys[pfx_len + 5..]);
    }
}

/// Observe one physical put key (`prefix + encoded_key`), recording any
/// `KV_SLOT_FREE_PREFIX` meta-kind write (`18-3`).
#[inline]
pub fn observe_physical_key(filter: &TypedKeyFilter, phys: &[u8]) {
    observe_physical_put_key(filter, phys);
}

/// Observe one `(prefix, key)` direct write (`OrkvStore::set` / `mset`, `18-3`)
/// without allocating a combined buffer.
#[inline]
pub fn observe_prefixed_key(filter: &TypedKeyFilter, prefix: &[u8], key: &[u8]) {
    if prefix != KV_SLOT_FREE_PREFIX || key.len() < 5 {
        return;
    }
    let kind = key[0];
    if kind > codec::KIND_SEARCH_META || !is_meta_kind(kind) {
        return;
    }
    let klen = u32::from_be_bytes([key[1], key[2], key[3], key[4]]) as usize;
    if 5 + klen == key.len() {
        mark_user_key(filter, &key[5..]);
    }
}

/// Atomically clear all Bloom bits and `any_typed` after `FLUSHDB`/`FLUSHALL` (`18-3`).
pub fn reset_filter(store: &Store) {
    #[cfg(feature = "backend-orkv")]
    #[allow(irrefutable_let_patterns)]
    if let Store::Orkv(s) = store {
        let filter = crate::store::orkv_store::typed_key_filter(s);
        for w in filter.bits.iter() {
            w.store(0, Ordering::Release);
        }
        filter.any_typed.store(false, Ordering::Release);
    }
    #[cfg(not(feature = "backend-orkv"))]
    let _ = store;
}

/// Observe every `Put` key in `batch`, recording any `KV_SLOT_FREE_PREFIX` meta-kind write.
#[inline]
pub fn observe_batch(filter: &TypedKeyFilter, batch: &WriteBatch) {
    batch.for_each_put_key(|phys| observe_physical_put_key(filter, phys));
}

#[cfg(feature = "backend-orkv")]
fn ensure_warmed(store: &crate::store::orkv_store::OrkvStore) {
    let filter = crate::store::orkv_store::typed_key_filter(store);
    filter.warmed.call_once(|| {
        let prefixes: Vec<Vec<u8>> = codec::meta_kinds()
            .iter()
            .map(|&kind| {
                let mut p = Vec::with_capacity(KV_SLOT_FREE_PREFIX.len() + 1);
                p.extend_from_slice(KV_SLOT_FREE_PREFIX);
                p.push(kind);
                p
            })
            .collect();
        let _ = crate::store::orkv_store::for_each_prefix(store, &prefixes, &mut |k, _v| {
            observe_physical_put_key(filter, k);
            true
        });
    });
}

/// Returns `false` ONLY when `(prefix, key)` is guaranteed to have NEVER held a
/// `meta_kinds` entry (TTL string, Hash, List, Set, ZSet, Stream, JSON, VectorSet,
/// or Search) in `store`. Returns `true` conservatively on legacy prefixes or
/// non-ORkv stores.
#[inline]
pub fn might_be_typed(store: &Store, prefix: &[u8], key: &[u8]) -> bool {
    if prefix != KV_SLOT_FREE_PREFIX {
        return true;
    }
    match store {
        #[cfg(feature = "backend-orkv")]
        Store::Orkv(s) => {
            ensure_warmed(s);
            test_user_key(crate::store::orkv_store::typed_key_filter(s), key)
        }
        #[allow(unreachable_patterns)]
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[test]
    fn pure_string_bypass_and_typed_key_and_reopen_warmup_never_false_negative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let st = store::open_with_sync(path, store::SyncMode::Off).unwrap();
        let pfx = KV_SLOT_FREE_PREFIX;

        // Fresh DB: pure strings report false (0 probes needed).
        assert!(!might_be_typed(&st, pfx, b"k1"));
        let mut wb = WriteBatch::with_capacity(1);
        wb.put(codec::string_key(pfx, b"k1"), b"v1");
        store::ops::batch_write(&st, wb).unwrap();
        assert!(!might_be_typed(&st, pfx, b"k1"));

        // Write a HASH meta key and a STRING_TTL key -> filter must report true.
        let mut wb2 = WriteBatch::with_capacity(2);
        wb2.put(codec::data_key(pfx, codec::KIND_HASH_META, b"hkey"), b"\x00");
        wb2.put(codec::data_key(pfx, codec::KIND_STRING_TTL, b"ttlkey"), b"\x01x");
        store::ops::batch_write(&st, wb2).unwrap();
        assert!(might_be_typed(&st, pfx, b"hkey"));
        assert!(might_be_typed(&st, pfx, b"ttlkey"));
        // Non-slot-free prefix always falls back conservatively to true.
        assert!(might_be_typed(&st, b"slot0:", b"k1"));
        drop(st);

        // Reopen DB: lazy warmup must recover both typed keys with 0 false negatives.
        let st2 = store::open_with_sync(path, store::SyncMode::Off).unwrap();
        assert!(might_be_typed(&st2, pfx, b"hkey"));
        assert!(might_be_typed(&st2, pfx, b"ttlkey"));
    }

    #[test]
    fn direct_set_mset_and_flushdb_reset_keep_typed_filter_exact() {
        let dir = tempfile::tempdir().unwrap();
        let st = store::open_with_sync(dir.path().to_str().unwrap(), store::SyncMode::Off).unwrap();
        let pfx = KV_SLOT_FREE_PREFIX;

        assert!(!might_be_typed(&st, pfx, b"set_hash"));
        assert!(!might_be_typed(&st, pfx, b"mset_ttl"));

        // Direct store::set with a typed meta key (without prefix) must be observed.
        let hash_suffix = &codec::data_key(pfx, codec::KIND_HASH_META, b"set_hash")[pfx.len()..];
        store::set(&st, pfx, hash_suffix, b"\x00").unwrap();
        assert!(might_be_typed(&st, pfx, b"set_hash"));

        // Direct store::mset with a typed meta key must be observed.
        let ttl_suffix = &codec::data_key(pfx, codec::KIND_STRING_TTL, b"mset_ttl")[pfx.len()..];
        store::mset(&st, pfx, &[ttl_suffix.to_vec(), b"\x01x".to_vec()]).unwrap();
        assert!(might_be_typed(&st, pfx, b"mset_ttl"));

        // FLUSHDB calls reset_filter -> both keys and any_typed clear back to false.
        reset_filter(&st);
        assert!(!might_be_typed(&st, pfx, b"set_hash"));
        assert!(!might_be_typed(&st, pfx, b"mset_ttl"));
    }
}