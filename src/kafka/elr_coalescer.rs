//! Single-Leader persistent hrtimer `LogPort` ELR committer for Kafka `KBLK` Produce (`17-3`).
//! Coalesces concurrent connections into ONE zero-copy `log_append_bytes_batch` call
//! (`fdatasync` `RPO=0`, zero packed memcpy, zero LSM MemTable/SST compaction).

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dashmap::DashMap;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::oneshot;

use crate::ds::wait;
use crate::kafka::batch_codec::{self, FastKblkBatch, HotBatch};
use crate::kafka::{errors, fast_path, idempotent, log_adapter};
use crate::lite::{model, stat_bump};
use crate::monitor;
use crate::state::{self, Shared};
use crate::store::Store;

/// Dedicated `LogPort` topic prefix for contiguous Kafka `KBLK` blocks.
pub fn kblk_log_topic(topic: &str) -> String {
    format!("kblk:{topic}")
}

/// One pre-validated `KBLK` produce request queued for wave coalescing.
pub struct KblkJob {
    pub topic: String,
    pub partition: i32,
    pub prefix: Vec<u8>,
    pub parent: Vec<u8>,
    pub stream: Vec<u8>,
    pub mkey: Vec<u8>,
    pub fire_and_forget: bool,
    pub pre_now: u64,
    pub fast: FastKblkBatch,
    pub reply: Option<oneshot::Sender<Result<i64, i16>>>,
}

struct KblkQueueState {
    jobs: Vec<KblkJob>,
    last_wave_end: Option<Instant>,
    recent_wave: usize,
    worker_alive: bool,
}

struct KblkHub {
    state: Mutex<KblkQueueState>,
    cv: Condvar,
}

type ReplyItem = (Option<oneshot::Sender<Result<i64, i16>>>, Result<i64, i16>);

fn kblk_hubs() -> &'static DashMap<usize, Arc<KblkHub>> {
    static HUBS: OnceLock<DashMap<usize, Arc<KblkHub>>> = OnceLock::new();
    HUBS.get_or_init(DashMap::new)
}

#[inline]
pub fn can_merge_kblk_wave(shared: &Shared) -> bool {
    if !matches!(Handle::current().runtime_flavor(), RuntimeFlavor::MultiThread) {
        return false;
    }
    #[cfg(feature = "backend-orkv")]
    {
        #[allow(irrefutable_let_patterns)]
        if let Store::Orkv(orkv) = &*shared.store {
            return crate::store::orkv_store::supports_elr(orkv);
        }
    }
    let _ = shared;
    false
}

/// Submit a pre-validated `KBLK` produce into the single-Leader `LogPort` wave committer (`RPO=0`).
pub async fn commit_kblk_wave(shared: &Arc<Shared>, mut job: KblkJob) -> Result<i64, i16> {
    let key = (&*shared.store as *const Store) as usize;
    let hub = Arc::clone(
        kblk_hubs()
            .entry(key)
            .or_insert_with(|| {
                Arc::new(KblkHub {
                    state: Mutex::new(KblkQueueState {
                        jobs: Vec::with_capacity(16),
                        last_wave_end: None,
                        recent_wave: 1,
                        worker_alive: false,
                    }),
                    cv: Condvar::new(),
                })
            })
            .value(),
    );
    let (tx, rx) = oneshot::channel();
    job.reply = Some(tx);
    let fire_and_forget = job.fire_and_forget;
    let need_spawn = {
        let mut st = hub.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.jobs.push(job);
        let spawn = !st.worker_alive;
        if spawn {
            st.worker_alive = true;
        }
        hub.cv.notify_one();
        spawn
    };
    if need_spawn {
        let hub_c = Arc::clone(&hub);
        let weak_shared = Arc::downgrade(shared);
        let _ = thread::Builder::new()
            .name("kafka-kblk-leader".into())
            .spawn(move || run_kblk_leader_loop(key, hub_c, weak_shared));
    }
    let res = rx.await.unwrap_or(Err(errors::UNKNOWN_SERVER_ERROR));
    if fire_and_forget && res.is_err() { Ok(0) } else { res }
}

fn run_kblk_leader_loop(key: usize, hub: Arc<KblkHub>, weak_shared: Weak<Shared>) {
    const COALESCE_MAX: Duration = Duration::from_micros(220);
    const IDLE_GAP: Duration = Duration::from_micros(45);
    const IDLE_EXIT: Duration = Duration::from_secs(2);
    const IDLE_DECAY: Duration = Duration::from_millis(20);
    let mut wave_seq: u64 = 0;
    loop {
        let wave = {
            let mut st = hub.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.jobs.is_empty() {
                let (g, res) = hub
                    .cv
                    .wait_timeout(st, IDLE_EXIT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st = g;
                if st.jobs.is_empty() && (res.timed_out() || weak_shared.strong_count() == 0) {
                    st.worker_alive = false;
                    drop(st);
                    if weak_shared.strong_count() == 0 {
                        kblk_hubs().remove(&key);
                    }
                    return;
                }
                if st.jobs.is_empty() {
                    continue;
                }
            }
            if !st.last_wave_end.is_some_and(|t| t.elapsed() < IDLE_DECAY) {
                st.recent_wave = 1;
            }
            wave_seq = wave_seq.wrapping_add(1);
            if st.jobs.len() >= 2 || st.recent_wave >= 2 {
                let probe = wave_seq.is_multiple_of(32);
                let target = if probe { 64 } else { st.recent_wave.clamp(2, 64) };
                let hard_deadline = Instant::now() + COALESCE_MAX;
                let mut seen = st.jobs.len();
                while st.jobs.len() < target {
                    let Some(hard_rem) = hard_deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let wait_for = if st.jobs.len() >= st.recent_wave {
                        hard_rem.min(IDLE_GAP)
                    } else {
                        hard_rem
                    };
                    let (g, res) = hub
                        .cv
                        .wait_timeout(st, wait_for)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = g;
                    if st.jobs.len() >= target {
                        break;
                    }
                    if res.timed_out() && st.jobs.len() == seen && st.jobs.len() >= st.recent_wave {
                        break;
                    }
                    seen = st.jobs.len();
                }
            }
            let w = std::mem::take(&mut st.jobs);
            st.recent_wave = st.recent_wave.max(w.len());
            w
        };
        let Some(shared) = weak_shared.upgrade() else {
            for j in wave {
                if let Some(tx) = j.reply {
                    let _ = tx.send(Err(errors::UNKNOWN_SERVER_ERROR));
                }
            }
            hub.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).worker_alive = false;
            kblk_hubs().remove(&key);
            return;
        };
        let replies = execute_logport_kblk_wave(&shared, wave);
        drop(shared);
        hub.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).last_wave_end =
            Some(Instant::now());
        for (tx, res) in replies {
            if let Some(tx) = tx {
                let _ = tx.send(res);
            }
        }
    }
}

fn execute_logport_kblk_wave(shared: &Shared, mut wave: Vec<KblkJob>) -> Vec<ReplyItem> {
    let port = state::storage_port(shared);
    let mut results: Vec<Option<Result<i64, i16>>> = vec![None; wave.len()];
    let mut grouped: BTreeMap<(String, i32), Vec<usize>> = BTreeMap::new();
    for (idx, job) in wave.iter().enumerate() {
        grouped.entry((job.topic.clone(), job.partition)).or_default().push(idx);
    }

    let mut total_msgs: u64 = 0;
    for ((topic, partition), idxs) in grouped {
        let first_idx = idxs[0];
        let prefix = wave[first_idx].prefix.clone();
        let parent = wave[first_idx].parent.clone();
        let stream = wave[first_idx].stream.clone();
        let mkey = wave[first_idx].mkey.clone();

        let cur_len = match fast_path::ensure_kblk_state(&shared.store, &port, &topic, partition, || {
            model::read_meta_published(&shared.store, &prefix, &stream, Some(shared.lite.as_ref()))
                .ok()
                .and_then(model::MetaRead::live)
                .map_or(0, |m| m.len)
        }) {
            Ok(len) => len,
            Err(_) => {
                for i in idxs {
                    results[i] = Some(Err(errors::UNKNOWN_SERVER_ERROR));
                }
                continue;
            }
        };
        let (lwm, _) = log_adapter::effective_bounds_cached(&shared.store, &port, &topic, partition, cur_len);

        let mut items: Vec<(i64, Bytes, Bytes)> = Vec::with_capacity(idxs.len());
        let mut metas: Vec<(usize, u64, u64, i64, Bytes)> = Vec::with_capacity(idxs.len());
        let mut cursor_ord = cur_len;
        let mut wave_recs: u64 = 0;

        for &idx in &idxs {
            let job = &mut wave[idx];
            match idempotent::check_idempotent_batch(
                &port, &topic, partition, job.fast.producer_id,
                job.fast.producer_epoch, job.fast.base_sequence, job.fast.count,
            ) {
                Ok(Some(dup_base)) => { results[idx] = Some(Ok(dup_base)); continue; }
                Err(code) => { results[idx] = Some(Err(code)); continue; }
                Ok(None) => {}
            }
            let base_ord = cursor_ord;
            let base_off = lwm.saturating_add(base_ord) as i64;
            let cnt = job.fast.count as u64;
            let sealed = batch_codec::seal_hot_batch_template(
                std::mem::take(&mut job.fast.wire_buf),
                base_off,
                job.pre_now as i64,
                job.pre_now as i64,
                job.pre_now as i64,
            );
            let mut key_buf = [0u8; 12];
            key_buf[0..8].copy_from_slice(&base_ord.to_be_bytes());
            key_buf[8..12].copy_from_slice(&(cnt as u32).to_be_bytes());
            items.push((job.pre_now as i64, Bytes::copy_from_slice(&key_buf), sealed.clone()));
            metas.push((idx, base_ord, cnt, base_off, sealed));
            cursor_ord += cnt;
            wave_recs += cnt;
        }
        if items.is_empty() {
            continue;
        }
        let ktopic = kblk_log_topic(&topic);
        let part_u32 = partition.max(0) as u32;
        #[cfg(feature = "backend-orkv")]
        let append_res = {
            #[allow(irrefutable_let_patterns)]
            if let crate::storage_port::StoragePort::Orkv(h) = &port {
                crate::storage_port::orkv_multimodel::log_append_bytes_batch(h, &ktopic, part_u32, &items)
            } else {
                Err(crate::storage_port::types::PortError::Io("non-orkv".into()))
            }
        };
        #[cfg(not(feature = "backend-orkv"))]
        let append_res: Result<u64, ()> = Err(());

        let base_log_off = match append_res {
            Ok(off) => off,
            Err(_) => {
                for (idx, _, _, _, _) in metas {
                    results[idx] = Some(Err(errors::UNKNOWN_SERVER_ERROR));
                }
                continue;
            }
        };

        let n_written = metas.len() as u64;
        let mut hot_batches = Vec::with_capacity(metas.len());
        for (idx, base_ord, cnt, base_off, sealed) in metas {
            let job = &wave[idx];
            let _ = idempotent::record_idempotent_batch(
                &port, &topic, partition, job.fast.producer_id,
                job.fast.producer_epoch, job.fast.base_sequence, job.fast.count, base_off,
            );
            hot_batches.push(HotBatch { base_ord, count: cnt, codec_id: 0, encoded: sealed });
            results[idx] = Some(Ok(base_off));
        }
        let new_high = lwm.saturating_add(cursor_ord);
        let _ = log_adapter::record_produce_meta_fast(&shared.store, &port, &topic, partition, new_high, 0);
        fast_path::on_produce_kblk_log(
            &shared.store,
            &topic,
            partition,
            cur_len,
            cursor_ord,
            new_high,
            base_log_off.saturating_add(n_written),
            hot_batches,
        );
        total_msgs += wave_recs;
        wait::notify(&shared.wait_hub, &mkey);
        wait::notify(&shared.wait_hub, &model::meta_key(&prefix, &parent));
    }

    if total_msgs > 0 {
        stat_bump(&shared.lite.stats.messages, total_msgs);
        monitor::observe_lite_message(&shared.monitor, "add", total_msgs);
    }
    wave.into_iter()
        .zip(results)
        .map(|(j, r)| (j.reply, r.unwrap_or(Err(errors::UNKNOWN_SERVER_ERROR))))
        .collect()
}

/// Direct Stage-B wait helper for the legacy non-KBLK path.
#[cfg(feature = "backend-orkv")]
pub async fn await_kafka_elr(
    store: Arc<Store>,
    staged: orkv_lsm::write::StagedWrite,
    fire_and_forget: bool,
) -> bool {
    let handle = tokio::task::spawn_blocking(move || {
        #[allow(irrefutable_let_patterns)]
        if let Store::Orkv(orkv) = &*store {
            crate::store::orkv_store::wait_staged_durable(orkv, staged).is_ok()
        } else {
            true
        }
    });
    if fire_and_forget { true } else { handle.await.unwrap_or(false) }
}

/// Cluster-mode hook (`22-4`): route a partition Produce straight to 3-replica Extent Store (`RPO=0`)
/// when registered in `KafkaExtentRegistry`, keeping standalone `LogPort` ELR path untouched.
pub async fn try_produce_extent_partition(
    registry: &crate::kafka::extent_log::KafkaExtentRegistry,
    topic: &str,
    partition: u32,
    raw_batch: &[u8],
) -> Option<Result<crate::kafka::extent_log::KafkaExtentProduceResult, (i16, String)>> {
    let part = registry.get(topic, partition)?;
    Some(crate::kafka::extent_log::kafka_extent_produce(&part, raw_batch).await)
}
