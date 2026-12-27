//! Cross-caller adaptive group-commit write coalescer for [`OrkvNativeCluster`] (`21-5`).
//!
//! Uses direct-baton 1-wave Leader-Handoff (`thread::park/unpark`, zero `notify_all`
//! thundering herd): each leader flushes strictly ONE merged same-region wave
//! (`1 local fdatasync + 1 pooled LZ4 quorum RTT`), hands the baton directly to
//! `q.pending[0]`, unparks its wave peers in parallel, and returns immediately.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use orkv_cluster::{
    dispatch_write_batch, lease_revoke_term, router_route_key_arc, EngineMode,
    RegionEpoch as OrkvEpoch, ReplicateOutcome,
};
use orkv_core::OrkvError;
use orkv_lsm::{new_write_batch, LsmWriteBatch};

use crate::storage_port::types::{PortError, PortResult};

use super::orkv_cluster::{
    current_role, map_cluster_err, OrkvNativeCluster, DEFAULT_REGION_ID,
};
use super::orkv_cluster_view::{orkv_cluster_current_epoch, primary_leader_hint};
use super::types::OrkvNodeRole;

const MAX_WAVE_BATCHES: usize = 256;
const MAX_WAVE_OPS: usize = 4096;
const COALESCE_WAIT_US: u64 = 35;

type RegionHint = Option<(u64, OrkvEpoch)>;
type RegionGroupMap = HashMap<Option<(u64, u64, u64)>, (RegionHint, Vec<PendingWrite>)>;

struct WaitCell {
    done: AtomicBool,
    promoted: AtomicBool,
    thread: Thread,
    val: Mutex<Option<PortResult<(u64, ReplicateOutcome)>>>,
}

impl WaitCell {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            thread: thread::current(),
            val: Mutex::new(None),
        })
    }
    fn complete(&self, res: PortResult<(u64, ReplicateOutcome)>) {
        *self.val.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
        self.done.store(true, Ordering::Release);
        self.thread.unpark();
    }
    fn promote_leader(&self) {
        self.promoted.store(true, Ordering::Release);
        self.thread.unpark();
    }
    fn take(&self) -> PortResult<(u64, ReplicateOutcome)> {
        self.val
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| Err(crate::storage_port::types::PortError::Io("coalesced write reply missing".to_string())))
    }
}

struct PendingWrite {
    batch: LsmWriteBatch,
    hint: RegionHint,
    routing_key: Option<Vec<u8>>,
    reply: Arc<WaitCell>,
}

#[derive(Default)]
struct CoalesceQueue {
    has_leader: bool,
    leader_waiting: Option<Thread>,
    pending_ops: usize,
    pending: Vec<PendingWrite>,
}

/// Shared direct-baton 1-wave Leader-Handoff coalescer owned by [`OrkvNativeCluster`].
pub struct ClusterWriteCoalescer {
    queue: Mutex<CoalesceQueue>,
    inflight: AtomicUsize,
    last_wave_len: AtomicUsize,
    waves_total: AtomicU64,
    batches_merged: AtomicU64,
}

impl Default for ClusterWriteCoalescer {
    fn default() -> Self {
        Self {
            queue: Mutex::new(CoalesceQueue::default()),
            inflight: AtomicUsize::new(0),
            last_wave_len: AtomicUsize::new(1),
            waves_total: AtomicU64::new(0),
            batches_merged: AtomicU64::new(0),
        }
    }
}

/// Snapshot of coalescer wave telemetry `(waves_total, batches_merged)`.
pub fn coalescer_stats(c: &OrkvNativeCluster) -> (u64, u64) {
    (
        c.coalescer.waves_total.load(Ordering::Relaxed),
        c.coalescer.batches_merged.load(Ordering::Relaxed),
    )
}

fn resolve_hint(c: &OrkvNativeCluster, mode: &EngineMode, key: Option<&[u8]>) -> RegionHint {
    if !matches!(mode, EngineMode::Clustered { .. }) {
        return None;
    }
    key.and_then(|k| router_route_key_arc(&c.router, k))
        .or_else(|| orkv_cluster::router_get_region_arc(&c.router, DEFAULT_REGION_ID))
        .map(|m| (m.region_id, m.epoch))
}

fn execute_one_dispatch(
    c: &OrkvNativeCluster,
    mode: &EngineMode,
    batch: LsmWriteBatch,
    hint: RegionHint,
    routing_key: Option<&[u8]>,
) -> PortResult<(u64, ReplicateOutcome)> {
    match dispatch_write_batch(mode, &c.lsm, batch, hint, routing_key, Some(&c.dispatch_metrics)) {
        Ok(res) => Ok(res),
        Err(OrkvError::StaleEpoch { expected, leader_hint, .. }) => {
            lease_revoke_term(&c.lease, expected);
            *c.role.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
                OrkvNodeRole::Follower;
            Err(PortError::EpochStale {
                current_epoch: expected,
                leader_hint: leader_hint.or_else(|| primary_leader_hint(c)),
            })
        }
        Err(e) => Err(map_cluster_err(e)),
    }
}

fn flush_wave_items(c: &OrkvNativeCluster, mode: &EngineMode, wave: Vec<PendingWrite>) {
    if wave.len() == 1 {
        if let Some(item) = wave.into_iter().next() {
            let res = execute_one_dispatch(c, mode, item.batch, item.hint, item.routing_key.as_deref());
            item.reply.complete(res);
        }
        return;
    }
    let first_hint = wave[0].hint;
    if wave.iter().all(|w| w.hint == first_hint) {
        let total_ops: usize = wave.iter().map(|w| w.batch.ops.len()).sum();
        let mut merged = new_write_batch();
        merged.ops.reserve(total_ops);
        let first_key = wave[0].routing_key.clone();
        let mut slots = Vec::with_capacity(wave.len());
        for item in wave {
            merged.ops.extend(item.batch.ops);
            slots.push(item.reply);
        }
        let res = execute_one_dispatch(c, mode, merged, first_hint, first_key.as_deref());
        for slot in slots {
            slot.complete(res.clone());
        }
        return;
    }
    let mut groups: RegionGroupMap = HashMap::with_capacity(4);
    for item in wave {
        let k = item.hint.map(|(rid, ep)| (rid, ep.term, ep.conf_ver));
        groups.entry(k).or_insert_with(|| (item.hint, Vec::new())).1.push(item);
    }
    for (_, (hint, items)) in groups {
        let total_ops: usize = items.iter().map(|w| w.batch.ops.len()).sum();
        let mut merged = new_write_batch();
        merged.ops.reserve(total_ops);
        let first_key = items[0].routing_key.clone();
        let mut slots = Vec::with_capacity(items.len());
        for item in items {
            merged.ops.extend(item.batch.ops);
            slots.push(item.reply);
        }
        let res = execute_one_dispatch(c, mode, merged, hint, first_key.as_deref());
        for slot in slots {
            slot.complete(res.clone());
        }
    }
}

struct InflightGuard<'a>(&'a AtomicUsize);
impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Execute one Single-WAL write batch with direct-baton 1-wave coalescing (`21-5`).
pub fn orkv_cluster_dispatch_write_coalesced(
    c: &OrkvNativeCluster,
    batch: LsmWriteBatch,
    routing_key: Option<&[u8]>,
) -> PortResult<(u64, ReplicateOutcome)> {
    if matches!(current_role(c), OrkvNodeRole::Follower | OrkvNodeRole::Learner) {
        let ep = orkv_cluster_current_epoch(c);
        return Err(PortError::EpochStale {
            current_epoch: ep.term,
            leader_hint: primary_leader_hint(c),
        });
    }
    let mode = Arc::clone(&c.engine_mode.read().unwrap_or_else(std::sync::PoisonError::into_inner));
    let hint = resolve_hint(c, &mode, routing_key);
    if !matches!(*mode, EngineMode::Clustered { .. }) {
        return execute_one_dispatch(c, &mode, batch, hint, routing_key);
    }

    let coal = &c.coalescer;
    let now_in = coal.inflight.fetch_add(1, Ordering::AcqRel) + 1;
    let _guard = InflightGuard(&coal.inflight);
    if now_in == 1 && coal.last_wave_len.load(Ordering::Acquire) <= 1 {
        let busy = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).has_leader;
        if !busy {
            return execute_one_dispatch(c, &mode, batch, hint, routing_key);
        }
    }

    let op_cnt = batch.ops.len();
    let slot = WaitCell::new();
    let is_leader = {
        let mut q = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        q.pending_ops += op_cnt;
        q.pending.push(PendingWrite {
            batch,
            hint,
            routing_key: routing_key.map(|k| k.to_vec()),
            reply: Arc::clone(&slot),
        });
        let target = coal
            .inflight
            .load(Ordering::Acquire)
            .max(coal.last_wave_len.load(Ordering::Acquire))
            .min(MAX_WAVE_BATCHES);
        let desired = if target >= 8 { (target * 7) / 8 } else { target };
        if q.pending.len() >= desired || q.pending_ops >= MAX_WAVE_OPS {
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

    // Leader: brief micro-window ONLY if peers are still arriving; zero sleep if wave already full.
    let target = coal
        .inflight
        .load(Ordering::Acquire)
        .max(coal.last_wave_len.load(Ordering::Acquire))
        .min(MAX_WAVE_BATCHES);
    let desired = if target >= 8 { (target * 7) / 8 } else { target };
    let mut wave = {
        let mut q = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if desired > 1 && q.pending.len() < desired && q.pending_ops < MAX_WAVE_OPS {
            q.leader_waiting = Some(thread::current());
            drop(q);
            let deadline = Instant::now() + Duration::from_micros(COALESCE_WAIT_US);
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                thread::park_timeout(rem);
                let q2 = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if q2.pending.len() >= desired || q2.pending_ops >= MAX_WAVE_OPS {
                    break;
                }
            }
            let mut q3 = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            q3.leader_waiting = None;
            q3.pending_ops = 0;
            std::mem::take(&mut q3.pending)
        } else {
            q.pending_ops = 0;
            std::mem::take(&mut q.pending)
        }
    };

    if !wave.is_empty() {
        let wlen = wave.len();
        coal.waves_total.fetch_add(1, Ordering::Relaxed);
        coal.batches_merged.fetch_add(wlen as u64, Ordering::Relaxed);
        let cur_mode = Arc::clone(&c.engine_mode.read().unwrap_or_else(std::sync::PoisonError::into_inner));
        flush_wave_items(c, &cur_mode, std::mem::take(&mut wave));
        let cur_in = coal.inflight.load(Ordering::Acquire);
        coal.last_wave_len.store(
            if wlen >= 2 { wlen.max(cur_in).min(MAX_WAVE_BATCHES) } else { cur_in.max(1) },
            Ordering::Release,
        );
    }

    // Direct 1-to-1 baton handoff to next queued caller (zero thundering herd).
    {
        let mut q = coal.queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(next_leader) = q.pending.first() {
            next_leader.reply.promote_leader();
        } else {
            q.has_leader = false;
        }
    }
    slot.take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use orkv_core::{SyncPolicy, CF_KV};
    use orkv_lsm::{batch_put, open_lsm, LsmOptions};
    use crate::cluster_port::orkv_cluster::{open_orkv_native_cluster, orkv_cluster_close};
    use crate::cluster_port::orkv_cluster_ops::orkv_cluster_read_local;
    use crate::cluster_port::types::{OrkvClusterConfig, OrkvPeerSpec, ReadPreference, ReplMode};

    fn fp() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn coalesced_32_concurrent_writers_merge_waves_with_rpo_zero() {
        let dir = std::env::temp_dir().join(format!("rdb-coal-21-5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (p1, p2) = (fp(), fp());
        let peers = vec![
            OrkvPeerSpec { node_id: 1, repl_addr: format!("127.0.0.1:{p1}"), client_addr: format!("127.0.0.1:{p1}"), is_learner: false },
            OrkvPeerSpec { node_id: 2, repl_addr: format!("127.0.0.1:{p2}"), client_addr: format!("127.0.0.1:{p2}"), is_learner: false },
        ];
        let lsm2 = Arc::new(open_lsm(&dir.join("n2"), LsmOptions { sync_policy: SyncPolicy::NoSync, ..Default::default() }).unwrap());
        let f = open_orkv_native_cluster(lsm2, OrkvClusterConfig {
            node_id: 2, repl_bind: format!("127.0.0.1:{p2}"), advertise_addr: format!("127.0.0.1:{p2}"),
            repl_mode: ReplMode::SemiSyncQuorumMem, region_peers: peers.clone(), initial_leader_id: Some(1), ..Default::default()
        }, None).unwrap();
        let lsm1 = Arc::new(open_lsm(&dir.join("n1"), LsmOptions::default()).unwrap());
        let c = open_orkv_native_cluster(lsm1, OrkvClusterConfig {
            node_id: 1, repl_bind: format!("127.0.0.1:{p1}"), advertise_addr: format!("127.0.0.1:{p1}"),
            repl_mode: ReplMode::SemiSyncQuorumMem, region_peers: peers, initial_leader_id: Some(1), ..Default::default()
        }, None).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(32));
        let mut hs = Vec::new();
        for tid in 0..32usize {
            let (cl, b) = (Arc::clone(&c), Arc::clone(&barrier));
            hs.push(std::thread::spawn(move || {
                b.wait();
                for j in 0..4usize {
                    let k = format!("kv/c_{tid:02}_{j}").into_bytes();
                    let mut wb = new_write_batch();
                    batch_put(&mut wb, CF_KV, k.clone(), Bytes::from(format!("v_{tid:02}_{j}")));
                    orkv_cluster_dispatch_write_coalesced(&cl, wb, Some(&k)).unwrap();
                }
            }));
        }
        for h in hs { h.join().unwrap(); }
        let (waves, merged) = coalescer_stats(&c);
        assert!(merged > waves, "expected wave coalescing: waves={waves} merged={merged}");
        for tid in 0..32usize {
            for j in 0..4usize {
                let k = format!("kv/c_{tid:02}_{j}").into_bytes();
                let got = orkv_cluster_read_local(&c, CF_KV, &k, ReadPreference::Leader).unwrap().expect("present");
                assert_eq!(got.as_slice(), format!("v_{tid:02}_{j}").as_bytes());
            }
        }
        orkv_cluster_close(&c);
        orkv_cluster_close(&f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
