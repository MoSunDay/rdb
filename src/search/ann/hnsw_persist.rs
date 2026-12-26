//! Compact binary snapshot persistence for pure-Rust HNSW indexes in ORkv (`19-2`).
//!
//! Layout (`RDBHNSW1`): header + flat `f32` vectors + `inv_norms` + levels +
//! tombstones + compact layer-0/upper adjacency lists + trailing CRC32 checksum.
//! Includes an FNV-64 corpus fingerprint so cold-start loads immediately verify
//! snapshot freshness and skip rebuilding the HNSW graph.

use crate::search::ann::hnsw::{HnswIndex, HnswMetric, HnswParams};
use crate::search::ann::hnsw_sq8::{hnsw_sq8_from_hnsw, HnswSq8Index};
use crate::store::{ops, Store};

const MAGIC: &[u8; 8] = b"RDBHNSW1";
pub const MAGIC_V2: &[u8; 8] = b"RDBHNSW2";
const HEADER_LEN: usize = 8 + 4 + 1 + 2 + 2 + 4 + 4 + 4 + 4 + 4 + 4 + 8 + 8;

/// Internal control-plane prefix for persisted HNSW snapshots (`20-1`).
/// Lives outside `kv/` so `KEYS *` / `SCAN` / `DBSIZE` never expose snapshots.
pub const HNSW_SNAPSHOT_ROOT: &[u8] = b"\x00rdb_hnsw/";

/// Deterministic FNV-64 fingerprint of `(dim, docids, vectors)` to detect both
/// membership changes and in-place vector overwrites (`20-1`).
pub fn corpus_fingerprint(docids: &[Vec<u8>], dim: usize, vectors: &[f32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in (dim as u64)
        .to_le_bytes()
        .iter()
        .chain(&(docids.len() as u64).to_le_bytes())
        .chain(&(vectors.len() as u64).to_le_bytes())
    {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for id in docids {
        for &b in id {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for &v in vectors {
        let bits = if v == 0.0 { 0u32 } else { v.to_bits() };
        h ^= u64::from(bits);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Prefix covering every persisted HNSW snapshot for `(prefix, index)`.
pub fn hnsw_index_prefix(prefix: &[u8], index: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(HNSW_SNAPSHOT_ROOT.len() + prefix.len() + index.len() + 2);
    key.extend_from_slice(HNSW_SNAPSHOT_ROOT);
    key.extend_from_slice(prefix);
    key.push(0x00);
    key.extend_from_slice(index);
    key.push(0x00);
    key
}

/// ORkv physical key storing a persisted HNSW snapshot for `(prefix, index, field)`.
pub fn hnsw_snapshot_key(prefix: &[u8], index: &[u8], field: &[u8]) -> Vec<u8> {
    let mut key = hnsw_index_prefix(prefix, index);
    key.extend_from_slice(field);
    key
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

pub fn encode_hnsw(idx: &HnswIndex, corpus_hash: u64) -> Vec<u8> {
    let n = idx.levels.len();
    let est = HEADER_LEN
        + idx.vectors.len() * 4
        + idx.inv_norms.len() * 4
        + n * 3
        + n * idx.params.m0 * 2
        + 64;
    let mut out = Vec::with_capacity(est);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(idx.dim as u32).to_le_bytes());
    out.push(idx.metric as u8);
    out.extend_from_slice(&(idx.params.m as u16).to_le_bytes());
    out.extend_from_slice(&(idx.params.m0 as u16).to_le_bytes());
    out.extend_from_slice(&(idx.params.ef_construction as u32).to_le_bytes());
    out.extend_from_slice(&(idx.params.ef_search as u32).to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&(idx.dead_count as u32).to_le_bytes());
    out.extend_from_slice(&idx.entry_point.unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(&(idx.max_level as u32).to_le_bytes());
    out.extend_from_slice(&idx.rng_state.to_le_bytes());
    out.extend_from_slice(&corpus_hash.to_le_bytes());

    for &f in &idx.vectors {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for &f in &idx.inv_norms {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out.extend_from_slice(&idx.levels);
    out.extend_from_slice(&idx.deleted);
    out.extend_from_slice(&idx.layer0_len);
    for (u, &len) in idx.layer0_len.iter().enumerate() {
        let base = u * idx.params.m0;
        for &nb in &idx.layer0[base..base + (len as usize)] {
            out.extend_from_slice(&nb.to_le_bytes());
        }
    }
    for (u, &lvl) in idx.levels.iter().enumerate() {
        for layer in idx.upper[u].iter().take(lvl as usize) {
            let take = layer.len().min(u16::MAX as usize);
            out.extend_from_slice(&(take as u16).to_le_bytes());
            for &nb in &layer[..take] {
                out.extend_from_slice(&nb.to_le_bytes());
            }
        }
    }
    let crc = crc32_ieee(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or("hnsw snapshot overflow")?;
        if end > self.buf.len() {
            return Err("hnsw snapshot truncated".into());
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> { Ok(self.take(1)?[0]) }
    fn u16(&mut self) -> Result<u16, String> {
        let b: [u8; 2] = self.take(2)?.try_into().map_err(|_| "u16")?;
        Ok(u16::from_le_bytes(b))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b: [u8; 4] = self.take(4)?.try_into().map_err(|_| "u32")?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let b: [u8; 8] = self.take(8)?.try_into().map_err(|_| "u64")?;
        Ok(u64::from_le_bytes(b))
    }
    fn f32(&mut self) -> Result<f32, String> { Ok(f32::from_bits(self.u32()?)) }
}

pub fn decode_hnsw(bytes: &[u8], expected_corpus_hash: Option<u64>) -> Result<HnswIndex, String> {
    if bytes.len() < HEADER_LEN + 4 {
        return Err("hnsw snapshot too short".into());
    }
    let body_len = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(
        bytes[body_len..].try_into().map_err(|_| "crc slice")?,
    );
    if crc32_ieee(&bytes[..body_len]) != stored_crc {
        return Err("hnsw snapshot crc32 mismatch".into());
    }
    let mut c = Cursor { buf: &bytes[..body_len], pos: 0 };
    if c.take(8)? != MAGIC {
        return Err("hnsw snapshot bad magic".into());
    }
    let dim = c.u32()? as usize;
    let metric = HnswMetric::from_u8(c.u8()?).ok_or("hnsw snapshot bad metric")?;
    let m = c.u16()? as usize;
    let m0 = c.u16()? as usize;
    let ef_construction = c.u32()? as usize;
    let ef_search = c.u32()? as usize;
    let n = c.u32()? as usize;
    let dead_count = c.u32()? as usize;
    let ep_raw = c.u32()?;
    let max_level = c.u32()? as usize;
    let rng_state = c.u64()?;
    let corpus_hash = c.u64()?;
    if let Some(exp) = expected_corpus_hash {
        if corpus_hash != exp {
            return Err("hnsw snapshot corpus fingerprint mismatch".into());
        }
    }
    if m0 == 0 || m0 > 255 || (ep_raw != u32::MAX && (ep_raw as usize) >= n) {
        return Err("hnsw snapshot invalid parameters".into());
    }
    let vec_elems = n.checked_mul(dim).ok_or("hnsw vector size overflow")?;
    let mut vectors = Vec::with_capacity(vec_elems);
    for _ in 0..vec_elems {
        vectors.push(c.f32()?);
    }
    let mut inv_norms = Vec::with_capacity(n);
    for _ in 0..n {
        inv_norms.push(c.f32()?);
    }
    let levels = c.take(n)?.to_vec();
    let deleted = c.take(n)?.to_vec();
    let layer0_len = c.take(n)?.to_vec();
    let mut layer0 = vec![0u32; n.checked_mul(m0).ok_or("hnsw layer0 overflow")?];
    for (u, &len) in layer0_len.iter().enumerate() {
        let l = len as usize;
        if l > m0 {
            return Err("hnsw layer0 degree exceeds m0".into());
        }
        let base = u * m0;
        for slot in &mut layer0[base..base + l] {
            let nb = c.u32()?;
            if (nb as usize) >= n {
                return Err("hnsw layer0 neighbor out of range".into());
            }
            *slot = nb;
        }
    }
    let mut upper = Vec::with_capacity(n);
    for &lvl in &levels {
        if lvl == 0 {
            upper.push(Vec::new());
            continue;
        }
        let mut node_layers = Vec::with_capacity(lvl as usize);
        for _ in 0..lvl {
            let cnt = c.u16()? as usize;
            let mut nbs = Vec::with_capacity(cnt);
            for _ in 0..cnt {
                let nb = c.u32()?;
                if (nb as usize) >= n {
                    return Err("hnsw upper neighbor out of range".into());
                }
                nbs.push(nb);
            }
            node_layers.push(nbs);
        }
        upper.push(node_layers);
    }
    if c.pos != c.buf.len() {
        return Err("hnsw snapshot trailing bytes".into());
    }
    Ok(HnswIndex {
        dim,
        metric,
        params: HnswParams { m, m0, ef_construction, ef_search },
        vectors,
        inv_norms,
        levels,
        deleted,
        dead_count,
        layer0,
        layer0_len,
        upper,
        entry_point: (ep_raw != u32::MAX).then_some(ep_raw),
        max_level,
        rng_state,
    })
}

pub fn save_hnsw_to_store(
    store: &Store,
    key: &[u8],
    idx: &HnswIndex,
    corpus_hash: u64,
) -> Result<(), String> {
    let encoded = encode_hnsw(idx, corpus_hash);
    crate::store::set(store, b"", key, &encoded)
}

pub fn load_hnsw_from_store(
    store: &Store,
    key: &[u8],
    expected_corpus_hash: u64,
) -> Result<Option<HnswIndex>, String> {
    let Some(raw) = ops::get_physical(store, key)? else {
        return Ok(None);
    };
    match decode_hnsw(&raw, Some(expected_corpus_hash)) {
        Ok(idx) => Ok(Some(idx)),
        Err(_) => Ok(None), // stale or corrupt snapshot -> safe rebuild
    }
}

/// Delete all persisted HNSW snapshots belonging to `(prefix, index)`.
pub fn delete_hnsw_for_index(store: &Store, prefix: &[u8], index: &[u8]) {
    let pfx = hnsw_index_prefix(prefix, index);
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let _ = ops::for_each_prefix(store, &[pfx], &mut |k, _| {
        keys.push(k.to_vec());
        true
    });
    if keys.is_empty() {
        return;
    }
    let mut batch = crate::store::WriteBatch::default();
    for k in keys {
        batch.delete(k);
    }
    let _ = ops::batch_write(store, batch);
}

/// Delete every persisted HNSW snapshot in `store` (`FLUSHDB`).
pub fn clear_all_hnsw_snapshots(store: &Store) {
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let _ = ops::for_each_prefix(store, &[HNSW_SNAPSHOT_ROOT.to_vec()], &mut |k, _| {
        keys.push(k.to_vec());
        true
    });
    if keys.is_empty() {
        return;
    }
    let mut batch = crate::store::WriteBatch::default();
    for k in keys {
        batch.delete(k);
    }
    let _ = ops::batch_write(store, batch);
}

/// Encode `HnswSq8Index` into compact `RDBHNSW2` binary snapshot (`~90 MB` for 100k x 768d).
pub fn encode_hnsw_sq8(idx: &HnswSq8Index, corpus_hash: u64) -> Vec<u8> {
    let n = idx.levels.len();
    let est = HEADER_LEN + idx.dim * 8 + idx.codes.len() + n * 11 + n * idx.params.m0 * 2 + 64;
    let mut out = Vec::with_capacity(est);
    out.extend_from_slice(MAGIC_V2);
    out.extend_from_slice(&(idx.dim as u32).to_le_bytes());
    out.push(idx.metric as u8);
    out.extend_from_slice(&(idx.params.m as u16).to_le_bytes());
    out.extend_from_slice(&(idx.params.m0 as u16).to_le_bytes());
    out.extend_from_slice(&(idx.params.ef_construction as u32).to_le_bytes());
    out.extend_from_slice(&(idx.params.ef_search as u32).to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&(idx.dead_count as u32).to_le_bytes());
    out.extend_from_slice(&idx.entry_point.unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(&(idx.max_level as u32).to_le_bytes());
    out.extend_from_slice(&idx.rng_state.to_le_bytes());
    out.extend_from_slice(&corpus_hash.to_le_bytes());
    for &f in &idx.min { out.extend_from_slice(&f.to_le_bytes()); }
    for &f in &idx.scale { out.extend_from_slice(&f.to_le_bytes()); }
    out.extend_from_slice(&idx.codes);
    for &f in &idx.sq8_norm_sq { out.extend_from_slice(&f.to_le_bytes()); }
    for &f in &idx.inv_norms { out.extend_from_slice(&f.to_le_bytes()); }
    out.extend_from_slice(&idx.levels);
    out.extend_from_slice(&idx.deleted);
    out.extend_from_slice(&idx.layer0_len);
    for (u, &len) in idx.layer0_len.iter().enumerate() {
        let base = u * idx.params.m0;
        for &nb in &idx.layer0[base..base + (len as usize)] {
            out.extend_from_slice(&nb.to_le_bytes());
        }
    }
    for (u, &lvl) in idx.levels.iter().enumerate() {
        for layer in idx.upper[u].iter().take(lvl as usize) {
            let take = layer.len().min(u16::MAX as usize);
            out.extend_from_slice(&(take as u16).to_le_bytes());
            for &nb in &layer[..take] { out.extend_from_slice(&nb.to_le_bytes()); }
        }
    }
    let crc = crc32_ieee(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Decode either compact `RDBHNSW2` (native SQ8) or legacy `RDBHNSW1` (`f32` -> SQ8).
pub fn decode_hnsw_sq8(bytes: &[u8], expected_corpus_hash: Option<u64>) -> Result<HnswSq8Index, String> {
    if bytes.len() >= 8 && &bytes[..8] == MAGIC {
        return decode_hnsw(bytes, expected_corpus_hash).map(|f32_idx| hnsw_sq8_from_hnsw(&f32_idx));
    }
    if bytes.len() < HEADER_LEN + 4 {
        return Err("hnsw v2 snapshot too short".into());
    }
    let body_len = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().map_err(|_| "crc slice")?);
    if crc32_ieee(&bytes[..body_len]) != stored_crc {
        return Err("hnsw v2 snapshot crc32 mismatch".into());
    }
    let mut c = Cursor { buf: &bytes[..body_len], pos: 0 };
    if c.take(8)? != MAGIC_V2 {
        return Err("hnsw v2 snapshot bad magic".into());
    }
    let dim = c.u32()? as usize;
    let metric = HnswMetric::from_u8(c.u8()?).ok_or("hnsw v2 bad metric")?;
    let m = c.u16()? as usize;
    let m0 = c.u16()? as usize;
    let ef_construction = c.u32()? as usize;
    let ef_search = c.u32()? as usize;
    let n = c.u32()? as usize;
    let dead_count = c.u32()? as usize;
    let ep_raw = c.u32()?;
    let max_level = c.u32()? as usize;
    let rng_state = c.u64()?;
    let corpus_hash = c.u64()?;
    if expected_corpus_hash.is_some_and(|exp| exp != corpus_hash) {
        return Err("hnsw v2 corpus fingerprint mismatch".into());
    }
    if m0 == 0 || m0 > 255 || (ep_raw != u32::MAX && (ep_raw as usize) >= n) {
        return Err("hnsw v2 invalid parameters".into());
    }
    let read_f32s = |slice: &[u8]| -> Vec<f32> {
        slice.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect()
    };
    let min = read_f32s(c.take(dim.checked_mul(4).ok_or("dim overflow")?)?);
    let scale = read_f32s(c.take(dim.checked_mul(4).ok_or("dim overflow")?)?);
    let codes = c.take(n.checked_mul(dim).ok_or("codes overflow")?)?.to_vec();
    let sq8_norm_sq = read_f32s(c.take(n.checked_mul(4).ok_or("norm overflow")?)?);
    let inv_norms = read_f32s(c.take(n.checked_mul(4).ok_or("inv overflow")?)?);
    let levels = c.take(n)?.to_vec();
    let deleted = c.take(n)?.to_vec();
    let layer0_len = c.take(n)?.to_vec();
    let mut layer0 = vec![0u32; n.checked_mul(m0).ok_or("l0 overflow")?];
    for (u, &len) in layer0_len.iter().enumerate() {
        let l = len as usize;
        if l > m0 { return Err("hnsw v2 layer0 degree exceeds m0".into()); }
        let base = u * m0;
        for slot in &mut layer0[base..base + l] {
            let nb = c.u32()?;
            if (nb as usize) >= n { return Err("hnsw v2 layer0 nb out of bounds".into()); }
            *slot = nb;
        }
    }
    let mut upper = Vec::with_capacity(n);
    for &lvl in &levels {
        let mut node_layers = Vec::with_capacity(lvl as usize);
        for _ in 0..(lvl as usize) {
            let deg = c.u16()? as usize;
            let mut nbs = Vec::with_capacity(deg);
            for _ in 0..deg {
                let nb = c.u32()?;
                if (nb as usize) >= n { return Err("hnsw v2 upper nb out of bounds".into()); }
                nbs.push(nb);
            }
            node_layers.push(nbs);
        }
        upper.push(node_layers);
    }
    if c.pos != c.buf.len() {
        return Err("hnsw v2 snapshot trailing bytes".into());
    }
    Ok(HnswSq8Index {
        dim, metric, params: HnswParams { m, m0, ef_construction, ef_search },
        min, scale, codes, sq8_norm_sq, inv_norms, levels, deleted, dead_count,
        layer0, layer0_len, upper,
        entry_point: (ep_raw != u32::MAX).then_some(ep_raw),
        max_level, rng_state,
    })
}

pub fn save_hnsw_sq8_to_store(
    store: &Store,
    key: &[u8],
    idx: &HnswSq8Index,
    corpus_hash: u64,
) -> Result<(), String> {
    let encoded = encode_hnsw_sq8(idx, corpus_hash);
    crate::store::set(store, b"", key, &encoded)
}

pub fn load_hnsw_sq8_from_store(
    store: &Store,
    key: &[u8],
    expected_corpus_hash: u64,
) -> Result<Option<HnswSq8Index>, String> {
    let Some(raw) = ops::get_physical(store, key)? else {
        return Ok(None);
    };
    match decode_hnsw_sq8(&raw, Some(expected_corpus_hash)) {
        Ok(idx) => Ok(Some(idx)),
        Err(_) => Ok(None),
    }
}
