//! 256-stripe CAS + 1-wave direct-baton ORkv Meta Plane group-commit (`24-2`, strict `RPO=0`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify};

use super::meta_coalesce_ops::{execute_meta_wave, validate_meta_op};
use super::meta_plane::ExtentMetaPlane;
use super::meta_schema::{
    EcStripeRef, ExtentMeta, GcQueueEntry, MultipartPartMeta, ObjectManifest, SnapshotManifest,
};
use super::types::{ExtentError, ExtentId, ExtentResult, ReplicaTarget};

const MAX_META_WAVE_OPS: usize = 1024;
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

/// Atomic S3 `CopyObject` request serialized inside [`MetaWriteCoalescer`] (`29-1`).
pub struct CopyObjectAtomicReq {
    pub src_bucket: String,
    pub src_key: String,
    pub dst_bucket: String,
    pub dst_key: String,
    pub replace_content_type: Option<String>,
    pub src_if_match: Option<String>,
    pub src_if_none_match: Option<String>,
    pub dst_if_match: Option<String>,
    pub dst_if_none_match: Option<String>,
}

pub(crate) enum MetaWriteOp {
    PutObjectCas { bucket: String, manifest: ObjectManifest, expected_version_id: Option<u64> },
    DeleteObjectCas { bucket: String, key: String, expected_version_id: Option<u64> },
    CopyObjectAtomic(Box<CopyObjectAtomicReq>),
    CasAttachEcStripe { extent_id: ExtentId, expected_epoch: u64, ec_stripe: EcStripeRef },
    PutMpPart { bucket: String, upload_id: String, part: MultipartPartMeta },
    CompleteMultipart { bucket: String, upload_id: String, manifest: ObjectManifest, part_numbers: Vec<u32> },
    CommitSnapshot { sealed_em: ExtentMeta, snap: SnapshotManifest, old_obsolete: Vec<ExtentMeta>, gc_entries: Vec<GcQueueEntry> },
}

#[derive(Debug, Clone)]
pub(crate) enum MetaWriteOutcome {
    PutVersion(u64),
    Deleted(bool),
    Copied(Box<ObjectManifest>),
    EcAttached(Box<(ExtentMeta, Vec<ReplicaTarget>)>),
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

    pub(crate) fn lock_stripe_idx(&self, idx: usize) -> std::sync::MutexGuard<'_, ()> {
        self.stripes[idx & (NUM_CAS_STRIPES - 1)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn lock_stripe(&self, bucket: &str, key: &str) -> std::sync::MutexGuard<'_, ()> {
        self.lock_stripe_idx(cas_stripe_index(bucket, key))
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

    /// Non-blocking atomic batch submission (`1x WriteBatch + 1x fdatasync`, `RPO=0`, `30-1`).
    pub(crate) async fn submit_batch_async(
        self: &Arc<Self>,
        mp: &Arc<ExtentMetaPlane>,
        ops: Vec<MetaWriteOp>,
    ) -> ExtentResult<Vec<ExtentResult<MetaWriteOutcome>>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        for op in &ops {
            validate_meta_op(op)?;
        }
        let mut rxs = Vec::with_capacity(ops.len());
        let (leader, wake) = {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.urgent = true;
            for op in ops {
                let (tx, rx) = oneshot::channel();
                rxs.push(rx);
                st.queue.push_back(QueuedMetaOp { op, reply: MetaReply::Async(tx) });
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
        if leader { self.drain_async_waves(mp).await; }
        let mut out = Vec::with_capacity(rxs.len());
        for rx in rxs {
            let item = rx
                .await
                .map_err(|_| ExtentError::Io("meta write coalescer batch channel closed".into()))?;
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
        let is_urgent = matches!(
            op,
            MetaWriteOp::PutMpPart { .. }
                | MetaWriteOp::CompleteMultipart { .. }
                | MetaWriteOp::CasAttachEcStripe { .. }
                | MetaWriteOp::CopyObjectAtomic(_)
        );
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

/// Atomically copy an S3 [`ObjectManifest`] and increment shared chunk refcounts in one
/// serialized coalescer wave (`29-1`), eliminating copy-vs-delete dangling chunk races.
pub fn copy_object_atomic(
    mp: &ExtentMetaPlane,
    req: CopyObjectAtomicReq,
) -> ExtentResult<ObjectManifest> {
    match mp.coalescer.submit_sync(mp, MetaWriteOp::CopyObjectAtomic(Box::new(req)))? {
        MetaWriteOutcome::Copied(m) => Ok(*m),
        _ => Err(ExtentError::Protocol("unexpected atomic copy outcome".into())),
    }
}

/// Atomically attach an [`EcStripeRef`] to a `Sealed` extent inside [`MetaWriteCoalescer`]
/// + `ledger_mu` (`29-1`), rejecting concurrently deleted, already-tiered, or stale-epoch extents.
pub fn cas_attach_ec_stripe(
    mp: &ExtentMetaPlane,
    extent_id: ExtentId,
    expected_epoch: u64,
    ec_stripe: EcStripeRef,
) -> ExtentResult<(ExtentMeta, Vec<ReplicaTarget>)> {
    match mp.coalescer.submit_sync(
        mp,
        MetaWriteOp::CasAttachEcStripe { extent_id, expected_epoch, ec_stripe },
    )? {
        MetaWriteOutcome::EcAttached(pair) => Ok(*pair),
        _ => Err(ExtentError::Protocol("unexpected EC CAS attach outcome".into())),
    }
}

