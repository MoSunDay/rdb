//! 1-wave direct-baton Extent Log write coalescer (`24-1`, strict `RPO=0`).
//!
//! Coalesces concurrent Kafka/AMQP producer writes targeting the same [`ExtentSegmentedLog`]
//! into a single parallel 3-replica `OP_APPEND_BATCH_AT` wave (`1x fdatasync` across all 3
//! nodes + periodic `LogSegmentMeta` checkpoint with `.ext` tail hydration on crash).
//! Uses direct-baton leadership handoff (`oneshot`) plus zero-spin `Notify` phase alignment
//! so concurrent producers lock into full-sized waves without `(1, N-1)` ping-pong or
//! single-writer latency overhead.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{oneshot, Notify};

use super::log_bridge::{append_batches_wave, AppendedEntry, ExtentSegmentedLog, WaveAppendItem};
use super::meta_schema::LogSegmentMeta;
use super::types::{ExtentError, ExtentResult};

const MAX_WAVE_ITEMS: usize = 64;
const MAX_WAVE_BYTES: usize = 8 * 1024 * 1024;
const TARGET_WAVE_BYTES: usize = 2 * 1024 * 1024;
const PHASE_ALIGN_TIMEOUT_MS: u64 = 2;
const IDLE_RESET_MS: u64 = 15;

struct QueuedWrite {
    item: WaveAppendItem,
    reply: oneshot::Sender<ExtentResult<AppendedEntry>>,
}

struct CoalescerState {
    queue: VecDeque<QueuedWrite>,
    queued_bytes: usize,
    in_flight: bool,
    peak_wave: usize,
    waiting_target: usize,
    last_wave_end: Option<Instant>,
}

/// Per-stream 1-wave direct-baton coalescer driving `append_batches_wave`.
pub struct ExtentLogCoalescer {
    state: Mutex<CoalescerState>,
    target_ready: Notify,
    waves_committed: AtomicU64,
    items_committed: AtomicU64,
}

impl Default for ExtentLogCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtentLogCoalescer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CoalescerState {
                queue: VecDeque::with_capacity(MAX_WAVE_ITEMS),
                queued_bytes: 0,
                in_flight: false,
                peak_wave: 1,
                waiting_target: 0,
                last_wave_end: None,
            }),
            target_ready: Notify::new(),
            waves_committed: AtomicU64::new(0),
            items_committed: AtomicU64::new(0),
        }
    }

    /// Snapshot `(waves_committed, items_committed)` for observability & verification.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.waves_committed.load(Ordering::Relaxed),
            self.items_committed.load(Ordering::Relaxed),
        )
    }

    /// Submit one write item into the wave coalescer. Returns only AFTER the wave has
    /// `fdatasync`ed across all required Extent replicas (`SyncMode::Full`, `RPO=0`).
    pub async fn submit<S, F>(
        self: &Arc<Self>,
        log: &ExtentSegmentedLog,
        item: WaveAppendItem,
        stamp_payload: S,
        persist_seg_meta: F,
    ) -> ExtentResult<AppendedEntry>
    where
        S: Fn(&mut [u8], u64, u64),
        F: Fn(&LogSegmentMeta) -> ExtentResult<()>,
    {
        let (tx, rx) = oneshot::channel();
        let item_bytes = item.payload.len();
        let (become_leader, notify_leader) = {
            let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.queued_bytes = st.queued_bytes.saturating_add(item_bytes);
            st.queue.push_back(QueuedWrite { item, reply: tx });
            if !st.in_flight {
                st.in_flight = true;
                (true, false)
            } else {
                let hit = st.waiting_target > 0
                    && (st.queue.len() >= st.waiting_target || st.queued_bytes >= TARGET_WAVE_BYTES);
                if hit {
                    st.waiting_target = 0;
                }
                (false, hit)
            }
        };

        if notify_leader {
            self.target_ready.notify_one();
        }
        if become_leader {
            self.drain_waves_as_leader(log, &stamp_payload, &persist_seg_meta).await;
        }

        rx.await
            .map_err(|_| ExtentError::Io("extent write coalescer channel closed".into()))?
    }

    async fn drain_waves_as_leader<S, F>(
        &self,
        log: &ExtentSegmentedLog,
        stamp_payload: &S,
        persist_seg_meta: &F,
    ) where
        S: Fn(&mut [u8], u64, u64),
        F: Fn(&LogSegmentMeta) -> ExtentResult<()>,
    {
        loop {
            let notified = self.target_ready.notified();
            tokio::pin!(notified);
            let need_wait = {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let idle = st
                    .last_wave_end
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(IDLE_RESET_MS));
                if idle {
                    st.peak_wave = 1;
                }
                let target = st.peak_wave.min(MAX_WAVE_ITEMS);
                if target > 1 && st.queue.len() < target && st.queued_bytes < TARGET_WAVE_BYTES {
                    notified.as_mut().enable();
                    st.waiting_target = target;
                    true
                } else {
                    st.waiting_target = 0;
                    false
                }
            };
            if need_wait {
                let timed_out =
                    tokio::time::timeout(Duration::from_millis(PHASE_ALIGN_TIMEOUT_MS), notified)
                        .await
                        .is_err();
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                st.waiting_target = 0;
                if timed_out {
                    st.peak_wave = st.queue.len().max(1);
                }
            }

            let mut wave_items = Vec::with_capacity(MAX_WAVE_ITEMS);
            let mut waiters = Vec::with_capacity(MAX_WAVE_ITEMS);
            let mut acc_bytes = 0usize;
            {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while let Some(front) = st.queue.front() {
                    let next_len = front.item.payload.len();
                    if !wave_items.is_empty()
                        && (wave_items.len() >= MAX_WAVE_ITEMS || acc_bytes + next_len > MAX_WAVE_BYTES)
                    {
                        break;
                    }
                    if let Some(q) = st.queue.pop_front() {
                        st.queued_bytes = st.queued_bytes.saturating_sub(q.item.payload.len());
                        acc_bytes += q.item.payload.len();
                        wave_items.push(q.item);
                        waiters.push(q.reply);
                    }
                }
                if wave_items.is_empty() {
                    st.in_flight = false;
                    return;
                }
                st.peak_wave = st.peak_wave.max(wave_items.len());
            }

            let committed_n = wave_items.len() as u64;
            let res = append_batches_wave(log, wave_items, stamp_payload, persist_seg_meta).await;
            self.waves_committed.fetch_add(1, Ordering::Relaxed);
            self.items_committed.fetch_add(committed_n, Ordering::Relaxed);

            {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                st.last_wave_end = Some(Instant::now());
            }
            match res {
                Ok(entries) => {
                    for (tx, entry) in waiters.into_iter().zip(entries) {
                        let _ = tx.send(Ok(entry));
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    let is_stale = match e {
                        ExtentError::StaleEpoch { current_epoch, req_epoch } => {
                            Some((current_epoch, req_epoch))
                        }
                        _ => None,
                    };
                    for tx in waiters {
                        let err = match is_stale {
                            Some((current_epoch, req_epoch)) => {
                                ExtentError::StaleEpoch { current_epoch, req_epoch }
                            }
                            None => ExtentError::Io(msg.clone()),
                        };
                        let _ = tx.send(Err(err));
                    }
                }
            }

            let keep_going = {
                let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.queue.is_empty() {
                    st.in_flight = false;
                    false
                } else {
                    true
                }
            };
            if !keep_going {
                return;
            }
        }
    }
}
