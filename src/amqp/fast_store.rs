//! Persistent hrtimer group-commit ELR writer (`RPO=0`) and batched
//! `BTreeSet<u64>` ack-cursor cache for AMQP 0-9-1 (`17-3`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::sync::mpsc::UnboundedSender;

use super::broker::AmqpRuntime;
use super::broker_deliver::{dispatch_queue, enqueue_persisted_into_queue};
use super::broker_store::{self, StoredMessage};
use super::fast_store_cursor::AckRangeSet;
use super::methods_enc::{encode_basic_ack, encode_channel_close};
use super::routing::QueueMeta;
use super::REPLY_INTERNAL_ERROR;
use crate::storage_port::multimodel::{log_append, log_truncate_before};
use crate::storage_port::types::LogAppendInput;
use crate::storage_port::StoragePort;

const MAX_WAVE_ITEMS: usize = 256;
const COALESCE_WINDOW: Duration = Duration::from_micros(220);
const IDLE_RESET_WINDOW: Duration = Duration::from_millis(20);
const CURSOR_FLUSH_INTERVAL: Duration = Duration::from_millis(4);
const CURSOR_BATCH_TRIGGER: u32 = 64;
const LOG_TRUNCATE_STRIDE: u64 = 4096;

/// One target queue delivery inside a persistent publish job.
pub struct PersistTarget {
    pub qname: String,
    pub qmeta: QueueMeta,
    pub msg: StoredMessage,
    pub encoded: Option<Vec<u8>>,
}

/// Asynchronous persistent publish job batched by the Leader ELR thread.
pub struct PersistJob {
    pub vhost: String,
    pub channel: u16,
    pub confirm_tag: Option<u64>,
    pub tx: UnboundedSender<Vec<u8>>,
    pub targets: Vec<PersistTarget>,
}

struct CachedCursor {
    head_offset: u64,
    acked: AckRangeSet,
    dirty: bool,
    advanced: bool,
    dirty_acks: u32,
    last_truncated_head: u64,
}

struct FastStoreState {
    jobs: VecDeque<PersistJob>,
    dirty_cursors: BTreeSet<(String, String)>,
    flushing: bool,
    flush_now: bool,
    shutdown: bool,
    last_wave_end: Option<Instant>,
    recent_batch: usize,
}

/// Group-commit ELR persister + in-memory `BTreeSet<u64>` ack-cursor cache.
pub struct AmqpFastStore {
    state: Mutex<FastStoreState>,
    cv: Condvar,
    done_cv: Condvar,
    pending_ops: AtomicUsize,
    cursors: DashMap<(String, String), Mutex<CachedCursor>>,
    defer_cursor_flush: bool,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AmqpFastStore {
    pub fn new(defer_cursor_flush: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FastStoreState {
                jobs: VecDeque::new(),
                dirty_cursors: BTreeSet::new(),
                flushing: false,
                flush_now: false,
                shutdown: false,
                last_wave_end: None,
                recent_batch: 1,
            }),
            cv: Condvar::new(),
            done_cv: Condvar::new(),
            pending_ops: AtomicUsize::new(0),
            cursors: DashMap::new(),
            defer_cursor_flush,
            worker: Mutex::new(None),
        })
    }

    pub fn start_worker(self: &Arc<Self>, rt_weak: Weak<AmqpRuntime>) {
        let mut slot = self.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let me = Arc::clone(self);
        match thread::Builder::new()
            .name("amqp-elr-leader".into())
            .spawn(move || me.run_leader_loop(rt_weak))
        {
            Ok(handle) => *slot = Some(handle),
            Err(e) => eprintln!("[amqp] failed to spawn amqp-elr-leader: {e}"),
        }
    }

    pub fn shutdown(&self) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.shutdown = true;
        self.cv.notify_all();
        self.done_cv.notify_all();
        drop(st);
        if let Some(h) = self.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            let _ = h.join();
        }
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        self.pending_ops.load(Ordering::Acquire) > 0
    }

    pub fn submit_persist(&self, job: PersistJob) {
        self.pending_ops.fetch_add(1, Ordering::Release);
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.jobs.push_back(job);
        self.cv.notify_one();
    }

    /// Barrier: drain all queued persistent publishes & dirty ack cursors to disk (`RPO=0`).
    pub fn flush_all_sync(&self) {
        if self.pending_ops.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.jobs.is_empty() && st.dirty_cursors.is_empty() && !st.flushing {
            return;
        }
        st.flush_now = true;
        self.cv.notify_one();
        while (!st.jobs.is_empty() || !st.dirty_cursors.is_empty() || st.flushing) && !st.shutdown {
            st = self.done_cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Record an acknowledged log offset in the range-compacted cursor cache (`18-2`).
    pub fn mark_acked(&self, port: &StoragePort, vhost: &str, queue: &str, offset: u64) {
        self.mark_acked_inner(port, vhost, queue, offset, !self.defer_cursor_flush);
    }

    /// Record an acknowledged log offset and flush cursor immediately to disk (`RPO=0` barrier
    /// for DLX/Reject/TTL settlement so rejected/dead-lettered messages never duplicate on crash).
    pub fn mark_acked_sync(&self, port: &StoragePort, vhost: &str, queue: &str, offset: u64) {
        self.mark_acked_inner(port, vhost, queue, offset, true);
    }

    /// Batch-record acknowledged offsets across queues (respects `defer_cursor_flush`, `33-2`).
    pub fn mark_acked_batch(
        &self,
        port: &StoragePort,
        updates: &BTreeMap<(String, String), Vec<u64>>,
    ) {
        self.mark_acked_batch_inner(port, updates, !self.defer_cursor_flush);
    }

    /// Batch-record acknowledged offsets across queues and flush cursors immediately (`1x fdatasync`, `RPO=0`).
    pub fn mark_acked_batch_sync(
        &self,
        port: &StoragePort,
        updates: &BTreeMap<(String, String), Vec<u64>>,
    ) {
        self.mark_acked_batch_inner(port, updates, true);
    }

    fn mark_acked_batch_inner(
        &self,
        port: &StoragePort,
        updates: &BTreeMap<(String, String), Vec<u64>>,
        force_sync: bool,
    ) {
        if updates.is_empty() {
            return;
        }
        let mut to_sync: Vec<(String, String, broker_store::QueueCursor, Option<u64>)> = Vec::new();
        let mut to_truncate: Vec<(String, String, u64)> = Vec::new();
        let mut dirty_keys: Vec<(String, String)> = Vec::new();

        for ((vhost, queue), offsets) in updates {
            if offsets.is_empty() {
                continue;
            }
            let key = (vhost.clone(), queue.clone());
            let entry = self.cursors.entry(key.clone()).or_insert_with(|| {
                let loaded = broker_store::load_cursor(port, vhost, queue);
                Mutex::new(CachedCursor {
                    head_offset: loaded.head_offset,
                    acked: AckRangeSet::from_cursor(&loaded),
                    dirty: false,
                    advanced: false,
                    dirty_acks: 0,
                    last_truncated_head: loaded.head_offset,
                })
            });
            let mut c = entry.value().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut touched_any = false;
            for &off in offsets {
                if off >= c.head_offset {
                    c.acked.insert(off);
                    touched_any = true;
                }
            }
            if !touched_any {
                continue;
            }
            let mut head = c.head_offset;
            let advanced = c.acked.advance_head(&mut head);
            c.head_offset = head;
            c.dirty = true;
            c.advanced |= advanced;
            c.dirty_acks = c.dirty_acks.saturating_add(offsets.len() as u32);
            if force_sync {
                let snap = c.acked.to_cursor(c.head_offset);
                let adv = c.advanced.then_some(c.head_offset);
                if c.head_offset.saturating_sub(c.last_truncated_head) >= LOG_TRUNCATE_STRIDE {
                    c.last_truncated_head = c.head_offset;
                    to_truncate.push((vhost.clone(), queue.clone(), c.head_offset));
                }
                c.dirty = false;
                c.advanced = false;
                c.dirty_acks = 0;
                to_sync.push((vhost.clone(), queue.clone(), snap, adv));
            } else {
                dirty_keys.push(key);
            }
        }

        if force_sync {
            if !to_sync.is_empty()
                && !super::extent_bridge::try_extent_sync_cursors_batch(port, &to_sync)
            {
                let batch: Vec<(String, String, broker_store::QueueCursor)> = to_sync
                    .into_iter()
                    .map(|(vh, qn, cur, _)| (vh, qn, cur))
                    .collect();
                broker_store::save_cursors_batch(port, &batch);
                for (vh, qn, head) in to_truncate {
                    let _ = log_truncate_before(port, &broker_store::log_topic(&vh, &qn), 0, head);
                }
            }
            return;
        }
        if !dirty_keys.is_empty() {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut added = 0usize;
            for k in dirty_keys {
                if st.dirty_cursors.insert(k) {
                    added += 1;
                }
            }
            if added > 0 {
                self.pending_ops.fetch_add(added, Ordering::Release);
            }
            self.cv.notify_one();
        }
    }

    fn mark_acked_inner(
        &self,
        port: &StoragePort,
        vhost: &str,
        queue: &str,
        offset: u64,
        force_sync: bool,
    ) {
        let key = (vhost.to_string(), queue.to_string());
        let entry = self.cursors.entry(key.clone()).or_insert_with(|| {
            let loaded = broker_store::load_cursor(port, vhost, queue);
            Mutex::new(CachedCursor {
                head_offset: loaded.head_offset,
                acked: AckRangeSet::from_cursor(&loaded),
                dirty: false,
                advanced: false,
                dirty_acks: 0,
                last_truncated_head: loaded.head_offset,
            })
        });
        let sync_snap = {
            let mut c = entry.value().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if offset < c.head_offset {
                return;
            }
            c.acked.insert(offset);
            let mut head = c.head_offset;
            let advanced = c.acked.advance_head(&mut head);
            c.head_offset = head;
            c.dirty = true;
            c.advanced |= advanced;
            c.dirty_acks = c.dirty_acks.saturating_add(1);
            if force_sync {
                let snap = c.acked.to_cursor(c.head_offset);
                let adv = c.advanced.then_some(c.head_offset);
                c.dirty = false;
                c.advanced = false;
                c.dirty_acks = 0;
                Some((snap, adv))
            } else {
                None
            }
        };
        drop(entry);
        if let Some((snap, adv_head)) = sync_snap {
            if !super::extent_bridge::try_extent_sync_cursor(port, vhost, queue, &snap, adv_head) {
                broker_store::save_cursor(port, vhost, queue, &snap);
                if let Some(head) = adv_head {
                    let _ = log_truncate_before(port, &broker_store::log_topic(vhost, queue), 0, head);
                }
            }
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.dirty_cursors.insert(key) {
            self.pending_ops.fetch_add(1, Ordering::Release);
        }
        self.cv.notify_one();
    }

    pub fn invalidate_queue(&self, vhost: &str, queue: &str) {
        let key = (vhost.to_string(), queue.to_string());
        self.cursors.remove(&key);
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.dirty_cursors.remove(&key) {
            self.pending_ops.fetch_sub(1, Ordering::Release);
        }
    }

    pub fn clear_cursors(&self) {
        self.cursors.clear();
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = st.dirty_cursors.len();
        st.dirty_cursors.clear();
        if removed > 0 {
            self.pending_ops.fetch_sub(removed, Ordering::Release);
        }
    }

    fn run_leader_loop(&self, rt_weak: Weak<AmqpRuntime>) {
        loop {
            let (wave, dirty_keys) = self.pop_next_wave();
            if wave.is_empty() && dirty_keys.is_empty() {
                return;
            }
            let total_ops = wave.len() + dirty_keys.len();
            let had_jobs = !wave.is_empty();
            if let Some(rt) = rt_weak.upgrade() {
                if had_jobs {
                    self.flush_publish_wave(&rt, wave);
                }
                if !dirty_keys.is_empty() {
                    self.flush_dirty_cursors(&rt.port, &dirty_keys);
                }
                drop(rt);
            }
            self.pending_ops.fetch_sub(total_ops, Ordering::Release);
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.flushing = false;
            if had_jobs {
                st.last_wave_end = Some(Instant::now());
            }
            self.done_cv.notify_all();
        }
    }

    fn pop_next_wave(&self) -> (Vec<PersistJob>, Vec<(String, String)>) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while st.jobs.is_empty() && st.dirty_cursors.is_empty() && !st.shutdown {
            st = self.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if st.shutdown && st.jobs.is_empty() && st.dirty_cursors.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let active = st.last_wave_end.is_some_and(|t| t.elapsed() < IDLE_RESET_WINDOW);
        if !active {
            st.recent_batch = 1;
        }
        if !st.flush_now && !st.shutdown && !st.jobs.is_empty() && st.jobs.len() < MAX_WAVE_ITEMS {
            // Zero wait for single-flight (c=1); adaptive hrtimer window when pipelined/concurrent.
            if st.jobs.len() >= 2 || st.recent_batch >= 2 {
                let target = st.recent_batch.clamp(4, MAX_WAVE_ITEMS);
                let deadline = Instant::now() + COALESCE_WINDOW;
                while !st.flush_now && !st.shutdown && st.jobs.len() < target {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
                    let (g, res) = self.cv.wait_timeout(st, rem).unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = g;
                    if res.timed_out() {
                        break;
                    }
                }
            }
        } else if st.jobs.is_empty() && !st.dirty_cursors.is_empty() && !st.flush_now && !st.shutdown {
            let deadline = Instant::now() + CURSOR_FLUSH_INTERVAL;
            while st.jobs.is_empty() && !st.flush_now && !st.shutdown {
                let hot = st.dirty_cursors.iter().any(|k| {
                    self.cursors.get(k).is_some_and(|c| {
                        c.value().lock().unwrap_or_else(std::sync::PoisonError::into_inner).dirty_acks
                            >= CURSOR_BATCH_TRIGGER
                    })
                });
                if hot {
                    break;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
                let (g, res) = self.cv.wait_timeout(st, rem).unwrap_or_else(std::sync::PoisonError::into_inner);
                st = g;
                if res.timed_out() {
                    break;
                }
            }
        }
        let take_n = st.jobs.len().min(MAX_WAVE_ITEMS);
        let wave: Vec<PersistJob> = st.jobs.drain(..take_n).collect();
        let dirty_keys: Vec<(String, String)> =
            std::mem::take(&mut st.dirty_cursors).into_iter().collect();
        st.flushing = true;
        st.flush_now = false;
        if !wave.is_empty() {
            st.recent_batch = ((st.recent_batch + wave.len() * 3) / 4).max(wave.len());
        }
        (wave, dirty_keys)
    }

    fn flush_publish_wave(&self, rt: &AmqpRuntime, mut wave: Vec<PersistJob>) {
        let mut job_err: Vec<Option<String>> = vec![None; wave.len()];
        if let Some(ert) = crate::state::lookup_extent_runtime_for_port(&rt.port) {
            type ExtentWave = (Vec<(usize, usize)>, Vec<(i64, Vec<u8>)>);
            let mut grouped: BTreeMap<(String, String), ExtentWave> = BTreeMap::new();
            for (ji, job) in wave.iter_mut().enumerate() {
                for (ti, tgt) in job.targets.iter_mut().enumerate() {
                    if let Some(payload) = tgt.encoded.take() {
                        let entry = grouped
                            .entry((job.vhost.clone(), tgt.qname.clone()))
                            .or_default();
                        entry.0.push((ji, ti));
                        entry.1.push((tgt.msg.enqueued_ms as i64, payload));
                    }
                }
            }
            let mut loc_groups = Vec::with_capacity(grouped.len());
            let mut batches = Vec::with_capacity(grouped.len());
            for ((vhost, qname), (locs, items)) in grouped {
                loc_groups.push(locs);
                batches.push((vhost, qname, items));
            }
            let results = super::extent_bridge::try_extent_publish_multi_queue_on_rt(&ert, batches);
            for (locs, append_res) in loc_groups.into_iter().zip(results) {
                match append_res {
                    Ok(base_off) => {
                        for (idx, (ji, ti)) in locs.into_iter().enumerate() {
                            wave[ji].targets[ti].msg.log_offset =
                                Some(base_off.saturating_add(idx as u64));
                        }
                    }
                    Err(e) => {
                        let msg = format!("persist failed: {e}");
                        for (ji, _) in locs {
                            if job_err[ji].is_none() {
                                job_err[ji] = Some(msg.clone());
                            }
                        }
                    }
                }
            }
        } else {
            type QueueWave = (Vec<(usize, usize)>, Vec<LogAppendInput>);
            let mut grouped: BTreeMap<(String, String), QueueWave> = BTreeMap::new();
            for (ji, job) in wave.iter_mut().enumerate() {
                for (ti, tgt) in job.targets.iter_mut().enumerate() {
                    if let Some(payload) = tgt.encoded.take() {
                        let entry = grouped
                            .entry((job.vhost.clone(), tgt.qname.clone()))
                            .or_default();
                        entry.0.push((ji, ti));
                        entry.1.push(LogAppendInput {
                            ts_ms: tgt.msg.enqueued_ms as i64,
                            flags: 0,
                            key: tgt.msg.routing_key.as_bytes().to_vec(),
                            value: payload,
                            headers: Vec::new(),
                        });
                    }
                }
            }
            for ((vhost, qname), (locs, entries)) in grouped {
                let append_res =
                    log_append(&rt.port, &broker_store::log_topic(&vhost, &qname), 0, &entries)
                        .map_err(|e| e.to_string());
                match append_res {
                    Ok(base_off) => {
                        for (idx, (ji, ti)) in locs.into_iter().enumerate() {
                            wave[ji].targets[ti].msg.log_offset =
                                Some(base_off.saturating_add(idx as u64));
                        }
                    }
                    Err(e) => {
                        let msg = format!("persist failed: {e}");
                        for (ji, _) in locs {
                            if job_err[ji].is_none() {
                                job_err[ji] = Some(msg.clone());
                            }
                        }
                    }
                }
            }
        }
        let mut touched: BTreeSet<(String, String)> = BTreeSet::new();
        for (job, err_opt) in wave.into_iter().zip(job_err) {
            if let Some(err_text) = err_opt {
                let _ = job.tx.send(encode_channel_close(job.channel, REPLY_INTERNAL_ERROR, &err_text, 60, 40));
                continue;
            }
            for tgt in job.targets {
                enqueue_persisted_into_queue(rt, &job.vhost, &tgt.qname, &tgt.qmeta, tgt.msg, 0);
                touched.insert((job.vhost.clone(), tgt.qname));
            }
            if let Some(seq) = job.confirm_tag {
                let _ = job.tx.send(encode_basic_ack(job.channel, seq, false));
            }
        }
        for (vh, qn) in touched {
            dispatch_queue(rt, &vh, &qn);
        }
    }

    fn flush_dirty_cursors(&self, port: &StoragePort, keys: &[(String, String)]) {
        for (vhost, queue) in keys {
            let snap = self.cursors.get(&(vhost.clone(), queue.clone())).and_then(|e| {
                let mut c = e.value().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !c.dirty {
                    return None;
                }
                let cur = c.acked.to_cursor(c.head_offset);
                let adv = c.advanced.then_some(c.head_offset);
                c.dirty = false;
                c.advanced = false;
                c.dirty_acks = 0;
                Some((cur, adv))
            });
            if let Some((cur, adv_head)) = snap {
                if !super::extent_bridge::try_extent_sync_cursor(port, vhost, queue, &cur, adv_head) {
                    broker_store::save_cursor(port, vhost, queue, &cur);
                    if let Some(head) = adv_head {
                        let _ = log_truncate_before(port, &broker_store::log_topic(vhost, queue), 0, head);
                    }
                }
            }
        }
    }
}

/// Convert a standalone `QueueCursor` into an ORkv Meta Plane `AmqpQueueCursorMeta` (`22-4`).
pub fn to_extent_cursor_meta(
    cur: &super::broker_store::QueueCursor,
    updated_ms: u64,
) -> crate::extent::meta_schema::AmqpQueueCursorMeta {
    let set = AckRangeSet::from_cursor(cur);
    let compacted = set.to_cursor(cur.head_offset);
    crate::extent::meta_schema::AmqpQueueCursorMeta {
        head_offset: cur.head_offset,
        acked_ranges: compacted.acked_ranges,
        updated_ms,
    }
}
