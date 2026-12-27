//! 256-stripe CAS + 1-wave direct-baton ORkv Meta Plane group-commit (`24-2`, strict `RPO=0`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify};

use crate::storage_port::types::{batch_delete, batch_put, new_batch, PortWriteBatch};
use crate::storage_port;

use super::meta_plane::{alloc_version_id, apply_chunk_ref_deltas_map, now_ms, ExtentMetaPlane};
use super::meta_schema::{
    decode_object_manifest, encode_object_manifest, extent_ledger_key, gc_queue_key, mp_part_key,
    mp_session_key, object_key, snapshot_key, ExtentMeta, GcQueueEntry, MultipartPartMeta,
    ObjectManifest, SnapshotManifest, INLINE_MAX_BYTES, META_CF,
};
use super::types::{ExtentError, ExtentId, ExtentResult};

const MAX_META_WAVE_OPS: usize = 512;
const PHASE_ALIGN_TIMEOUT_MS: u64 = 2;
const IDLE_RESET_MS: u64 = 15;
const NUM_CAS_STRIPES: usize = 256;

/// 256-stripe FNV-1a hash mapping `(bucket, key)` to stripe index `0..256`.
pub fn cas_stripe_index(bucket: &str, key: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bucket.as_bytes().iter().chain(&[0u8]).chain(key.as_bytes()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) & (NUM_CAS_STRIPES - 1)
}

pub(crate) enum MetaWriteOp {
    PutObjectCas { bucket: String, manifest: ObjectManifest, expected_version_id: Option<u64> },
    DeleteObjectCas { bucket: String, key: String, expected_version_id: Option<u64> },
    PutMpPart { bucket: String, upload_id: String, part: MultipartPartMeta },
    CompleteMultipart { bucket: String, upload_id: String, manifest: ObjectManifest, part_numbers: Vec<u32> },
    CommitSnapshot { sealed_em: ExtentMeta, snap: SnapshotManifest, old_obsolete: Vec<ExtentMeta>, gc_entries: Vec<GcQueueEntry> },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum MetaWriteOutcome {
    PutVersion(u64),
    Deleted(bool),
    Unit,
}

struct SyncWaiter {
    thread: Thread,
    slot: Mutex<Option<ExtentResult<MetaWriteOutcome>>>,
}

struct BatchSyncWaiter {
    thread: Thread,
    remaining: AtomicUsize,
    slots: Vec<Mutex<Option<ExtentResult<MetaWriteOutcome>>>>,
}

enum MetaReply {
    Sync(Arc<SyncWaiter>),
    BatchSync { waiter: Arc<BatchSyncWaiter>, idx: usize },
    Async(oneshot::Sender<ExtentResult<MetaWriteOutcome>>),
}

impl MetaReply {
    fn deliver(self, res: ExtentResult<MetaWriteOutcome>) {
        match self {
            MetaReply::Sync(w) => {
                *w.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                w.thread.unpark();
            }
            MetaReply::BatchSync { waiter, idx } => {
                *waiter.slots[idx].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                if waiter.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    waiter.thread.unpark();
                }
            }
            MetaReply::Async(tx) => { let _ = tx.send(res); }
        }
    }
}

struct QueuedMetaOp {
    op: MetaWriteOp,
    reply: MetaReply,
}

struct MetaCoalesceState {
    queue: VecDeque<QueuedMetaOp>,
    in_flight: bool,
    urgent: bool,
    peak_wave: usize,
    consec_timeouts: u8,
    waiting_target: usize,
    last_wave_end: Option<Instant>,
}

/// Shared 256-stripe CAS + 1-wave direct-baton ORkv Meta Plane group-commit engine.
pub struct MetaWriteCoalescer {
    stripes: Vec<Mutex<()>>,
    state: Mutex<MetaCoalesceState>,
    target_ready: Notify,
    waves_committed: AtomicU64,
    ops_committed: AtomicU64,
}

impl Default for MetaWriteCoalescer {
    fn default() -> Self { Self::new() }
}

impl MetaWriteCoalescer {
    pub fn new() -> Self {
        Self {
            stripes: (0..NUM_CAS_STRIPES).map(|_| Mutex::new(())).collect(),
            state: Mutex::new(MetaCoalesceState {
                queue: VecDeque::with_capacity(MAX_META_WAVE_OPS),
                in_flight: false, urgent: false, peak_wave: 1, consec_timeouts: 0, waiting_target: 0, last_wave_end: None,
            }),
            target_ready: Notify::new(),
            waves_committed: AtomicU64::new(0),
            ops_committed: AtomicU64::new(0),
        }
    }

    pub fn stats(&self) -> (u64, u64) {
        (self.waves_committed.load(Ordering::Relaxed), self.ops_committed.load(Ordering::Relaxed))
    }

    pub(crate) fn lock_stripe(&self, bucket: &str, key: &str) -> std::sync::MutexGuard<'_, ()> {
        self.stripes[cas_stripe_index(bucket, key)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Synchronous direct-baton submission (`thread::park/unpark`, zero `notify_all` herd).
    pub(crate) fn submit_sync(&self, mp: &ExtentMetaPlane, op: MetaWriteOp) -> ExtentResult<MetaWriteOutcome> {
        validate_meta_op(&op)?;
        let waiter = Arc::new(SyncWaiter { thread: thread::current(), slot: Mutex::new(None) });
        let (leader, wake) = self.enqueue(op, MetaReply::Sync(Arc::clone(&waiter)));
        if wake { self.target_ready.notify_one(); }
        if leader { self.drain_sync_waves(mp); }
        loop {
            if let Some(res) = waiter.slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                return res;
            }
            thread::park();
        }
    }


    /// Submit a batch of CAS meta ops atomically through the shared 256-stripe coalescer (`27-2`, `RPO=0`).
    pub(crate) fn submit_batch_sync(
        &self,
        mp: &ExtentMetaPlane,
        ops: Vec<MetaWriteOp>,
    ) -> ExtentResult<Vec<ExtentResult<MetaWriteOutcome>>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        for op in &ops {
            validate_meta_op(op)?;
        }
        let n = ops.len();
        let waiter = Arc::new(BatchSyncWaiter {
            thread: thread::current(),
            remaining: AtomicUsize::new(n),
            slots: (0..n).map(|_| Mutex::new(None)).collect(),
        });
        let (leader, wake) = {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.urgent = true;
            for (idx, op) in ops.into_iter().enumerate() {
                st.queue.push_back(QueuedMetaOp {
                    op,
                    reply: MetaReply::BatchSync { waiter: Arc::clone(&waiter), idx },
                });
            }
            if !st.in_flight {
                st.in_flight = true;
                (true, false)
            } else {
                let hit = st.waiting_target > 0;
                if hit { st.waiting_target = 0; }
                (false, hit)
            }
        };
        if wake { self.target_ready.notify_one(); }
        if leader { self.drain_sync_waves(mp); }
        while waiter.remaining.load(Ordering::Acquire) > 0 {
            thread::park();
        }
        let mut out = Vec::with_capacity(n);
        for slot in &waiter.slots {
            let item = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or_else(|| Err(ExtentError::Io("missing batch meta reply".into())));
            out.push(item);
        }
        Ok(out)
    }

    /// Non-blocking async submission (`oneshot` + zero-spin `Notify` phase alignment + `spawn_blocking`).
    pub(crate) async fn submit_async(
        self: &Arc<Self>,
        mp: &Arc<ExtentMetaPlane>,
        op: MetaWriteOp,
    ) -> ExtentResult<MetaWriteOutcome> {
        validate_meta_op(&op)?;
        let (tx, rx) = oneshot::channel();
        let (leader, wake) = self.enqueue(op, MetaReply::Async(tx));
        if wake { self.target_ready.notify_one(); }
        if leader { self.drain_async_waves(mp).await; }
        rx.await.map_err(|_| ExtentError::Io("meta write coalescer channel closed".into()))?
    }

    fn enqueue(&self, op: MetaWriteOp, reply: MetaReply) -> (bool, bool) {
        let is_urgent = matches!(op, MetaWriteOp::PutMpPart { .. } | MetaWriteOp::CompleteMultipart { .. });
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if is_urgent { st.urgent = true; }
        st.queue.push_back(QueuedMetaOp { op, reply });
        if !st.in_flight {
            st.in_flight = true;
            (true, false)
        } else {
            let hit = st.waiting_target > 0 && (is_urgent || st.queue.len() >= st.waiting_target);
            if hit { st.waiting_target = 0; }
            (false, hit)
        }
    }

    fn drain_batch_locked(&self) -> (Vec<MetaWriteOp>, Vec<MetaReply>) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = st.queue.len().min(MAX_META_WAVE_OPS);
        if n == 0 {
            st.in_flight = false;
            return (Vec::new(), Vec::new());
        }
        let (mut ops, mut replies) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for _ in 0..n {
            if let Some(q) = st.queue.pop_front() { ops.push(q.op); replies.push(q.reply); }
        }
        let had_urgent = st.urgent;
        st.urgent = false;
        if !had_urgent {
            st.peak_wave = st.peak_wave.max(ops.len());
        }
        (ops, replies)
    }

    fn finish_wave_deliver(&self, replies: Vec<MetaReply>, results: Vec<ExtentResult<MetaWriteOutcome>>) -> bool {
        self.waves_committed.fetch_add(1, Ordering::Relaxed);
        self.ops_committed.fetch_add(replies.len() as u64, Ordering::Relaxed);
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).last_wave_end = Some(Instant::now());
        for (reply, res) in replies.into_iter().zip(results) { reply.deliver(res); }
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.queue.is_empty() { st.in_flight = false; false } else { true }
    }

    fn drain_sync_waves(&self, mp: &ExtentMetaPlane) {
        loop {
            let (ops, replies) = self.drain_batch_locked();
            if ops.is_empty() { return; }
            let results = execute_meta_wave(mp, ops);
            if !self.finish_wave_deliver(replies, results) { return; }
        }
    }

    async fn drain_async_waves(&self, mp: &Arc<ExtentMetaPlane>) {
        loop {
            let notified = self.target_ready.notified();
            tokio::pin!(notified);
            let need_wait = {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.last_wave_end.is_none_or(|t| t.elapsed() >= Duration::from_millis(IDLE_RESET_MS)) {
                    st.peak_wave = 1;
                }
                let target = st.peak_wave.min(MAX_META_WAVE_OPS);
                if !st.urgent && target > 1 && st.queue.len() < target {
                    notified.as_mut().enable();
                    st.waiting_target = target;
                    true
                } else {
                    st.waiting_target = 0;
                    false
                }
            };
            if need_wait {
                let to = tokio::time::timeout(Duration::from_millis(PHASE_ALIGN_TIMEOUT_MS), notified).await.is_err();
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                st.waiting_target = 0;
                if to {
                    st.consec_timeouts = st.consec_timeouts.saturating_add(1);
                    if st.consec_timeouts >= 2 {
                        st.peak_wave = st.queue.len().max(1);
                        st.consec_timeouts = 0;
                    }
                } else {
                    st.consec_timeouts = 0;
                }
            }
            let (ops, replies) = self.drain_batch_locked();
            if ops.is_empty() { return; }
            let n_ops = ops.len();
            let mp_c = Arc::clone(mp);
            let results = match tokio::task::spawn_blocking(move || execute_meta_wave(&mp_c, ops)).await {
                Ok(r) => r,
                Err(e) => (0..n_ops).map(|_| Err(ExtentError::Io(e.to_string()))).collect(),
            };
            if !self.finish_wave_deliver(replies, results) { return; }
        }
    }
}

fn validate_meta_op(op: &MetaWriteOp) -> ExtentResult<()> {
    if let MetaWriteOp::PutObjectCas { manifest, .. } = op {
        if let Some(ref inline) = manifest.inline_data {
            if inline.len() > INLINE_MAX_BYTES {
                return Err(ExtentError::InvalidArg(format!(
                    "inline object {} bytes exceeds {} KiB cap", inline.len(), INLINE_MAX_BYTES / 1024
                )));
            }
            if !manifest.chunks.is_empty() {
                return Err(ExtentError::InvalidArg("inline object must not carry chunks".into()));
            }
        }
    }
    Ok(())
}

fn add_chunk_deltas(map: &mut HashMap<ExtentId, (i64, u64, u64)>, chunks: &[super::meta_schema::ChunkRef], add: bool) {
    for c in chunks {
        let e = map.entry(c.extent_id).or_insert((0, 0, 0));
        if add { e.0 += 1; e.1 += u64::from(c.len); } else { e.0 -= 1; e.2 += u64::from(c.len); }
    }
}

fn load_with_overlay(
    mp: &ExtentMetaPlane,
    overlay: &HashMap<Vec<u8>, Option<ObjectManifest>>,
    ok_key: &[u8],
    skip_inline_decode: bool,
) -> ExtentResult<Option<ObjectManifest>> {
    if let Some(hit) = overlay.get(ok_key) { return Ok(hit.clone()); }
    match storage_port::kv_get(&mp.port, META_CF, ok_key).map_err(|e| ExtentError::Io(e.to_string()))? {
        // OMN1 inline objects are guaranteed to carry 0 chunks; unconditional PUTs need no decode!
        Some(raw) if skip_inline_decode && raw.len() >= 8 && &raw[0..4] == b"OMN1" => Ok(None),
        Some(raw) => Ok(Some(decode_object_manifest(&raw)?)),
        None => Ok(None),
    }
}

fn execute_meta_wave(mp: &ExtentMetaPlane, ops: Vec<MetaWriteOp>) -> Vec<ExtentResult<MetaWriteOutcome>> {
    let mut wb: PortWriteBatch = new_batch();
    let mut overlay: HashMap<Vec<u8>, Option<ObjectManifest>> = HashMap::with_capacity(ops.len());
    let mut deltas: HashMap<ExtentId, (i64, u64, u64)> = HashMap::new();
    let mut out: Vec<ExtentResult<MetaWriteOutcome>> = Vec::with_capacity(ops.len());

    for op in ops {
        match op {
            MetaWriteOp::PutObjectCas { bucket, mut manifest, expected_version_id } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &manifest.key);
                let ok_key = object_key(&bucket, &manifest.key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, expected_version_id.is_none()) { Ok(p) => p, Err(e) => { out.push(Err(e)); continue; } };
                if let Some(exp) = expected_version_id {
                    let cur_v = prev.as_ref().map_or(0, |m| m.version_id);
                    if cur_v != exp {
                        out.push(Err(ExtentError::InvalidArg(format!("cas version conflict: expected={exp} actual={cur_v}"))));
                        continue;
                    }
                }
                let ver = alloc_version_id(mp);
                manifest.version_id = ver;
                if manifest.last_modified_ms == 0 { manifest.last_modified_ms = now_ms(); }
                let enc = match encode_object_manifest(&manifest) { Ok(b) => b, Err(e) => { out.push(Err(e)); continue; } };
                add_chunk_deltas(&mut deltas, &manifest.chunks, true);
                if let Some(ref old) = prev { add_chunk_deltas(&mut deltas, &old.chunks, false); }
                batch_put(&mut wb, META_CF, ok_key.clone(), enc);
                overlay.insert(ok_key, Some(manifest));
                out.push(Ok(MetaWriteOutcome::PutVersion(ver)));
            }
            MetaWriteOp::CommitSnapshot { sealed_em, snap, old_obsolete, gc_entries } => {
                let mut enc_err = None;
                let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(2 + old_obsolete.len() + gc_entries.len());
                match serde_json::to_vec(&sealed_em) {
                    Ok(v) => rows.push((extent_ledger_key(sealed_em.extent_id), v)),
                    Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                }
                if enc_err.is_none() {
                    match serde_json::to_vec(&snap) {
                        Ok(v) => rows.push((snapshot_key(&snap.namespace, &snap.name), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                for em in old_obsolete {
                    if enc_err.is_some() { break; }
                    match serde_json::to_vec(&em) {
                        Ok(v) => rows.push((extent_ledger_key(em.extent_id), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                for gc in gc_entries {
                    if enc_err.is_some() { break; }
                    match serde_json::to_vec(&gc) {
                        Ok(v) => rows.push((gc_queue_key(gc.extent_id), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                if let Some(e) = enc_err {
                    out.push(Err(e));
                    continue;
                }
                for (k, v) in rows {
                    batch_put(&mut wb, META_CF, k, v);
                }
                out.push(Ok(MetaWriteOutcome::Unit));
            }
            MetaWriteOp::DeleteObjectCas { bucket, key, expected_version_id } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &key);
                let ok_key = object_key(&bucket, &key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, false) {
                    Ok(Some(p)) => p,
                    Ok(None) => { out.push(Ok(MetaWriteOutcome::Deleted(false))); continue; }
                    Err(e) => { out.push(Err(e)); continue; }
                };
                if let Some(exp) = expected_version_id {
                    if prev.version_id != exp {
                        out.push(Err(ExtentError::InvalidArg(format!("cas delete version conflict: expected={exp} actual={}", prev.version_id))));
                        continue;
                    }
                }
                add_chunk_deltas(&mut deltas, &prev.chunks, false);
                batch_delete(&mut wb, META_CF, ok_key.clone());
                overlay.insert(ok_key, None);
                out.push(Ok(MetaWriteOutcome::Deleted(true)));
            }
            MetaWriteOp::PutMpPart { bucket, upload_id, part } => {
                let enc = match serde_json::to_vec(&part) {
                    Ok(b) => b,
                    Err(e) => { out.push(Err(ExtentError::Protocol(format!("meta encode: {e}")))); continue; }
                };
                batch_put(&mut wb, META_CF, mp_part_key(&bucket, &upload_id, part.part_number), enc);
                out.push(Ok(MetaWriteOutcome::Unit));
            }
            MetaWriteOp::CompleteMultipart { bucket, upload_id, mut manifest, part_numbers } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &manifest.key);
                let ok_key = object_key(&bucket, &manifest.key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, true) { Ok(p) => p, Err(e) => { out.push(Err(e)); continue; } };
                let ver = alloc_version_id(mp);
                manifest.version_id = ver;
                if manifest.last_modified_ms == 0 { manifest.last_modified_ms = now_ms(); }
                let enc = match encode_object_manifest(&manifest) { Ok(b) => b, Err(e) => { out.push(Err(e)); continue; } };
                add_chunk_deltas(&mut deltas, &manifest.chunks, true);
                if let Some(ref old) = prev { add_chunk_deltas(&mut deltas, &old.chunks, false); }
                batch_put(&mut wb, META_CF, ok_key.clone(), enc);
                batch_delete(&mut wb, META_CF, mp_session_key(&bucket, &upload_id));
                for pno in part_numbers { batch_delete(&mut wb, META_CF, mp_part_key(&bucket, &upload_id, pno)); }
                overlay.insert(ok_key, Some(manifest));
                out.push(Ok(MetaWriteOutcome::PutVersion(ver)));
            }
        }
    }
    if wb.ops.is_empty() { return out; }
    let res = (|| -> ExtentResult<()> {
        if !deltas.is_empty() {
            let _lg = mp.ledger_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_chunk_ref_deltas_map(mp, &mut wb, deltas)?;
        }
        storage_port::kv_write_batch(&mp.port, wb).map_err(|e| ExtentError::Io(e.to_string()))
    })();
    match res {
        Ok(()) => out,
        Err(e) => { let msg = e.to_string(); out.into_iter().map(|_| Err(ExtentError::Io(msg.clone()))).collect() }
    }
}
