//! WATCH value hashing: a compact fingerprint of EVERYTHING stored for
//! one user key, across all physical layouts (raw string record + every
//! typed-kind family range).
//!
//! A change to any byte of the key's state (value, TTL envelope, family
//! element, purge) changes the hash, so EXEC-time re-hashing under the
//! latches detects every intervening write -- including lazy expire
//! purges performed by OTHER connections' read paths.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::ds::codec;
use crate::store::key_upper_bound;
use crate::store::ops::{for_each_from, get_physical};
use crate::store::Store;

/// Bounded family scan: iterate [lower, upper) feeding the callback;
/// the callback returns `false` to stop early (unused by the hasher,
/// which always drains the range).
///
/// User-data kind range: KIND_STRING_TTL (0x01) ..= KIND_SEARCH_NUMVAL
/// (0x19), i.e. every family including the SEARCH kinds (0x13..=0x19;
/// next registered kind is the expire index at 0xFD). The raw-string
/// layout (0x00) is hashed separately below; the expire index is
/// derived state (its contents follow the data records) and is covered
/// transitively.
const USER_KINDS: std::ops::RangeInclusive<u8> =
    codec::KIND_STRING_TTL..=codec::KIND_SEARCH_POSTING2;

/// Hash every physical byte stored for `key` under `prefix`.
///
/// Present/absent is hashed distinctly from bytes (a `write_u8` marker
/// before each value) so an empty value can never collide with no value.
pub fn value_hash(store: &Store, prefix: &[u8], key: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();

    // Raw string layout: <prefix><key> directly.
    let raw = codec::string_key(prefix, key);
    match get_physical(store, &raw) {
        Ok(Some(v)) => {
            h.write_u8(1);
            v.hash(&mut h);
        }
        _ => h.write_u8(0),
    }

    // Typed layouts: every data_key-shaped kind (0x01..=0x1A plus 0x1E offset ledger).
    for kind in USER_KINDS.chain(std::iter::once(codec::KIND_STREAM_OFFSET)) {
        h.write_u8(kind);
        let lower = codec::data_key(prefix, kind, key);
        let upper = key_upper_bound(&lower).unwrap_or_default();
        if let Err(e) = for_each_from(store, &lower, false, &mut |k, v| {
            if !upper.is_empty() && k >= upper.as_slice() {
                return false; // past the family range: stop
            }
            k.hash(&mut h);
            v.hash(&mut h);
            true
        }) {
            h.write_u8(0xFF);
            e.hash(&mut h);
        }
    }
    // Staged delay rows (0x1D) are due-major; include matching stream rows.
    let (dlo, dhi) = codec::delay_window(prefix);
    h.write_u8(codec::KIND_STREAM_DELAY);
    if let Err(e) = for_each_from(store, &dlo, false, &mut |k, v| {
        if k >= dhi.as_slice() {
            return false;
        }
        if let Some((_, stream, _)) = codec::decode_delay_row_key(k, prefix.len()) {
            if stream == key {
                k.hash(&mut h);
                v.hash(&mut h);
            }
        }
        true
    }) {
        h.write_u8(0xFF);
        e.hash(&mut h);
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::codec::{KIND_HASH_FLD, KIND_HASH_META, KIND_STRING_TTL, KIND_ZSET_MEMBER};
    use crate::state::testutil;

    fn shared() -> crate::state::Shared {
        testutil::shared_with(crate::conf::Config::default())
    }

    #[test]
    fn hash_tracks_all_layouts() {
        let sh = shared();
        let p = b"42/" as &[u8];
        let k = b"key" as &[u8];
        let h0 = value_hash(&sh.store, p, k);

        // raw string
        crate::store::set(&sh.store, b"", &(codec::string_key(p, k)), b"v").unwrap();
        let h1 = value_hash(&sh.store, p, k);
        assert_ne!(h0, h1);

        // same bytes re-read: stable
        assert_eq!(h1, value_hash(&sh.store, p, k));

        // string TTL envelope (family root)
        crate::store::set(
            &sh.store,
            b"",
            &(codec::data_key(p, KIND_STRING_TTL, k)),
            b"meta",
        )
        .unwrap();
        let h2 = value_hash(&sh.store, p, k);
        assert_ne!(h1, h2);

        // hash meta + element
        crate::store::set(
            &sh.store,
            b"",
            &(codec::data_key(p, KIND_HASH_META, k)),
            b"m",
        )
        .unwrap();
        crate::store::set(
            &sh.store,
            b"",
            &(codec::elem_key(p, KIND_HASH_FLD, k, b"f")),
            b"1",
        )
        .unwrap();
        let h3 = value_hash(&sh.store, p, k);
        assert_ne!(h2, h3);

        // unrelated keyspace bytes do not affect the hash
        crate::store::set(
            &sh.store,
            b"",
            &(codec::elem_key(p, KIND_ZSET_MEMBER, b"other", b"m")),
            b"x",
        )
        .unwrap();
        assert_eq!(h3, value_hash(&sh.store, p, k));

        // deleting back to empty restores the original absent-state hash
        crate::store::del(&sh.store, b"", &(codec::string_key(p, k))).unwrap();
        crate::store::del(&sh.store, b"", &(codec::data_key(p, KIND_STRING_TTL, k))).unwrap();
        crate::store::del(&sh.store, b"", &(codec::data_key(p, KIND_HASH_META, k))).unwrap();
        crate::store::del(
            &sh.store,
            b"",
            &(codec::elem_key(p, KIND_HASH_FLD, k, b"f")),
        )
        .unwrap();
        assert_eq!(h0, value_hash(&sh.store, p, k));
    }

    #[test]
    fn hash_tracks_search_family() {
        let sh = shared();
        let p = b"42/" as &[u8];
        let k = b"fkey" as &[u8];
        let h0 = value_hash(&sh.store, p, k);

        // SEARCH family records (FT.* data) are user data too: an ANN
        // posting element under the key must move the fingerprint, or
        // FT.* writes cannot dirty a MULTI/EXEC transaction.
        crate::store::set(
            &sh.store,
            b"",
            &(codec::elem_key(p, codec::KIND_ANN_POSTING, k, b"d1")),
            b"q",
        )
        .unwrap();
        let h1 = value_hash(&sh.store, p, k);
        assert_ne!(h0, h1);

        // deleting the record restores the absent-state hash
        crate::store::del(
            &sh.store,
            b"",
            &(codec::elem_key(p, codec::KIND_ANN_POSTING, k, b"d1")),
        )
        .unwrap();
        assert_eq!(h0, value_hash(&sh.store, p, k));
    }
}
