//! AMQP 0-9-1 broker runtime state, channel lifecycle, and topology orchestration (04-4).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::UnboundedSender;

use super::broker_deliver::requeue_items;
use super::broker_store::{self, StoredMessage};
use super::codec::BasicProperties;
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

#[derive(Default)]
pub struct BrokerState {
    pub routing: RoutingState,
    pub queues: BTreeMap<(String, String), VecDeque<StoredMessage>>,
    pub consumers: BTreeMap<(String, String), Vec<ConsumerSub>>,
    pub rr_cursor: BTreeMap<(String, String), usize>,
    pub channels: BTreeMap<(u64, u16), ChannelRuntime>,
    pub tag_seq: u64,
}

/// Shared AMQP broker runtime (one per listener process).
pub struct AmqpRuntime {
    pub inner: Mutex<BrokerState>,
    pub port: StoragePort,
    pub conn_seq: AtomicU64,
}

static RUNTIME_SLOT: std::sync::RwLock<Option<Weak<AmqpRuntime>>> = std::sync::RwLock::new(None);

pub fn publish_runtime(rt: &Arc<AmqpRuntime>) {
    *RUNTIME_SLOT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(rt));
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
    let mut queues = BTreeMap::new();
    for ((vhost, qname), qmeta) in &routing.queues {
        let mut msgs = VecDeque::new();
        if qmeta.durable {
            for m in broker_store::recover_queue_messages(&rt.port, vhost, qname) {
                msgs.push_back(m);
            }
        }
        queues.insert((vhost.clone(), qname.clone()), msgs);
    }
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.routing = routing;
    st.queues = queues;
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
    let routing = routing::load_persisted(&port);
    let mut queues = BTreeMap::new();
    for ((vhost, qname), qmeta) in &routing.queues {
        let mut msgs = VecDeque::new();
        if qmeta.durable {
            for m in broker_store::recover_queue_messages(&port, vhost, qname) {
                msgs.push_back(m);
            }
        }
        queues.insert((vhost.clone(), qname.clone()), msgs);
    }
    Arc::new(AmqpRuntime {
        inner: Mutex::new(BrokerState {
            routing,
            queues,
            ..Default::default()
        }),
        port,
        conn_seq: AtomicU64::new(1),
    })
}

pub fn clear_all_state(port: &StoragePort) {
    broker_store::clear_all_cursors(port);
    if let Some(rt) = RUNTIME_SLOT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade)
    {
        let mut st = rt
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.routing = RoutingState::default();
        routing::ensure_vhost_defaults(&mut st.routing, "/");
        st.queues.clear();
        st.consumers.clear();
        st.rr_cursor.clear();
        for ch in st.channels.values_mut() {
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
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::ensure_vhost_defaults(&mut st.routing, vhost);
    st.channels.insert(
        (conn_id, channel),
        ChannelRuntime {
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
        },
    );
}

pub fn close_channel(rt: &AmqpRuntime, conn_id: u64, channel: u16) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for subs in st.consumers.values_mut() {
        subs.retain(|c| !(c.conn_id == conn_id && c.channel == channel));
    }
    if let Some(ch) = st.channels.remove(&(conn_id, channel)) {
        let items: Vec<UnackedItem> = ch.unacked.into_values().collect();
        requeue_items(&mut st, &rt.port, items);
    }
}

/// Clean up all channels, consumers, unacked messages, and exclusive queues on TCP drop.
pub fn cleanup_connection(rt: &AmqpRuntime, conn_id: u64) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for subs in st.consumers.values_mut() {
        subs.retain(|c| c.conn_id != conn_id);
    }
    let ch_keys: Vec<(u64, u16)> = st
        .channels
        .keys()
        .copied()
        .filter(|(cid, _)| *cid == conn_id)
        .collect();
    let mut items = Vec::new();
    for k in ch_keys {
        if let Some(ch) = st.channels.remove(&k) {
            items.extend(ch.unacked.into_values());
        }
    }
    requeue_items(&mut st, &rt.port, items);
    let owned_queues: Vec<(String, String)> = st
        .routing
        .queues
        .iter()
        .filter(|(_, q)| q.owner_conn == Some(conn_id))
        .map(|(k, _)| k.clone())
        .collect();
    for (vh, qn) in owned_queues {
        routing::remove_queue_meta(&mut st.routing, &rt.port, &vh, &qn);
        st.queues.remove(&(vh.clone(), qn.clone()));
        st.consumers.remove(&(vh.clone(), qn.clone()));
        broker_store::delete_queue_log(&rt.port, &vh, &qn);
    }
}

pub use super::broker_ops::*;
