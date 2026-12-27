//! Concurrent same-partition direct-baton Leader-Handoff coalescer for `orkv-log` (`21-5`).
//!
//! Coalesces concurrent `log_append*` callers targeting the same `(OrkvDb, stream)` into
//! ONE `orkv_log::log_append_batch_range` call (`1 fdatasync`, `RPO=0`), slicing exact
//! contiguous monotonic offsets back to each caller with zero thundering herd.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use orkv::OrkvDb;
use orkv_log::{log_append_batch_range, AppendPayload};

use crate::storage_port::orkv_adapter::map_orkv_err;
use crate::storage_port::types::PortResult;

const MAX_LOG_WAVE_CALLERS: usize = 256;
const MAX_LOG_WAVE_RECORDS: usize = 4096;
const LOG_COALESCE_WAIT_US: u64 = 35;

struct OffsetCell {
    done: AtomicBool,
    promoted: AtomicBool,
    thread: Thread,
    val: Mutex<Option<PortResult<u64>>>,
}

impl OffsetCell {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            thread: thread::current(),
            val: Mutex::new(None),
        })
    }
    fn complete(&self, res: PortResult<u64>) {
        *self.val.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
        self.done.store(true, Ordering::Release);
        self.thread.unpark();
    }
    fn promote_leader(&self) {
        self.promoted.store(true, Ordering::Release);
        self.thread.unpark();
    }
    fn take(&self) -> PortResult<u64> {
        self.val
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| Err(crate::storage_port::types::PortError::Io("missing log offset reply".into())))
    }
}

struct PendingLogBatch {
    epoch: u64,
    payloads: Vec<AppendPayload>,
    reply: Arc<OffsetCell>,
}

#[derive(Default)]
struct LogQueue {
    has_leader: bool,
    leader_waiting: Option<Thread>,
    pending_records: usize,
    pending: Vec<PendingLogBatch>,
}

struct StreamCoalescer {
    queue: Mutex<LogQueue>,
    inflight: AtomicUsize,
    last_wave: AtomicUsize,
}

impl Default for StreamCoalescer {
    fn default() -> Self {
        Self {
            queue: Mutex::new(LogQueue::default()),
            inflight: AtomicUsize::new(0),
            last_wave: AtomicUsize::new(1),
        }
    }
}

fn registry() -> &'static DashMap<(usize, String), Arc<StreamCoalescer>> {
    static REG: OnceLock<DashMap<(usize, String), Arc<StreamCoalescer>>> = OnceLock::new();
    REG.get_or_init(DashMap::new)
}

fn stream_coalescer(db: &OrkvDb, stream: &str) -> Arc<StreamCoalescer> {
    let key = (db as *const OrkvDb as usize, stream.to_string());
    if let Some(hit) = registry().get(&key) {
        return Arc::clone(hit.value());
    }
    let entry = registry().entry(key).or_insert_with(|| Arc::new(StreamCoalescer::default()));
    Arc::clone(entry.value())
}

struct InflightGuard<'a>(&'a AtomicUsize);
impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Coalesced `orkv-log` append returning the caller's exact assigned `first_offset` (`RPO=0`).
pub fn log_append_coalesced(
    db: &OrkvDb,
    stream: &str,
    epoch: u64,
    payloads: Vec<AppendPayload>,
) -> PortResult<u64> {
    if payloads.is_empty() {
        return Ok(0);
    }
    let sc = stream_coalescer(db, stream);
    let now_in = sc.inflight.fetch_add(1, Ordering::AcqRel) + 1;
    let _guard = InflightGuard(&sc.inflight);
    if now_in == 1 && sc.last_wave.load(Ordering::Acquire) <= 1 {
        let busy = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).has_leader;
        if !busy {
            let r = log_append_batch_range(&db.log, stream, epoch, &payloads).map_err(map_orkv_err)?;
            return Ok(r.first_offset);
        }
    }

    let rec_cnt = payloads.len();
    let slot = OffsetCell::new();
    let is_leader = {
        let mut q = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        q.pending_records += rec_cnt;
        q.pending.push(PendingLogBatch { epoch, payloads, reply: Arc::clone(&slot) });
        let target = sc.inflight.load(Ordering::Acquire).max(sc.last_wave.load(Ordering::Acquire)).min(MAX_LOG_WAVE_CALLERS);
        let desired = if target >= 8 { (target * 7) / 8 } else { target };
        if q.pending.len() >= desired || q.pending_records >= MAX_LOG_WAVE_RECORDS {
            if let Some(lt) = q.leader_waiting.take() {
                lt.unpark();
            }
        }
        if !q.has_leader {
            q.has_leader = true;
            true
        } else {
            false
        }
    };

    if !is_leader {
        loop {
            if slot.done.load(Ordering::Acquire) {
                return slot.take();
            }
            if slot.promoted.load(Ordering::Acquire) {
                break;
            }
            thread::park();
        }
    }

    let target = sc.inflight.load(Ordering::Acquire).max(sc.last_wave.load(Ordering::Acquire)).min(MAX_LOG_WAVE_CALLERS);
    let desired = if target >= 8 { (target * 7) / 8 } else { target };
    let wave = {
        let mut q = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if desired > 1 && q.pending.len() < desired && q.pending_records < MAX_LOG_WAVE_RECORDS {
            q.leader_waiting = Some(thread::current());
            drop(q);
            let deadline = Instant::now() + Duration::from_micros(LOG_COALESCE_WAIT_US);
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                thread::park_timeout(rem);
                let q2 = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if q2.pending.len() >= desired || q2.pending_records >= MAX_LOG_WAVE_RECORDS {
                    break;
                }
            }
            let mut q3 = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            q3.leader_waiting = None;
            q3.pending_records = 0;
            std::mem::take(&mut q3.pending)
        } else {
            q.pending_records = 0;
            std::mem::take(&mut q.pending)
        }
    };

    if !wave.is_empty() {
        let wlen = wave.len();
        let total_recs: usize = wave.iter().map(|b| b.payloads.len()).sum();
        let max_epoch = wave.iter().map(|b| b.epoch).max().unwrap_or(1);
        let mut merged = Vec::with_capacity(total_recs);
        let mut slices: Vec<(usize, Arc<OffsetCell>)> = Vec::with_capacity(wlen);
        for item in wave {
            let rel = merged.len();
            merged.extend(item.payloads);
            slices.push((rel, item.reply));
        }
        match log_append_batch_range(&db.log, stream, max_epoch, &merged).map_err(map_orkv_err) {
            Ok(range) => {
                for (rel, reply) in slices {
                    reply.complete(Ok(range.first_offset + rel as u64));
                }
            }
            Err(e) => {
                for (_, reply) in slices {
                    reply.complete(Err(e.clone()));
                }
            }
        }
        let cur_in = sc.inflight.load(Ordering::Acquire);
        sc.last_wave.store(
            if wlen >= 2 { wlen.max(cur_in).min(MAX_LOG_WAVE_CALLERS) } else { cur_in.max(1) },
            Ordering::Release,
        );
    }

    {
        let mut q = sc.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(next_leader) = q.pending.first() {
            next_leader.reply.promote_leader();
        } else {
            q.has_leader = false;
        }
    }
    slot.take()
}
