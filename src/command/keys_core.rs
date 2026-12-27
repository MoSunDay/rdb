//! Storage mechanics shared by the generic key-space commands
//! (sibling `keys.rs`): key resolution, latched deletes, TTL
//! writes and RENAME moves. Enumeration (SCAN/KEYS/RANDOMKEY) lives in
//! `keys_scan.rs`.
//!
//! Free functions over `Shared` + plain enums; every mutation takes the
//! per-user-key latch (encoding: `<slot_prefix> ++ <user_key>`, i.e.
//! `codec::string_key`) and holds it across the awaited write so
//! read-modify-write sequences serialize. Two-key operations (RENAME)
//! lock both latch keys in byte order to avoid ABBA deadlock.

use std::borrow::Cow;
use std::sync::Arc;

use crate::store::WriteBatch;

use crate::ds::codec;
use crate::ds::expire;
use crate::ds::latch;
use crate::state::Shared;
use crate::store::{ops, Store};

/// What one user key currently is. Store errors resolve as `Missing`
/// (key-space reads are best-effort, matching Go).
#[derive(Debug, PartialEq, Eq)]
pub enum KeyState {
    Missing,
    /// Legacy bare `<prefix> ++ <key>` string record (no envelope).
    RawString {
        value: Vec<u8>,
    },
    /// Typed record: meta kind + decoded envelope.
    Enveloped {
        kind: u8,
        expire_ms: u64,
        payload: Vec<u8>,
    },
}

impl KeyState {
    pub fn is_present(&self) -> bool {
        !matches!(self, KeyState::Missing)
    }

    /// Absolute expiry; 0 = no TTL (raw strings never have one).
    pub fn expire_ms(&self) -> u64 {
        match self {
            KeyState::Enveloped { expire_ms, .. } => *expire_ms,
            _ => 0,
        }
    }
}

/// Answer for TTL/PTTL: missing key (-2), no expiry (-1), else remaining.
#[derive(Debug, PartialEq, Eq)]
pub enum TtlAnswer {
    Missing,
    NoExpiry,
    Millis(u64),
}

/// NX/XX/GT/LT modifiers of the EXPIRE family.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TtlFlag {
    None,
    Nx,
    Xx,
    Gt,
    Lt,
}

/// Case-insensitive flag parse (`None` = unsupported flag).
pub fn parse_ttl_flag(arg: &[u8]) -> Option<TtlFlag> {
    match arg.to_ascii_uppercase().as_slice() {
        b"NX" => Some(TtlFlag::Nx),
        b"XX" => Some(TtlFlag::Xx),
        b"GT" => Some(TtlFlag::Gt),
        b"LT" => Some(TtlFlag::Lt),
        _ => None,
    }
}

/// Canonical latch key for a user key; ALL key-space mutations latch here.
pub fn latch_key(prefix: &[u8], key: &[u8]) -> Vec<u8> {
    codec::string_key(prefix, key)
}

/// Look one key up in both storage shapes, lazily purging expired records.
/// Sync purge variant for callers that only hold a bare `&Store` (the
/// ds-layer resolve helpers): the purge commits with an inline synced
/// write.
pub fn resolve(store: &Store, prefix: &[u8], key: &[u8], now: u64) -> KeyState {
    resolve_with(store, prefix, key, now, false, &|p, family, k, n| {
        expire::purge_if_expired(store, p, family, k, n)
    })
}

/// Published-seq key resolution for latched ELR writers (`19-3`).
pub fn resolve_published(store: &Store, prefix: &[u8], key: &[u8], now: u64) -> KeyState {
    resolve_with(store, prefix, key, now, true, &|p, family, k, n| {
        expire::purge_if_expired(store, p, family, k, n)
    })
}

/// Same lookup for holders of the shared `Arc<Store>` (command-layer
/// read paths on tokio workers): a due envelope purges via a DETACHED
/// off-worker write, so the resolver never fsyncs inline.
pub fn resolve_arc(store: &Arc<Store>, prefix: &[u8], key: &[u8], now: u64) -> KeyState {
    resolve_with(store, prefix, key, now, false, &|p, family, k, n| {
        expire::purge_if_expired_arc(store, p, family, k, n)
    })
}

/// `purge(prefix, family, key, now)` decides how a due record's delete is committed.
pub type PurgeFn<'a> = &'a dyn Fn(&[u8], codec::CodecFamily, &[u8], u64) -> bool;

/// [`resolve_arc`] for the write paths (DEL/EXPIRE/PERSIST): the prefix
/// the state was found under travels with it, so the write addresses the
/// SAME window it resolved -- a lite stream name lives under its PARENT
/// slot, not under the routed slot the handler was dispatched with.
pub fn resolve_located<'a>(
    shared: &Shared,
    prefix: &'a [u8],
    key: &[u8],
    now: u64,
) -> (Cow<'a, [u8]>, KeyState) {
    resolve_located_with(&shared.store, prefix, key, now, false, &|p, family, k, n| {
        expire::purge_if_expired_arc(&shared.store, p, family, k, n)
    })
}

/// Latch every window `key` can resolve to -- the routed slot and, for a
/// lite stream name, its parent slot -- byte-sorted (deadlock rule); the
/// returned guards are held by the caller across its write, which is
/// what makes DEL/EXPIRE/PERSIST read-modify-write sequences atomic over
/// both windows.
pub async fn lock_key_latches(shared: &Shared, prefix: &[u8], key: &[u8]) -> Vec<latch::KeyGuard> {
    let mut keys = vec![latch_key(prefix, key)];
    if let Some(stream) =
        crate::lite::model::stream_key_target_for(shared.conf.keyspace_layout, key)
    {
        keys.push(latch_key(&stream, key));
        keys.sort();
        keys.dedup();
    }
    let mut guards = Vec::with_capacity(keys.len());
    for k in &keys {
        guards.push(latch::lock(&shared.latch, k).await);
    }
    guards
}

/// Core of [`resolve`]/[`resolve_arc`]; [`PurgeFn`] decides how a due
/// record's delete is committed. A valid lite stream name
/// (`parent/child`) is looked up under its PARENT slot
/// (`lite::model::stream_key_target`: the node-local X-* verbs' window,
/// batch-14 closure form A) AFTER the routed slot, so a plain key that
/// merely looks like `parent/child` keeps resolving where it was written.
fn resolve_with(
    store: &Store,
    prefix: &[u8],
    key: &[u8],
    now: u64,
    published: bool,
    purge: PurgeFn<'_>,
) -> KeyState {
    resolve_located_with(store, prefix, key, now, published, purge).1
}

fn resolve_located_with<'a>(
    store: &Store,
    prefix: &'a [u8],
    key: &[u8],
    now: u64,
    published: bool,
    purge: PurgeFn<'_>,
) -> (Cow<'a, [u8]>, KeyState) {
    let state = resolve_at(store, prefix, key, now, published, purge);
    if state.is_present() {
        return (Cow::Borrowed(prefix), state);
    }
    match crate::lite::model::stream_key_target(key) {
        Some(stream) => {
            let state = resolve_at(store, &stream, key, now, published, purge);
            (Cow::Owned(stream), state)
        }
        None => (Cow::Borrowed(prefix), state),
    }
}

/// One window: both storage shapes under `prefix`, lazily purging.
fn resolve_at(
    store: &Store,
    prefix: &[u8],
    key: &[u8],
    now: u64,
    published: bool,
    purge: PurgeFn<'_>,
) -> KeyState {
    let get = |k: &[u8]| {
        if published { ops::get_physical_published(store, k) } else { ops::get_physical(store, k) }
    };
    let raw = codec::string_key(prefix, key);
    if let Ok(Some(value)) = get(&raw) {
        return KeyState::RawString { value };
    }
    for kind in codec::meta_kinds() {
        let root = codec::data_key(prefix, *kind, key);
        let Ok(Some(value)) = get(&root) else {
            continue;
        };
        let (expire_ms, payload) = codec::decode_envelope(&value);
        if expire::is_expired(expire_ms, now) {
            if let Some(family) = codec::family_of(*kind) {
                let _ = purge(prefix, family, key, now);
            }
            return KeyState::Missing;
        }
        return KeyState::Enveloped {
            kind: *kind,
            expire_ms,
            payload: payload.to_vec(),
        };
    }
    KeyState::Missing
}

/// Does the flag allow replacing `old` (0 = no TTL) with `new`? Absent
/// TTL counts as infinity for GT/LT, per Redis.
pub fn flag_allows(flag: TtlFlag, old: u64, new: u64) -> bool {
    match flag {
        TtlFlag::None => true,
        TtlFlag::Nx => old == 0,
        TtlFlag::Xx => old > 0,
        TtlFlag::Gt => old > 0 && new > old,
        TtlFlag::Lt => old > 0 && new < old,
    }
}

/// DEL/UNLINK: remove the key in whichever shape it exists. `Ok(true)`
/// only when something was deleted. Both shapes take the per-user-key
/// latch (a concurrent EXPIRE migrates raw strings to enveloped records
/// under that same latch); the delete range covers the whole family
/// regardless of races; a stale index entry left behind by a concurrent
/// TTL write is swept later by the active-expire sampler.
pub async fn delete_records(
    shared: &Shared,
    prefix: &[u8],
    key: &[u8],
    now: u64,
) -> Result<bool, String> {
    // Acquire latches BEFORE resolving so a concurrent write/EXPIRE cannot
    // race between resolve and delete (fixes DEL TOCTOU).
    let _guards = lock_key_latches(shared, prefix, key).await;
    let (prefix, state) = resolve_located(shared, prefix, key, now);
    match state {
        KeyState::Missing => Ok(false),
        KeyState::RawString { .. } => {
            let mut wb = WriteBatch::with_capacity(1);
            wb.delete(codec::string_key(&prefix, key));
            crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), wb)
                .await
                .map(|_| true)
        }
        KeyState::Enveloped {
            kind, expire_ms, ..
        } => {
            let family = codec::family_of(kind).unwrap_or(codec::STRING_FAMILY);
            let mut batch = WriteBatch::default();
            expire::family_delete_entries(
                &mut batch,
                Some(&shared.store),
                &prefix,
                family,
                key,
                expire_ms,
            );
            crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
                .await
                .map(|_| {
                    // A deleted stream family must not leave dirty cached
                    // group offsets behind, or the 200ms flusher writes
                    // orphan group records onto the deleted family. The
                    // cached states drop now and the deferred sweep
                    // range-deletes the group window under the flush
                    // latch (`lite::reap_stream`), closing the race with
                    // a round already past validation. Reachable since the
                    // batch-14 closure: a lite stream name resolves under
                    // its PARENT slot, exactly the prefix the sweep needs.
                    if family == codec::STREAM_FAMILY {
                        shared.lite.stream_reaped(&prefix, key);
                    }
                    if family == codec::SEARCH_FAMILY || family == codec::VECTORSET_FAMILY {
                        crate::search::hot_cache::invalidate(&shared.store, &prefix, key);
                        crate::search::ann::hnsw_persist::delete_hnsw_for_index(&shared.store, &prefix, key);
                    }
                    true
                })
        }
    }
}

/// EXPIRE & friends: set an absolute TTL. `new_ms <= now` deletes the key
/// outright (Redis semantics for a past deadline). Raw strings migrate to
/// enveloped STRING_TTL records; `Ok(false)` = key missing or flag refused.
pub async fn apply_ttl(
    shared: &Shared,
    prefix: &[u8],
    key: &[u8],
    new_ms: u64,
    flag: TtlFlag,
    now: u64,
) -> Result<bool, String> {
    let _guards = lock_key_latches(shared, prefix, key).await;
    let (prefix, state) = resolve_located(shared, prefix, key, now);
    if !state.is_present() {
        return Ok(false);
    }
    let old = state.expire_ms();
    if !flag_allows(flag, old, new_ms) {
        return Ok(false);
    }
    let mut batch = WriteBatch::default();
    let search_touched = matches!(&state, KeyState::Enveloped { kind, .. }
        if matches!(codec::family_of(*kind), Some(codec::SEARCH_FAMILY) | Some(codec::VECTORSET_FAMILY)));
    let mut stream_deleted = false;
    if new_ms <= now {
        delete_batch(&mut batch, Some(&shared.store), &prefix, key, &state);
        stream_deleted = matches!(&state, KeyState::Enveloped { kind, .. }
            if codec::family_of(*kind) == Some(codec::STREAM_FAMILY));
    } else {
        match state {
            KeyState::RawString { value } => {
                let root = codec::data_key(&prefix, codec::KIND_STRING_TTL, key);
                batch.put(&root, codec::encode_envelope(new_ms, &value));
                batch.delete(codec::string_key(&prefix, key));
                expire::set_ttl_entries(&mut batch, &prefix, root, 0, new_ms);
            }
            KeyState::Enveloped { kind, payload, .. } => {
                let root = codec::data_key(&prefix, kind, key);
                batch.put(&root, codec::encode_envelope(new_ms, &payload));
                expire::set_ttl_entries(&mut batch, &prefix, root, old, new_ms);
            }
            KeyState::Missing => unreachable!("checked above"),
        }
    }
    crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
        .await
        .map(|_| {
            // See delete_records: same protection for the past-deadline
            // EXPIRE delete path.
            if stream_deleted {
                shared.lite.stream_reaped(&prefix, key);
            }
            if search_touched {
                crate::search::hot_cache::invalidate(&shared.store, &prefix, key);
                if new_ms <= now {
                    crate::search::ann::hnsw_persist::delete_hnsw_for_index(&shared.store, &prefix, key);
                }
            }
            true
        })
}

/// PERSIST: drop the TTL. Enveloped strings migrate back to bare records;
/// `Ok(false)` = missing key or no TTL to clear.
pub async fn persist_key(
    shared: &Shared,
    prefix: &[u8],
    key: &[u8],
    now: u64,
) -> Result<bool, String> {
    let _guards = lock_key_latches(shared, prefix, key).await;
    let (prefix, state) = resolve_located(shared, prefix, key, now);
    match state {
        KeyState::Missing | KeyState::RawString { .. } => Ok(false),
        KeyState::Enveloped { expire_ms: 0, .. } => Ok(false),
        KeyState::Enveloped {
            kind,
            expire_ms,
            payload,
        } => {
            let mut batch = WriteBatch::default();
            let root = codec::data_key(&prefix, kind, key);
            if kind == codec::KIND_STRING_TTL {
                batch.put(codec::string_key(&prefix, key), payload);
                batch.delete(&root);
            } else {
                batch.put(&root, codec::encode_envelope(0, &payload));
            }
            expire::set_ttl_entries(&mut batch, &prefix, root, expire_ms, 0);
            crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
                .await
                .map(|_| {
                    if kind == codec::KIND_SEARCH_META {
                        crate::search::hot_cache::invalidate(&shared.store, &prefix, key);
                    }
                    true
                })
        }
    }
}

/// Batch entries removing `state`'s records (DEL and past-deadline EXPIRE).
fn delete_batch(
    batch: &mut WriteBatch,
    store: Option<&Store>,
    prefix: &[u8],
    key: &[u8],
    state: &KeyState,
) {
    match state {
        KeyState::RawString { .. } => {
            batch.delete(codec::string_key(prefix, key));
        }
        KeyState::Enveloped {
            kind, expire_ms, ..
        } => {
            let family = codec::family_of(*kind).unwrap_or(codec::STRING_FAMILY);
            expire::family_delete_entries(batch, store, prefix, family, key, *expire_ms);
        }
        KeyState::Missing => {}
    }
}

/// TTL/PTTL answer for an already-resolved key.
pub fn read_ttl(state: &KeyState, now: u64) -> TtlAnswer {
    match state {
        KeyState::Missing => TtlAnswer::Missing,
        KeyState::RawString { .. } | KeyState::Enveloped { expire_ms: 0, .. } => {
            TtlAnswer::NoExpiry
        }
        KeyState::Enveloped { expire_ms, .. } => TtlAnswer::Millis(expire_ms.saturating_sub(now)),
    }
}

#[path = "keys_rename.rs"]
mod keys_rename;
pub use keys_rename::{rename_key, rename_stream, RenameOutcome};
