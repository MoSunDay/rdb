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
const ERR_CORRUPT_HLL: &str = "WRONGTYPE Key is not a valid HyperLogLog string value.";

fn new_hll_buf() -> Vec<u8> {
    let mut v = vec![0u8; HLL_TOTAL_BYTES];
    v[0..4].copy_from_slice(HLL_MAGIC);
    v[4] = HLL_DENSE_ENC;
    v
}

fn is_valid_hll(data: &[u8]) -> bool {
    data.len() == HLL_TOTAL_BYTES && &data[0..4] == HLL_MAGIC && data[4] == HLL_DENSE_ENC
}

/// Redis-exact MurmurHash64A with seed `0xadc83b19`.
fn murmur64a(data: &[u8]) -> u64 {
    const SEED: u64 = 0xadc8_3b19;
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    const R: u32 = 47;
    let len = data.len();
    let mut h: u64 = SEED ^ ((len as u64).wrapping_mul(M));
    let nblocks = len / 8;
    for i in 0..nblocks {
        let mut k = u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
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

fn add_elem(buf: &mut [u8], elem: &[u8]) -> bool {
    let hash = murmur64a(elem);
    let index = (hash & ((HLL_REGISTERS as u64) - 1)) as usize;
    let mut bits = hash >> HLL_P;
    bits |= 1u64 << (64 - HLL_P);
    let rank = (bits.trailing_zeros() + 1).min(63) as u8;
    let old = get_reg(buf, index);
    if rank > old {
        set_reg(buf, index, rank);
        true
    } else {
        false
    }
}

fn merge_into(dst: &mut [u8], src: &[u8]) {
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
    let mut sum = 0.0f64;
    let mut zeros = 0usize;
    for i in 0..HLL_REGISTERS {
        let r = get_reg(buf, i);
        if r == 0 {
            zeros += 1;
        }
        sum += 2.0f64.powi(-(i32::from(r)));
    }
    let raw = alpha * m * m / sum;
    if raw <= 2.5 * m && zeros > 0 {
        (m * (m / (zeros as f64)).ln()).round() as u64
    } else {
        raw.round() as u64
    }
}

enum HllRead {
    Missing,
    WrongType,
    Corrupt,
    Present { expire_ms: u64, data: Vec<u8> },
}

fn read_hll(ctx: &Ctx<'_>, key: &[u8], now: u64) -> HllRead {
    match keys_core::resolve(&ctx.shared.store, &ctx.prefix_key, key, now) {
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

async fn write_hll(ctx: &mut Ctx<'_>, key: &[u8], expire_ms: u64, data: &[u8], cmd: &str) -> bool {
    let mut batch = WriteBatch::default();
    if expire_ms == 0 {
        let mut raw_key = Vec::with_capacity(ctx.prefix_key.len() + key.len());
        raw_key.extend_from_slice(&ctx.prefix_key);
        raw_key.extend_from_slice(key);
        batch.put(&raw_key, data);
    } else {
        let dk = codec::data_key(&ctx.prefix_key, KIND_STRING_TTL, key);
        batch.put(&dk, codec::encode_envelope(expire_ms, data));
        batch.put(
            codec::expire_index_key(&ctx.prefix_key, expire_ms, &dk),
            b"",
        );
    }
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
    let _g = latch::lock(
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
    if changed && !write_hll(ctx, &key, expire_ms, &buf, "pfadd").await {
        return;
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
}
