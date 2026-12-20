//! AMQP 0-9-1 Exchange/Queue/Binding metadata types & `CF_MQ_META` persistence (04-4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::codec::{field_as_str, field_as_u64, FieldTable};
use super::{
    chan_err, AmqpError, REPLY_ACCESS_REFUSED, REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED,
};
use crate::storage_port::multimodel::{mq_meta_delete, mq_meta_put, mq_meta_scan};
use crate::storage_port::StoragePort;

const EX_NS: &str = "amqp_exchanges";
pub(super) const Q_NS: &str = "amqp_queues";
pub(super) const BIND_NS: &str = "amqp_bindings";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExchangeKind {
    Direct,
    Fanout,
    Topic,
    Headers,
}

pub fn parse_exchange_kind(s: &str) -> Option<ExchangeKind> {
    match s.to_ascii_lowercase().as_str() {
        "direct" => Some(ExchangeKind::Direct),
        "fanout" => Some(ExchangeKind::Fanout),
        "topic" => Some(ExchangeKind::Topic),
        "headers" => Some(ExchangeKind::Headers),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExchangeMeta {
    pub vhost: String,
    pub name: String,
    pub kind: ExchangeKind,
    pub durable: bool,
    pub auto_delete: bool,
    pub internal: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueMeta {
    pub vhost: String,
    pub name: String,
    pub durable: bool,
    pub exclusive: bool,
    pub auto_delete: bool,
    pub owner_conn: Option<u64>,
    pub dlx: Option<String>,
    pub dlrk: Option<String>,
    pub message_ttl_ms: Option<u64>,
    pub max_length: Option<usize>,
    pub arguments: FieldTable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BindingMeta {
    pub vhost: String,
    pub exchange: String,
    pub queue: String,
    pub routing_key: String,
    pub arguments: FieldTable,
}

#[derive(Default)]
pub struct RoutingState {
    pub exchanges: BTreeMap<(String, String), ExchangeMeta>,
    pub queues: BTreeMap<(String, String), QueueMeta>,
    pub bindings: Vec<BindingMeta>,
    pub gen_seq: u64,
}

fn ex_key(vhost: &str, name: &str) -> Vec<u8> {
    format!("{vhost}\0{name}").into_bytes()
}

pub(super) fn q_key(vhost: &str, name: &str) -> Vec<u8> {
    format!("{vhost}\0{name}").into_bytes()
}

pub(super) fn bind_key(b: &BindingMeta) -> Vec<u8> {
    let args_json = serde_json::to_string(&b.arguments).unwrap_or_default();
    format!(
        "{}\0{}\0{}\0{}\0{}",
        b.vhost, b.exchange, b.queue, b.routing_key, args_json
    )
    .into_bytes()
}

pub fn is_builtin_exchange(name: &str) -> bool {
    name.is_empty()
        || matches!(
            name,
            "amq.direct" | "amq.fanout" | "amq.topic" | "amq.headers" | "amq.match"
        )
}

/// Ensure all standard AMQP 0-9-1 pre-declared exchanges exist in `vhost`.
pub fn ensure_vhost_defaults(st: &mut RoutingState, vhost: &str) {
    let defaults = [
        ("", ExchangeKind::Direct),
        ("amq.direct", ExchangeKind::Direct),
        ("amq.fanout", ExchangeKind::Fanout),
        ("amq.topic", ExchangeKind::Topic),
        ("amq.headers", ExchangeKind::Headers),
        ("amq.match", ExchangeKind::Headers),
    ];
    for (name, kind) in defaults {
        st.exchanges
            .entry((vhost.to_string(), name.to_string()))
            .or_insert_with(|| ExchangeMeta {
                vhost: vhost.to_string(),
                name: name.to_string(),
                kind,
                durable: true,
                auto_delete: false,
                internal: false,
            });
    }
}

/// Reload durable exchanges, queues, and bindings from `CF_MQ_META`.
pub fn load_persisted(port: &StoragePort) -> RoutingState {
    let mut st = RoutingState::default();
    ensure_vhost_defaults(&mut st, "/");
    if let Ok(rows) = mq_meta_scan(port, EX_NS) {
        for (_, v) in rows {
            if let Ok(ex) = serde_json::from_slice::<ExchangeMeta>(&v) {
                ensure_vhost_defaults(&mut st, &ex.vhost);
                st.exchanges.insert((ex.vhost.clone(), ex.name.clone()), ex);
            }
        }
    }
    if let Ok(rows) = mq_meta_scan(port, Q_NS) {
        for (_, v) in rows {
            if let Ok(mut q) = serde_json::from_slice::<QueueMeta>(&v) {
                q.owner_conn = None;
                ensure_vhost_defaults(&mut st, &q.vhost);
                st.queues.insert((q.vhost.clone(), q.name.clone()), q);
            }
        }
    }
    if let Ok(rows) = mq_meta_scan(port, BIND_NS) {
        for (_, v) in rows {
            if let Ok(b) = serde_json::from_slice::<BindingMeta>(&v) {
                if !st.bindings.contains(&b) {
                    st.bindings.push(b);
                }
            }
        }
    }
    st
}

pub fn clear_all_meta(port: &StoragePort) {
    for ns in [EX_NS, Q_NS, BIND_NS] {
        if let Ok(rows) = mq_meta_scan(port, ns) {
            for (k, _) in rows {
                let _ = mq_meta_delete(port, ns, &k);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn declare_exchange(
    st: &mut RoutingState,
    port: &StoragePort,
    vhost: &str,
    name: &str,
    kind_str: &str,
    passive: bool,
    durable: bool,
    auto_delete: bool,
    internal: bool,
) -> Result<(), AmqpError> {
    ensure_vhost_defaults(st, vhost);
    let key = (vhost.to_string(), name.to_string());
    if passive {
        return if st.exchanges.contains_key(&key) {
            Ok(())
        } else {
            Err(chan_err(
                REPLY_NOT_FOUND,
                format!("no exchange '{name}' in vhost '{vhost}'"),
                40,
                10,
            ))
        };
    }
    let kind = parse_exchange_kind(kind_str).ok_or_else(|| {
        chan_err(
            REPLY_PRECONDITION_FAILED,
            format!("unknown exchange type '{kind_str}'"),
            40,
            10,
        )
    })?;
    if let Some(ex) = st.exchanges.get(&key) {
        if ex.kind != kind || ex.durable != durable || ex.auto_delete != auto_delete {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                format!("inequivalent arg for exchange '{name}'"),
                40,
                10,
            ));
        }
        return Ok(());
    }
    if name.starts_with("amq.") {
        return Err(chan_err(
            REPLY_ACCESS_REFUSED,
            "reserved amq.* exchange name",
            40,
            10,
        ));
    }
    let meta = ExchangeMeta {
        vhost: vhost.to_string(),
        name: name.to_string(),
        kind,
        durable,
        auto_delete,
        internal,
    };
    if durable {
        if let Ok(raw) = serde_json::to_vec(&meta) {
            let _ = mq_meta_put(port, EX_NS, &ex_key(vhost, name), &raw);
        }
    }
    st.exchanges.insert(key, meta);
    Ok(())
}

pub fn delete_exchange(
    st: &mut RoutingState,
    port: &StoragePort,
    vhost: &str,
    name: &str,
    if_unused: bool,
) -> Result<(), AmqpError> {
    if is_builtin_exchange(name) {
        return Err(chan_err(
            REPLY_ACCESS_REFUSED,
            "cannot delete built-in exchange",
            40,
            20,
        ));
    }
    let key = (vhost.to_string(), name.to_string());
    let Some(ex) = st.exchanges.get(&key) else {
        return Ok(());
    };
    let in_use = st
        .bindings
        .iter()
        .any(|b| b.vhost == vhost && b.exchange == name);
    if if_unused && in_use {
        return Err(chan_err(
            REPLY_PRECONDITION_FAILED,
            format!("exchange '{name}' in use"),
            40,
            20,
        ));
    }
    let durable = ex.durable;
    st.exchanges.remove(&key);
    let removed: Vec<BindingMeta> = st
        .bindings
        .iter()
        .filter(|b| b.vhost == vhost && b.exchange == name)
        .cloned()
        .collect();
    st.bindings
        .retain(|b| !(b.vhost == vhost && b.exchange == name));
    for b in removed {
        let _ = mq_meta_delete(port, BIND_NS, &bind_key(&b));
    }
    if durable {
        let _ = mq_meta_delete(port, EX_NS, &ex_key(vhost, name));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn declare_queue(
    st: &mut RoutingState,
    port: &StoragePort,
    vhost: &str,
    raw_name: &str,
    passive: bool,
    durable: bool,
    exclusive: bool,
    auto_delete: bool,
    conn_id: u64,
    arguments: &FieldTable,
) -> Result<QueueMeta, AmqpError> {
    ensure_vhost_defaults(st, vhost);
    let name = if raw_name.is_empty() {
        st.gen_seq += 1;
        format!("amq.gen-{}", st.gen_seq)
    } else {
        raw_name.to_string()
    };
    let key = (vhost.to_string(), name.clone());
    if passive {
        return st.queues.get(&key).cloned().ok_or_else(|| {
            chan_err(
                REPLY_NOT_FOUND,
                format!("no queue '{name}' in vhost '{vhost}'"),
                50,
                10,
            )
        });
    }
    let dlx = arguments
        .get("x-dead-letter-exchange")
        .and_then(field_as_str);
    let dlrk = arguments
        .get("x-dead-letter-routing-key")
        .and_then(field_as_str);
    let message_ttl_ms = arguments.get("x-message-ttl").and_then(field_as_u64);
    let max_length = arguments
        .get("x-max-length")
        .and_then(field_as_u64)
        .map(|v| v as usize);
    if let Some(q) = st.queues.get(&key) {
        if q.durable != durable
            || q.exclusive != exclusive
            || q.auto_delete != auto_delete
            || q.dlx != dlx
            || q.dlrk != dlrk
            || q.message_ttl_ms != message_ttl_ms
            || q.max_length != max_length
        {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                format!("inequivalent arg for queue '{name}'"),
                50,
                10,
            ));
        }
        return Ok(q.clone());
    }
    let meta = QueueMeta {
        vhost: vhost.to_string(),
        name: name.clone(),
        durable,
        exclusive,
        auto_delete,
        owner_conn: exclusive.then_some(conn_id),
        dlx,
        dlrk,
        message_ttl_ms,
        max_length,
        arguments: arguments.clone(),
    };
    if durable {
        if let Ok(raw) = serde_json::to_vec(&meta) {
            let _ = mq_meta_put(port, Q_NS, &q_key(vhost, &name), &raw);
        }
    }
    st.queues.insert(key, meta.clone());
    Ok(meta)
}
