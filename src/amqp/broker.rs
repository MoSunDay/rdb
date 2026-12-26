//! AMQP 0-9-1 broker runtime state, channel lifecycle, and topology
//! orchestration (`04-4` & `10-5` T19: fine-grained per-`(vhost, queue)` locks
//! via `DashMap<(String, String), Arc<Mutex<QueueBucket>>>` and `RwLock<RoutingState>`).
//!
//! Strict deadlock-free lock hierarchy:
//! 1. `routing: RwLock<RoutingState>` — acquired standalone, NEVER held across queue/channel locks.
//! 2. `QueueBucket` (`Mutex`) — acquired for one `(vhost, queue)` at a time.
//! 3. `ChannelRuntime` (`Mutex`) — leaf lock, NEVER acquires `routing` or `QueueBucket`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use tokio::sync::mpsc::UnboundedSender;

use super::broker_deliver::requeue_items;
use super::broker_store::{self, StoredMessage};
use super::codec::BasicProperties;
use super::fast_store::AmqpFastStore;
use super::routing::{self, RoutingState};
use crate::storage_port::StoragePort;

/// Active consumer subscription bound to one channel & TCP outbound sink.
#[derive(Clone)]
pub struct ConsumerSub {
    pub conn_id: u64,
    pub channel: u16,
    pub consumer_tag: String,
    pub no_ack: bool,
    pub frame_max: u32,
    pub tx: UnboundedSender<Vec<u8>>,
}

/// One delivered-but-unacknowledged message owned by a channel.
#[derive(Clone, Debug)]
pub struct UnackedItem {
    pub vhost: String,
    pub queue: String,
    pub msg: StoredMessage,
}

/// Publish request payload (used both directly and in `Tx` staging).
#[derive(Clone, Debug)]
pub struct PublishInput {
    pub exchange: String,
    pub routing_key: String,
    pub mandatory: bool,
    pub props: BasicProperties,
    pub body: Vec<u8>,
}

/// Staged `Tx` settlement action.
#[derive(Clone, Debug)]
pub enum SettleOp {
    Ack {
        tag: u64,
        multiple: bool,
    },
    Nack {
        tag: u64,
        multiple: bool,
        requeue: bool,
    },
}

/// Per-channel runtime state (QoS, confirms, tx, delivery tags, unacked map).
#[derive(Clone, Debug)]
pub struct ChannelRuntime {
    pub vhost: String,
    pub frame_max: u32,
    pub prefetch_count: u16,
    pub prefetch_global: bool,
    pub flow_active: bool,
    pub confirm_mode: bool,
    pub confirm_seq: u64,
    pub tx_mode: bool,
    pub next_delivery_tag: u64,
    pub unacked: BTreeMap<u64, UnackedItem>,
    pub tx_publishes: Vec<PublishInput>,
    pub tx_settles: Vec<SettleOp>,
}

/// Per-`(vhost, queue)` independently locked message queue & consumer registry.
#[derive(Default)]
pub struct QueueBucket {
    pub msgs: VecDeque<StoredMessage>,
    pub consumers: Vec<ConsumerSub>,
    pub rr_cursor: usize,
}

/// Shared sharded AMQP broker runtime (one per listener process).
pub struct AmqpRuntime {
    pub routing: RwLock<RoutingState>,
    pub queues: DashMap<(String, String), Arc<Mutex<QueueBucket>>>,
    pub channels: DashMap<(u64, u16), Arc<Mutex<ChannelRuntime>>>,
    pub tag_seq: AtomicU64,
    pub port: StoragePort,
    pub conn_seq: AtomicU64,
    pub fast_store: Arc<AmqpFastStore>,
}

impl Drop for AmqpRuntime {
    fn drop(&mut self) {
        self.fast_store.shutdown();
    }
}

static RUNTIME_SLOT: RwLock<Option<Weak<AmqpRuntime>>> = RwLock::new(None);

pub fn publish_runtime(rt: &Arc<AmqpRuntime>) {
    *RUNTIME_SLOT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(rt));
}

/// Get or create the per-queue lock bucket for `(vhost, queue)`.
pub(super) fn queue_bucket(rt: &AmqpRuntime, vhost: &str, queue: &str) -> Arc<Mutex<QueueBucket>> {
    let key = (vhost.to_string(), queue.to_string());
    if let Some(b) = rt.queues.get(&key) {
        return Arc::clone(b.value());
    }
    Arc::clone(
        rt.queues
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(QueueBucket::default())))
            .value(),
    )
}

/// Look up an existing per-queue lock bucket without creating one.
pub(super) fn get_queue_bucket(
    rt: &AmqpRuntime,
    vhost: &str,
    queue: &str,
) -> Option<Arc<Mutex<QueueBucket>>> {
    rt.queues
        .get(&(vhost.to_string(), queue.to_string()))
        .map(|e| Arc::clone(e.value()))
}

/// Reload durable AMQP topology and unacked persistent messages from `StoragePort`
/// into the active broker runtime (invoked on ORkv native cluster leader promotion).
pub fn reload_published_runtime() {
    let rt = RUNTIME_SLOT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    let Some(rt) = rt else { return };
    let routing = routing::load_persisted(&rt.port);
    let mut recovered = Vec::new();
    for ((vhost, qname), qmeta) in &routing.queues {
        let mut msgs = VecDeque::new();
        if qmeta.durable {
            for m in broker_store::recover_queue_messages(&rt.port, vhost, qname) {
                msgs.push_back(m);
            }
        }
        recovered.push(((vhost.clone(), qname.clone()), msgs));
    }
    rt.fast_store.flush_all_sync();
    rt.fast_store.clear_cursors();
    *rt.routing
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = routing;
    rt.queues.clear();
    for (k, msgs) in recovered {
        rt.queues.insert(
            k,
            Arc::new(Mutex::new(QueueBucket {
                msgs,
                consumers: Vec::new(),
                rr_cursor: 0,
            })),
        );
    }
}

/// Enforce `ClusterRuntimePort` write leadership fence for AMQP mutations (`06-2`).
pub fn enforce_amqp_write_fence(
    port: &StoragePort,
    routing_key: &[u8],
    class_id: u16,
    method_id: u16,
) -> Result<(), super::AmqpError> {
    #[cfg(feature = "backend-orkv")]
    if let StoragePort::Orkv(crate::storage_port::orkv_adapter::OrkvHandle::ViaStore(st)) = port {
        if let Some(cl) = crate::state::lookup_orkv_cluster(st) {
            let cp = crate::cluster_port::orkv_cluster_runtime(cl);
            if !crate::cluster_port::is_standalone(&cp) {
                match crate::cluster_port::check_write_fence(&cp, routing_key, None) {
                    crate::cluster_port::WriteFenceResult::Allowed { .. } => {}
                    crate::cluster_port::WriteFenceResult::NotLeader { leader_hint, .. }
                    | crate::cluster_port::WriteFenceResult::StaleEpoch { leader_hint, .. } => {
                        let hint = leader_hint.unwrap_or_default();
                        return Err(super::chan_err(
                            super::REPLY_PRECONDITION_FAILED,
                            format!("not leader (leader={hint})"),
                            class_id,
                            method_id,
                        ));
                    }
                }
            }
        }
    }
    let _ = (port, routing_key, class_id, method_id);
    Ok(())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Construct a broker runtime and recover durable exchanges, queues, bindings & messages.
pub fn new_runtime(port: StoragePort) -> Arc<AmqpRuntime> {
    build_runtime(port, false)
}

/// Construct a TCP-server broker runtime with async group-commit ELR & batched cursor flush.
pub fn new_runtime_server(port: StoragePort) -> Arc<AmqpRuntime> {
    build_runtime(port, true)
}

fn build_runtime(port: StoragePort, defer_cursor_flush: bool) -> Arc<AmqpRuntime> {
    let routing = routing::load_persisted(&port);
    let queues = DashMap::new();
    for ((vhost, qname), qmeta) in &routing.queues {
        let mut msgs = VecDeque::new();
        if qmeta.durable {
            for m in broker_store::recover_queue_messages(&port, vhost, qname) {
                msgs.push_back(m);
            }
        }
        queues.insert(
            (vhost.clone(), qname.clone()),
            Arc::new(Mutex::new(QueueBucket {
                msgs,
                consumers: Vec::new(),
                rr_cursor: 0,
            })),
        );
    }
    let fast_store = AmqpFastStore::new(defer_cursor_flush);
    let rt = Arc::new(AmqpRuntime {
        routing: RwLock::new(routing),
        queues,
        channels: DashMap::new(),
        tag_seq: AtomicU64::new(0),
        port,
        conn_seq: AtomicU64::new(1),
        fast_store: Arc::clone(&fast_store),
    });
    fast_store.start_worker(Arc::downgrade(&rt));
    rt
}

pub fn clear_all_state(port: &StoragePort) {
    broker_store::clear_all_cursors(port);
    if let Some(rt) = RUNTIME_SLOT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade)
    {
        rt.fast_store.flush_all_sync();
        rt.fast_store.clear_cursors();
        {
            let mut r = rt
                .routing
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *r = RoutingState::default();
            routing::ensure_vhost_defaults(&mut r, "/");
        }
        rt.queues.clear();
        let ch_arcs: Vec<Arc<Mutex<ChannelRuntime>>> =
            rt.channels.iter().map(|e| Arc::clone(e.value())).collect();
        for ch_arc in ch_arcs {
            let mut ch = ch_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ch.unacked.clear();
            ch.tx_publishes.clear();
            ch.tx_settles.clear();
        }
    }
}

pub fn next_conn_id(rt: &AmqpRuntime) -> u64 {
    rt.conn_seq.fetch_add(1, Ordering::Relaxed)
}

pub fn open_channel(rt: &AmqpRuntime, conn_id: u64, channel: u16, vhost: &str, frame_max: u32) {
    {
        let mut r = rt
            .routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        routing::ensure_vhost_defaults(&mut r, vhost);
    }
    rt.channels.insert(
        (conn_id, channel),
        Arc::new(Mutex::new(ChannelRuntime {
            vhost: vhost.to_string(),
            frame_max,
            prefetch_count: 0,
            prefetch_global: false,
            flow_active: true,
            confirm_mode: false,
            confirm_seq: 0,
            tx_mode: false,
            next_delivery_tag: 1,
            unacked: BTreeMap::new(),
            tx_publishes: Vec::new(),
            tx_settles: Vec::new(),
        })),
    );
}

pub fn close_channel(rt: &AmqpRuntime, conn_id: u64, channel: u16) {
    rt.fast_store.flush_all_sync();
    let q_arcs: Vec<Arc<Mutex<QueueBucket>>> =
        rt.queues.iter().map(|e| Arc::clone(e.value())).collect();
    for q_arc in q_arcs {
        let mut qb = q_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        qb.consumers
            .retain(|c| !(c.conn_id == conn_id && c.channel == channel));
    }
    if let Some((_, ch_arc)) = rt.channels.remove(&(conn_id, channel)) {
        let items: Vec<UnackedItem> = {
            let mut ch = ch_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut ch.unacked).into_values().collect()
        };
        requeue_items(rt, items);
    }
}

/// Clean up all channels, consumers, unacked messages, and exclusive queues on TCP drop.
pub fn cleanup_connection(rt: &AmqpRuntime, conn_id: u64) {
    rt.fast_store.flush_all_sync();
    let q_arcs: Vec<Arc<Mutex<QueueBucket>>> =
        rt.queues.iter().map(|e| Arc::clone(e.value())).collect();
    for q_arc in q_arcs {
        let mut qb = q_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        qb.consumers.retain(|c| c.conn_id != conn_id);
    }
    let ch_keys: Vec<(u64, u16)> = rt
        .channels
        .iter()
        .map(|e| *e.key())
        .filter(|(cid, _)| *cid == conn_id)
        .collect();
    let mut items = Vec::new();
    for k in ch_keys {
        if let Some((_, ch_arc)) = rt.channels.remove(&k) {
            let mut ch = ch_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items.extend(std::mem::take(&mut ch.unacked).into_values());
        }
    }
    requeue_items(rt, items);
    let owned_queues: Vec<(String, String)> = {
        let mut r = rt
            .routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owned: Vec<(String, String)> = r
            .queues
            .iter()
            .filter(|(_, q)| q.owner_conn == Some(conn_id))
            .map(|(k, _)| k.clone())
            .collect();
        for (vh, qn) in &owned {
            routing::remove_queue_meta(&mut r, &rt.port, vh, qn);
        }
        owned
    };
    for (vh, qn) in owned_queues {
        rt.queues.remove(&(vh.clone(), qn.clone()));
        broker_store::delete_queue_log(&rt.port, &vh, &qn);
    }
}

pub use super::broker_ops::*;
