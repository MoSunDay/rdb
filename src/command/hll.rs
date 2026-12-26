//! Redis-compatible HyperLogLog (`PFADD`, `PFCOUNT`, `PFMERGE`) (04-1).
//!
//! Dense 16,384 x 6-bit register layout (`HYLL\x00` 16-byte header + 12,288
//! bytes = 12,304 bytes) stored as a standard string record so `TYPE` returns
//! `"string"` and `GET`/`DEL`/`EXPIRE`/`RENAME` interoperate identically with
//! Redis. Multi-key `PFCOUNT`/`PFMERGE` use `setops::require_same_slot_for`
//! (zero `CROSSSLOT` in `OrderedNative` mode).

use crate::store::WriteBatch;

use crate::command::hash_cmd::{arity, WRONGTYPE};
use crate::command::keys_core::{self, KeyState};
use crate::command::Ctx;
use crate::ds::codec::{self, KIND_STRING_TTL};
use crate::ds::{expire, latch, setops};
use crate::resp::codec::{append_error, append_int, append_string};

const HLL_P: u32 = 14;
const HLL_REGISTERS: usize = 1 << HLL_P; // 16384
const HLL_HEADER_LEN: usize = 16;
const HLL_DENSE_BYTES: usize = (HLL_REGISTERS * 6) / 8; // 12288
const HLL_TOTAL_BYTES: usize = HLL_HEADER_LEN + HLL_DENSE_BYTES;
const HLL_MAGIC: &[u8; 4] = b"HYLL";
const HLL_DENSE_ENC: u8 = 0;
const HLL_SPARSE_ENC: u8 = 1;
const HLL_SPARSE_MAX_ENTRIES: usize = 1000; // 16 + 3000 = 3016 B (< 4 KiB inline WAL/MemTable)
const ERR_CORRUPT_HLL: &str = "WRONGTYPE Key is not a valid HyperLogLog string value.";

pub(crate) fn new_hll_buf() -> Vec<u8> {
    let mut v = vec![0u8; HLL_HEADER_LEN];
    v[0..4].copy_from_slice(HLL_MAGIC);
    v[4] = HLL_SPARSE_ENC;
    v
}

fn new_dense_hll_buf() -> Vec<u8> {
    let mut v = vec![0u8; HLL_TOTAL_BYTES];
    v[0..4].copy_from_slice(HLL_MAGIC);
    v[4] = HLL_DENSE_ENC;
    v
}

pub(crate) fn is_valid_hll(data: &[u8]) -> bool {
    if data.len() < HLL_HEADER_LEN || &data[0..4] != HLL_MAGIC {
        return false;
    }
    match data[4] {
        HLL_DENSE_ENC => data.len() == HLL_TOTAL_BYTES,
        HLL_SPARSE_ENC => {
            let body = &data[HLL_HEADER_LEN..];
            if !body.len().is_multiple_of(3) || body.len() / 3 > HLL_REGISTERS {
                return false;
            }
            let mut prev_idx: Option<usize> = None;
            for chunk in body.as_chunks::<3>().0 {
                let idx = usize::from(u16::from_le_bytes([chunk[0], chunk[1]]));
                let rank = chunk[2];
                if idx >= HLL_REGISTERS || rank == 0 || rank > 63 {
                    return false;
                }
                if let Some(prev) = prev_idx {
                    if idx <= prev {
                        return false;
                    }
                }
                prev_idx = Some(idx);
            }
            true
        }
        _ => false,
    }
}

fn promote_to_dense(buf: &mut Vec<u8>) {
    if buf.get(4) == Some(&HLL_DENSE_ENC) {
        return;
    }
    let mut dense = new_dense_hll_buf();
    for chunk in buf[HLL_HEADER_LEN..].as_chunks::<3>().0 {
        let idx = usize::from(u16::from_le_bytes([chunk[0], chunk[1]]));
        if idx < HLL_REGISTERS {
            set_reg(&mut dense, idx, chunk[2]);
        }
    }
    *buf = dense;
}

/// Redis-exact MurmurHash64A with seed `0xadc83b19`.
fn murmur64a(data: &[u8]) -> u64 {
    const SEED: u64 = 0xadc8_3b19;
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const R: u32 = 47;
    let len = data.len();
    let mut h: u64 = SEED ^ ((len as u64).wrapping_mul(M));
    let nblocks = len / 8;
    for &chunk in data[..nblocks * 8].as_chunks::<8>().0 {
        let mut k = u64::from_le_bytes(chunk);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h ^= k;
        h = h.wrapping_mul(M);
    }
    let tail = &data[nblocks * 8..];
    for (idx, &b) in tail.iter().enumerate().rev() {
        h ^= u64::from(b) << (idx * 8);
    }
    if !tail.is_empty() {
        h = h.wrapping_mul(M);
    }
    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;
    h
}

fn get_reg(buf: &[u8], idx: usize) -> u8 {
    let bit = idx * 6;
    let byte = HLL_HEADER_LEN + (bit >> 3);
    let off = bit & 7;
    let b0 = u16::from(buf[byte]);
    let b1 = u16::from(*buf.get(byte + 1).unwrap_or(&0));
    (((b0 | (b1 << 8)) >> off) & 0x3f) as u8
}

fn set_reg(buf: &mut [u8], idx: usize, val: u8) {
    let bit = idx * 6;
    let byte = HLL_HEADER_LEN + (bit >> 3);
    let off = bit & 7;
    let mask = 0x3fu16 << off;
    let cur = u16::from(buf[byte]) | (u16::from(*buf.get(byte + 1).unwrap_or(&0)) << 8);
    let next = (cur & !mask) | ((u16::from(val & 0x3f)) << off);
    buf[byte] = (next & 0xff) as u8;
    if let Some(slot) = buf.get_mut(byte + 1) {
        *slot = (next >> 8) as u8;
    }
}

pub(crate) fn add_elem(buf: &mut Vec<u8>, elem: &[u8]) -> bool {
    let hash = murmur64a(elem);
    let index = (hash & ((HLL_REGISTERS as u64) - 1)) as usize;
    let mut bits = hash >> HLL_P;
    bits |= 1u64 << (64 - HLL_P);
    let rank = (bits.trailing_zeros() + 1).min(63) as u8;
    if buf[4] == HLL_SPARSE_ENC {
        let target = index as u16;
        let entries = (buf.len() - HLL_HEADER_LEN) / 3;
        let (mut lo, mut hi) = (0usize, entries);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = HLL_HEADER_LEN + mid * 3;
            let cur = u16::from_le_bytes([buf[off], buf[off + 1]]);
            match cur.cmp(&target) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    if rank > buf[off + 2] {
                        buf[off + 2] = rank;
                        return true;
                    }
                    return false;
                }
            }
        }
        if entries < HLL_SPARSE_MAX_ENTRIES {
            let off = HLL_HEADER_LEN + lo * 3;
            let idx_b = target.to_le_bytes();
            buf.splice(off..off, [idx_b[0], idx_b[1], rank]);
            return true;
        }
        promote_to_dense(buf);
    }
    let old = get_reg(buf, index);
    if rank > old {
        set_reg(buf, index, rank);
        true
    } else {
        false
    }
}

fn merge_into(dst: &mut Vec<u8>, src: &[u8]) {
    promote_to_dense(dst);
    if src[4] == HLL_SPARSE_ENC {
        for chunk in src[HLL_HEADER_LEN..].as_chunks::<3>().0 {
            let i = usize::from(u16::from_le_bytes([chunk[0], chunk[1]]));
            if i < HLL_REGISTERS && chunk[2] > get_reg(dst, i) {
                set_reg(dst, i, chunk[2]);
            }
        }
        return;
    }
    for i in 0..HLL_REGISTERS {
        let s = get_reg(src, i);
        if s > get_reg(dst, i) {
            set_reg(dst, i, s);
        }
    }
}

fn estimate(buf: &[u8]) -> u64 {
    let m = HLL_REGISTERS as f64;
    let alpha = 0.7213 / (1.0 + 1.079 / m);
    let (sum, zeros) = if buf[4] == HLL_SPARSE_ENC {
        let entries = (buf.len() - HLL_HEADER_LEN) / 3;
        let zeros = HLL_REGISTERS.saturating_sub(entries);
        let mut s = zeros as f64;
        for chunk in buf[HLL_HEADER_LEN..].as_chunks::<3>().0 {
            s += 2.0f64.powi(-(i32::from(chunk[2])));
        }
        (s, zeros)
    } else {
        let mut s = 0.0f64;
        let mut z = 0usize;
        for i in 0..HLL_REGISTERS {
            let r = get_reg(buf, i);
            if r == 0 {
                z += 1;
            }
            s += 2.0f64.powi(-(i32::from(r)));
        }
        (s, z)
    };
    let raw = alpha * m * m / sum;
    if raw <= 2.5 * m && zeros > 0 {
        (m * (m / (zeros as f64)).ln()).round() as u64
    } else {
        raw.round() as u64
    }
}

pub(crate) enum HllRead {
    Missing,
    WrongType,
    Corrupt,
    Present { expire_ms: u64, data: Vec<u8> },
}

pub(crate) fn read_hll_in(store: &crate::store::Store, prefix: &[u8], key: &[u8], now: u64) -> HllRead {
    match keys_core::resolve_published(store, prefix, key, now) {
        KeyState::Missing => HllRead::Missing,
        KeyState::RawString { value } => {
            if is_valid_hll(&value) {
                HllRead::Present {
                    expire_ms: 0,
                    data: value,
                }
            } else {
                HllRead::Corrupt
            }
        }
        KeyState::Enveloped {
            kind: KIND_STRING_TTL,
            expire_ms,
            payload,
        } => {
            if is_valid_hll(&payload) {
                HllRead::Present {
                    expire_ms,
                    data: payload,
                }
            } else {
                HllRead::Corrupt
            }
        }
        KeyState::Enveloped { .. } => HllRead::WrongType,
    }
}

fn read_hll(ctx: &Ctx<'_>, key: &[u8], now: u64) -> HllRead {
    read_hll_in(&ctx.shared.store, &ctx.prefix_key, key, now)
}

pub(crate) fn stage_hll_batch(batch: &mut WriteBatch, prefix: &[u8], key: &[u8], expire_ms: u64, data: &[u8]) {
    if expire_ms == 0 {
        let mut raw_key = Vec::with_capacity(prefix.len() + key.len());
        raw_key.extend_from_slice(prefix);
        raw_key.extend_from_slice(key);
        batch.put(&raw_key, data);
    } else {
        let dk = codec::data_key(prefix, KIND_STRING_TTL, key);
        batch.put(&dk, codec::encode_envelope(expire_ms, data));
        batch.put(codec::expire_index_key(prefix, expire_ms, &dk), b"");
    }
}

async fn write_hll(ctx: &mut Ctx<'_>, key: &[u8], expire_ms: u64, data: &[u8], cmd: &str) -> bool {
    let mut batch = WriteBatch::default();
    stage_hll_batch(&mut batch, &ctx.prefix_key, key, expire_ms, data);
    ctx.commit(batch).await.map(|_| true).unwrap_or_else(|_| {
        append_error(ctx.out, &format!("ERR: {cmd} failed"));
        false
    })
}

/// `PFADD key [element ...]`
pub async fn pfadd(ctx: &mut Ctx<'_>) {
    if ctx.args.is_empty() {
        arity(ctx.out, "pfadd");
        return;
    }
    let key = ctx.args[0].clone();
    let guard = latch::lock(
        &ctx.shared.latch,
        &keys_core::latch_key(&ctx.prefix_key, &key),
    )
    .await;
    let now = expire::now_ms();
    let (mut buf, expire_ms, created) = match read_hll(ctx, &key, now) {
        HllRead::Missing => (new_hll_buf(), 0, true),
        HllRead::WrongType => return append_error(ctx.out, WRONGTYPE),
        HllRead::Corrupt => return append_error(ctx.out, ERR_CORRUPT_HLL),
        HllRead::Present { expire_ms, data } => (data, expire_ms, false),
    };
    let mut changed = created;
    for elem in ctx.args.iter().skip(1) {
        if add_elem(&mut buf, elem) {
            changed = true;
        }
    }
    if changed {
        let mut batch = WriteBatch::default();
        stage_hll_batch(&mut batch, &ctx.prefix_key, &key, expire_ms, &buf);
        if ctx.commit_releasing(batch, guard).await.is_err() {
            append_error(ctx.out, "ERR: pfadd failed");
            return;
        }
    }
    append_int(ctx.out, i64::from(changed));
}

/// `PFCOUNT key [key ...]`
pub async fn pfcount(ctx: &mut Ctx<'_>) {
    if ctx.args.is_empty() {
        arity(ctx.out, "pfcount");
        return;
    }
    if !setops::require_same_slot_for(ctx.shared.conf.keyspace_layout, ctx.out, &ctx.args) {
        return;
    }
    let now = expire::now_ms();
    if ctx.args.len() == 1 {
        match read_hll(ctx, &ctx.args[0], now) {
            HllRead::Missing => append_int(ctx.out, 0),
            HllRead::WrongType => append_error(ctx.out, WRONGTYPE),
            HllRead::Corrupt => append_error(ctx.out, ERR_CORRUPT_HLL),
            HllRead::Present { data, .. } => append_int(ctx.out, estimate(&data) as i64),
        }
        return;
    }
    let mut merged = new_hll_buf();
    for key in &ctx.args {
        match read_hll(ctx, key, now) {
            HllRead::Missing => {}
            HllRead::WrongType => return append_error(ctx.out, WRONGTYPE),
            HllRead::Corrupt => return append_error(ctx.out, ERR_CORRUPT_HLL),
            HllRead::Present { data, .. } => merge_into(&mut merged, &data),
        }
    }
    append_int(ctx.out, estimate(&merged) as i64);
}

/// `PFMERGE destkey [sourcekey ...]`
pub async fn pfmerge(ctx: &mut Ctx<'_>) {
    if ctx.args.is_empty() {
        arity(ctx.out, "pfmerge");
        return;
    }
    if !setops::require_same_slot_for(ctx.shared.conf.keyspace_layout, ctx.out, &ctx.args) {
        return;
    }
    let mut lkeys: Vec<Vec<u8>> = ctx
        .args
        .iter()
        .map(|k| keys_core::latch_key(&ctx.prefix_key, k))
        .collect();
    lkeys.sort();
    lkeys.dedup();
    let mut _guards = Vec::with_capacity(lkeys.len());
    for lk in &lkeys {
        _guards.push(latch::lock(&ctx.shared.latch, lk).await);
    }
    let now = expire::now_ms();
    let dest = ctx.args[0].clone();
    let (mut merged, dest_expire) = match read_hll(ctx, &dest, now) {
        HllRead::Missing => (new_hll_buf(), 0),
        HllRead::WrongType => return append_error(ctx.out, WRONGTYPE),
        HllRead::Corrupt => return append_error(ctx.out, ERR_CORRUPT_HLL),
        HllRead::Present { expire_ms, data } => (data, expire_ms),
    };
    for src in ctx.args.iter().skip(1) {
        match read_hll(ctx, src, now) {
            HllRead::Missing => {}
            HllRead::WrongType => return append_error(ctx.out, WRONGTYPE),
            HllRead::Corrupt => return append_error(ctx.out, ERR_CORRUPT_HLL),
            HllRead::Present { data, .. } => merge_into(&mut merged, &data),
        }
    }
    if write_hll(ctx, &dest, dest_expire, &merged, "pfmerge").await {
        append_string(ctx.out, "OK");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hll_accuracy_and_merge() {
        let mut a = new_hll_buf();
        let mut b = new_hll_buf();
        for i in 0..5_000u32 {
            add_elem(&mut a, format!("a:{i}").as_bytes());
        }
        for i in 2_500..7_500u32 {
            add_elem(&mut b, format!("a:{i}").as_bytes());
        }
        let est_a = estimate(&a);
        assert!((4800..=5200).contains(&est_a), "est_a={est_a}");
        merge_into(&mut a, &b);
        let est_union = estimate(&a);
        assert!((7200..=7800).contains(&est_union), "est_union={est_union}");
    }

    #[test]
    fn sparse_hll_validation_rejects_corrupt_and_merges_mixed() {
        // Valid sparse HLL
        let mut sp = new_hll_buf();
        for i in 0..200u32 {
            add_elem(&mut sp, format!("s:{i}").as_bytes());
        }
        assert_eq!(sp[4], HLL_SPARSE_ENC);
        assert!(is_valid_hll(&sp));

        // Corrupt: duplicate index
        let mut dup = new_hll_buf();
        dup.extend_from_slice(&[5, 0, 2, 5, 0, 3]);
        assert!(!is_valid_hll(&dup));

        // Corrupt: unsorted index
        let mut uns = new_hll_buf();
        uns.extend_from_slice(&[10, 0, 2, 5, 0, 3]);
        assert!(!is_valid_hll(&uns));

        // Corrupt: out-of-range index (>= 16384)
        let mut oor = new_hll_buf();
        let bad = (HLL_REGISTERS as u16).to_le_bytes();
        oor.extend_from_slice(&[bad[0], bad[1], 1]);
        assert!(!is_valid_hll(&oor));

        // Corrupt: rank == 0 or rank > 63
        let mut r0 = new_hll_buf();
        r0.extend_from_slice(&[1, 0, 0]);
        assert!(!is_valid_hll(&r0));
        let mut r64 = new_hll_buf();
        r64.extend_from_slice(&[1, 0, 64]);
        assert!(!is_valid_hll(&r64));

        // Mixed sparse + dense merge accuracy
        let mut dn = new_hll_buf();
        for i in 100..2_500u32 {
            add_elem(&mut dn, format!("s:{i}").as_bytes());
        }
        assert_eq!(dn[4], HLL_DENSE_ENC);
        let mut merged = sp.clone();
        merge_into(&mut merged, &dn);
        let est = estimate(&merged);
        assert!((2350..=2650).contains(&est), "mixed est={est}");
    }
}
