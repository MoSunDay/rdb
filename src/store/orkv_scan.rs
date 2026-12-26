//! Ordered scan & prefix-walk helpers for [`super::OrkvStore`] (split out to
//! stay strictly within the 400-line new-file guardrail).

use orkv::CF_KV;
use orkv_lsm::{
    lsm_acquire_durable_snapshot, lsm_first_key_from, lsm_for_each_at, lsm_for_each_down_from_at,
    lsm_snapshot_for_each, LsmEngine,
};
use orkv_rdb_compat as compat;

use super::{ro_lsm, OrkvInner, OrkvStore};
use crate::store::ops::KvPairs;
use crate::store::rocksdb::key_upper_bound;

fn key_successor(from: &[u8]) -> Vec<u8> {
    let mut next = Vec::with_capacity(from.len() + 1);
    next.extend_from_slice(from);
    next.push(0);
    next
}

pub fn iter_prefix(store: &OrkvStore, prefix: &[u8]) -> KvPairs {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::iter_prefix(s, prefix),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            let upper = key_upper_bound(prefix);
            let mut out = Vec::new();
            let _ = lsm_for_each_at(
                &lsm,
                CF_KV,
                Some(prefix),
                upper.as_deref(),
                Some(prefix),
                u64::MAX,
                false,
                false,
                0,
                |k, v| {
                    out.push((k.to_vec(), v.to_vec()));
                    true
                },
            );
            out
        }
    }
}

fn for_each_prefix_lsm(
    lsm: &LsmEngine,
    prefixes: &[Vec<u8>],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    if prefixes.is_empty() {
        return Ok(());
    }
    let snap = lsm_acquire_durable_snapshot(lsm).map_err(|e| e.to_string())?;
    let mut stopped = false;
    for pfx in prefixes {
        if stopped {
            break;
        }
        let upper = key_upper_bound(pfx);
        lsm_snapshot_for_each(
            lsm,
            &snap,
            CF_KV,
            Some(pfx.as_slice()),
            upper.as_deref(),
            Some(pfx.as_slice()),
            false,
            false,
            0,
            |k, v| {
                if !k.starts_with(pfx.as_slice()) {
                    return false;
                }
                if !f(k, v) {
                    stopped = true;
                    return false;
                }
                true
            },
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn for_each_prefix(
    store: &OrkvStore,
    prefixes: &[Vec<u8>],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => for_each_prefix_lsm(&compat::inner_db(s).lsm, prefixes, f),
        OrkvInner::ReadOnly(lock) => for_each_prefix_lsm(&ro_lsm(lock), prefixes, f),
    }
}

pub fn for_each_from(
    store: &OrkvStore,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::for_each_from(s, from, excl_from, f),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            let start = if excl_from {
                key_successor(from)
            } else {
                from.to_vec()
            };
            lsm_for_each_at(
                &lsm,
                CF_KV,
                Some(&start),
                None,
                None,
                u64::MAX,
                false,
                false,
                0,
                |k, v| f(k, v),
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
    }
}

pub fn for_each_range(
    store: &OrkvStore,
    lower: &[u8],
    upper: &[u8],
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    let up = (!upper.is_empty()).then_some(upper);
    match &store.inner {
        OrkvInner::ReadWrite(s) => lsm_for_each_at(
            &compat::inner_db(s).lsm,
            CF_KV,
            Some(lower),
            up,
            None,
            u64::MAX,
            false,
            false,
            0,
            |k, v| f(k, v),
        )
        .map(|_| ())
        .map_err(|e| e.to_string()),
        OrkvInner::ReadOnly(lock) => lsm_for_each_at(
            &ro_lsm(lock),
            CF_KV,
            Some(lower),
            up,
            None,
            u64::MAX,
            false,
            false,
            0,
            |k, v| f(k, v),
        )
        .map(|_| ())
        .map_err(|e| e.to_string()),
    }
}

pub fn for_each_down_from(
    store: &OrkvStore,
    from: &[u8],
    excl_from: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> bool,
) -> Result<(), String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::for_each_down_from(s, from, excl_from, f),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            lsm_for_each_down_from_at(&lsm, CF_KV, from, excl_from, u64::MAX, |k, v| f(k, v))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
    }
}

pub fn prefix_iter_collect(
    store: &OrkvStore,
    prefix: &[u8],
    limit: usize,
) -> Result<KvPairs, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::prefix_iter_collect(s, prefix, limit),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            let upper = key_upper_bound(prefix);
            let mut out = Vec::new();
            lsm_for_each_at(
                &lsm,
                CF_KV,
                Some(prefix),
                upper.as_deref(),
                Some(prefix),
                u64::MAX,
                false,
                false,
                limit,
                |k, v| {
                    out.push((k.to_vec(), v.to_vec()));
                    true
                },
            )
            .map_err(|e| e.to_string())?;
            Ok(out)
        }
    }
}

pub fn prefix_keys_collect(store: &OrkvStore, prefix: &[u8], limit: usize) -> Vec<Vec<u8>> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::prefix_keys_collect(s, prefix, limit),
        OrkvInner::ReadOnly(lock) => {
            let lsm = ro_lsm(lock);
            let upper = key_upper_bound(prefix);
            let mut out = Vec::new();
            let _ = lsm_for_each_at(
                &lsm,
                CF_KV,
                Some(prefix),
                upper.as_deref(),
                Some(prefix),
                u64::MAX,
                false,
                false,
                limit,
                |k, _| {
                    out.push(k.to_vec());
                    true
                },
            );
            out
        }
    }
}

pub fn first_key_from(store: &OrkvStore, from: &[u8]) -> Result<Option<Vec<u8>>, String> {
    match &store.inner {
        OrkvInner::ReadWrite(s) => compat::first_key_from(s, from),
        OrkvInner::ReadOnly(lock) => {
            lsm_first_key_from(&ro_lsm(lock), CF_KV, from, u64::MAX).map_err(|e| e.to_string())
        }
    }
}

pub fn for_each_batch(
    store: &OrkvStore,
    reqs: &[crate::store::ops::BatchScanReq<'_>],
    f: crate::store::ops::BatchScanCb<'_>,
) -> Result<(), String> {
    if reqs.is_empty() {
        return Ok(());
    }
    let mut run = |lsm: &LsmEngine| -> Result<(), String> {
        let snap = lsm_acquire_durable_snapshot(lsm).map_err(|e| e.to_string())?;
        let mut succ_buf = Vec::with_capacity(64);
        for (idx, req) in reqs.iter().enumerate() {
            let lower_slice: &[u8] = if req.excl_lower {
                succ_buf.clear();
                succ_buf.extend_from_slice(req.lower);
                succ_buf.push(0);
                &succ_buf
            } else {
                req.lower
            };
            lsm_snapshot_for_each(
                lsm,
                &snap,
                CF_KV,
                Some(lower_slice),
                req.upper,
                req.prefix_hint,
                false,
                req.keys_only,
                req.limit,
                |k, v| f(idx, k, v),
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    match &store.inner {
        OrkvInner::ReadWrite(s) => run(&compat::inner_db(s).lsm),
        OrkvInner::ReadOnly(lock) => run(&ro_lsm(lock)),
    }
}
