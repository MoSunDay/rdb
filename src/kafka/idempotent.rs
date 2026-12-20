//! Idempotent producer state & `InitProducerId(22)` (v0-v1 classic) (04-3).
//!
//! Persists monotonic `producer_id` allocation and per-(topic, partition, pid)
//! sequence deduplication windows in `StoragePort` `CF_MQ_META`.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::kafka::errors;
use crate::kafka::frame::{put_i16, put_i32, put_i64, Reader};
use crate::state::{self, Shared};
use crate::storage_port::multimodel::{mq_meta_delete, mq_meta_get, mq_meta_put, mq_meta_scan};
use crate::storage_port::StoragePort;

const PID_SEQ_NS: &str = "kafka_pid_seq";
const PID_SEQ_KEY: &[u8] = b"next_pid";
const TX_PID_NS: &str = "kafka_tx_pid";
const PID_STATE_NS: &str = "kafka_pid_state";
const MAX_RECENT_BATCHES: usize = 5;

static PID_ALLOC_LOCK: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct TxProducerRecord {
    producer_id: i64,
    epoch: i16,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct BatchWindowEntry {
    base_seq: i32,
    last_seq: i32,
    base_offset: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct ProducerPartitionState {
    epoch: i16,
    last_seq: i32,
    recent: Vec<BatchWindowEntry>,
}

fn state_key(topic: &str, partition: i32, pid: i64) -> Vec<u8> {
    format!("{topic}\0{partition}\0{pid}").into_bytes()
}

/// Allocate the next strictly monotonic `producer_id >= 1` persisted in `CF_MQ_META`.
pub fn allocate_producer_id(port: &StoragePort) -> Result<i64, String> {
    let _guard = PID_ALLOC_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cur = mq_meta_get(port, PID_SEQ_NS, PID_SEQ_KEY)
        .map_err(|e| e.to_string())?
        .and_then(|raw| raw.try_into().ok().map(i64::from_be_bytes))
        .unwrap_or(0);
    let next = cur.saturating_add(1).max(1);
    mq_meta_put(port, PID_SEQ_NS, PID_SEQ_KEY, &next.to_be_bytes()).map_err(|e| e.to_string())?;
    Ok(next)
}

/// Handle `InitProducerId(22)` v0-v1 (classic framing).
pub fn handle_init_producer_id(
    body: &mut Reader<'_>,
    _version: i16,
    shared: &Shared,
) -> Result<Vec<u8>, String> {
    let bad = || "malformed initproducerid request".to_string();
    let tx_id = body.nullable_string().ok_or_else(bad)?;
    let tx_timeout_ms = body.i32().ok_or_else(bad)?;
    let port = state::storage_port(shared);
    let (code, pid, epoch) = match tx_id.as_deref() {
        None => match allocate_producer_id(&port) {
            Ok(id) => (errors::NONE, id, 0i16),
            Err(_) => (errors::UNKNOWN_SERVER_ERROR, -1, -1),
        },
        Some("") => (errors::INVALID_REQUEST, -1, -1),
        Some(tx) => {
            if tx_timeout_ms <= 0 {
                (errors::INVALID_TRANSACTION_TIMEOUT, -1, -1)
            } else {
                init_transactional_pid(&port, tx)
            }
        }
    };
    let mut out = Vec::with_capacity(16);
    put_i32(&mut out, 0); // throttle_time_ms (v0+)
    put_i16(&mut out, code);
    put_i64(&mut out, pid);
    put_i16(&mut out, epoch);
    Ok(out)
}

fn init_transactional_pid(port: &StoragePort, tx_id: &str) -> (i16, i64, i16) {
    let existing = mq_meta_get(port, TX_PID_NS, tx_id.as_bytes())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice::<TxProducerRecord>(&raw).ok());
    let rec = match existing {
        Some(mut prev) => {
            prev.epoch = prev.epoch.saturating_add(1);
            prev
        }
        None => match allocate_producer_id(port) {
            Ok(id) => TxProducerRecord {
                producer_id: id,
                epoch: 0,
            },
            Err(_) => return (errors::UNKNOWN_SERVER_ERROR, -1, -1),
        },
    };
    let Ok(bytes) = serde_json::to_vec(&rec) else {
        return (errors::UNKNOWN_SERVER_ERROR, -1, -1);
    };
    if mq_meta_put(port, TX_PID_NS, tx_id.as_bytes(), &bytes).is_err() {
        return (errors::UNKNOWN_SERVER_ERROR, -1, -1);
    }
    (errors::NONE, rec.producer_id, rec.epoch)
}

/// Check idempotent sequence monotonicity before appending a batch.
///
/// - `Ok(None)`: non-idempotent (`pid < 0`) OR valid next sequence -> append!
/// - `Ok(Some(base_offset))`: duplicate retry -> return `base_offset` without re-appending.
/// - `Err(code)`: `INVALID_PRODUCER_EPOCH(47)` or `OUT_OF_ORDER_SEQUENCE_NUMBER(45)`.
pub fn check_idempotent_batch(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    producer_id: i64,
    producer_epoch: i16,
    base_sequence: i32,
    record_count: usize,
) -> Result<Option<i64>, i16> {
    if producer_id < 0 || producer_epoch < 0 || base_sequence < 0 || record_count == 0 {
        return Ok(None);
    }
    let key = state_key(topic, partition, producer_id);
    let stored = mq_meta_get(port, PID_STATE_NS, &key)
        .map_err(|_| errors::UNKNOWN_SERVER_ERROR)?
        .and_then(|raw| serde_json::from_slice::<ProducerPartitionState>(&raw).ok());
    let last_seq = base_sequence.wrapping_add((record_count as i32).saturating_sub(1));
    match stored {
        None => {
            if base_sequence != 0 {
                return Err(errors::OUT_OF_ORDER_SEQUENCE_NUMBER);
            }
            Ok(None)
        }
        Some(st) => {
            if producer_epoch < st.epoch {
                return Err(errors::INVALID_PRODUCER_EPOCH);
            }
            if producer_epoch > st.epoch {
                if base_sequence != 0 {
                    return Err(errors::OUT_OF_ORDER_SEQUENCE_NUMBER);
                }
                return Ok(None);
            }
            if let Some(hit) = st
                .recent
                .iter()
                .find(|e| e.base_seq == base_sequence && e.last_seq == last_seq)
            {
                return Ok(Some(hit.base_offset));
            }
            let expected = st.last_seq.wrapping_add(1);
            if base_sequence == expected {
                return Ok(None);
            }
            if base_sequence <= st.last_seq {
                if let Some(hit) = st.recent.iter().find(|e| e.base_seq == base_sequence) {
                    return Ok(Some(hit.base_offset));
                }
                return Err(errors::DUPLICATE_SEQUENCE_NUMBER);
            }
            Err(errors::OUT_OF_ORDER_SEQUENCE_NUMBER)
        }
    }
}

/// Record a newly committed idempotent batch into the per-partition dedup window.
#[allow(clippy::too_many_arguments)]
pub fn record_idempotent_batch(
    port: &StoragePort,
    topic: &str,
    partition: i32,
    producer_id: i64,
    producer_epoch: i16,
    base_sequence: i32,
    record_count: usize,
    base_offset: i64,
) -> Result<(), String> {
    if producer_id < 0 || producer_epoch < 0 || base_sequence < 0 || record_count == 0 {
        return Ok(());
    }
    let key = state_key(topic, partition, producer_id);
    let mut st = mq_meta_get(port, PID_STATE_NS, &key)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice::<ProducerPartitionState>(&raw).ok())
        .unwrap_or_default();
    if producer_epoch > st.epoch {
        st.recent.clear();
    }
    let last_seq = base_sequence.wrapping_add((record_count as i32).saturating_sub(1));
    st.epoch = producer_epoch;
    st.last_seq = last_seq;
    st.recent.push(BatchWindowEntry {
        base_seq: base_sequence,
        last_seq,
        base_offset,
    });
    if st.recent.len() > MAX_RECENT_BATCHES {
        let excess = st.recent.len() - MAX_RECENT_BATCHES;
        st.recent.drain(0..excess);
    }
    let raw = serde_json::to_vec(&st).map_err(|e| e.to_string())?;
    mq_meta_put(port, PID_STATE_NS, &key, &raw).map_err(|e| e.to_string())
}

/// Remove per-partition producer states for a deleted topic.
pub fn cleanup_topic(port: &StoragePort, topic: &str) {
    let prefix = format!("{topic}\0");
    if let Ok(rows) = mq_meta_scan(port, PID_STATE_NS) {
        for (k, _) in rows {
            if k.starts_with(prefix.as_bytes()) {
                let _ = mq_meta_delete(port, PID_STATE_NS, &k);
            }
        }
    }
}

/// Wipe all persisted producer IDs and sequence windows (`FLUSHDB`).
pub fn clear_all(port: &StoragePort) {
    for ns in [PID_SEQ_NS, TX_PID_NS, PID_STATE_NS] {
        if let Ok(rows) = mq_meta_scan(port, ns) {
            for (k, _) in rows {
                let _ = mq_meta_delete(port, ns, &k);
            }
        }
    }
}
