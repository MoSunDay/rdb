//! AMQP 0-9-1 Exchange/Queue/QoS/Confirm/Tx broker operations (04-4).

use std::collections::VecDeque;

use super::broker::{enforce_amqp_write_fence, AmqpRuntime};
use super::broker_deliver::dispatch_queue;
use super::broker_store;
use super::codec::FieldTable;
use super::routing::{self, QueueMeta};
use super::{
    chan_err, AmqpError, REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED, REPLY_RESOURCE_LOCKED,
};

#[allow(clippy::too_many_arguments)]
pub fn declare_exchange(
    rt: &AmqpRuntime,
    vhost: &str,
    name: &str,
    kind: &str,
    passive: bool,
    durable: bool,
    auto_delete: bool,
    internal: bool,
) -> Result<(), AmqpError> {
    if !passive {
        enforce_amqp_write_fence(&rt.port, name.as_bytes(), 40, 10)?;
    }
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::declare_exchange(
        &mut st.routing,
        &rt.port,
        vhost,
        name,
        kind,
        passive,
        durable,
        auto_delete,
        internal,
    )
}

pub fn delete_exchange(
    rt: &AmqpRuntime,
    vhost: &str,
    name: &str,
    if_unused: bool,
) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::delete_exchange(&mut st.routing, &rt.port, vhost, name, if_unused)
}

#[allow(clippy::too_many_arguments)]
pub fn declare_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    name: &str,
    passive: bool,
    durable: bool,
    exclusive: bool,
    auto_delete: bool,
    conn_id: u64,
    arguments: &FieldTable,
) -> Result<(QueueMeta, u32, u32), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !name.is_empty() {
        if let Some(existing) = st
            .routing
            .queues
            .get(&(vhost.to_string(), name.to_string()))
        {
            if existing.exclusive && existing.owner_conn.is_some_and(|o| o != conn_id) {
                return Err(chan_err(
                    REPLY_RESOURCE_LOCKED,
                    "exclusive queue owned by another connection",
                    50,
                    10,
                ));
            }
        }
    }
    let meta = routing::declare_queue(
        &mut st.routing,
        &rt.port,
        vhost,
        name,
        passive,
        durable,
        exclusive,
        auto_delete,
        conn_id,
        arguments,
    )?;
    let key = (vhost.to_string(), meta.name.clone());
    let msgs = st.queues.entry(key.clone()).or_default().len() as u32;
    let consumers = st.consumers.get(&key).map_or(0, Vec::len) as u32;
    Ok((meta, msgs, consumers))
}

pub fn bind_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    queue: &str,
    exchange: &str,
    routing_key: &str,
    arguments: &FieldTable,
) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::bind_queue(
        &mut st.routing,
        &rt.port,
        vhost,
        queue,
        exchange,
        routing_key,
        arguments,
    )
}

pub fn unbind_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    queue: &str,
    exchange: &str,
    routing_key: &str,
    arguments: &FieldTable,
) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::unbind_queue(
        &mut st.routing,
        &rt.port,
        vhost,
        queue,
        exchange,
        routing_key,
        arguments,
    )
}

pub fn purge_queue(rt: &AmqpRuntime, vhost: &str, queue: &str) -> Result<u32, AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (vhost.to_string(), queue.to_string());
    if !st.routing.queues.contains_key(&key) {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            50,
            30,
        ));
    }
    let count = st.queues.get_mut(&key).map_or(0, |q| {
        let n = q.len() as u32;
        q.clear();
        n
    });
    broker_store::purge_queue_log(&rt.port, vhost, queue);
    Ok(count)
}

pub fn delete_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    queue: &str,
    if_unused: bool,
    if_empty: bool,
) -> Result<u32, AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (vhost.to_string(), queue.to_string());
    if !st.routing.queues.contains_key(&key) {
        return Ok(0);
    }
    let consumers = st.consumers.get(&key).map_or(0, Vec::len);
    let msgs = st.queues.get(&key).map_or(0, VecDeque::len);
    if if_unused && consumers > 0 {
        return Err(chan_err(
            REPLY_PRECONDITION_FAILED,
            format!("queue '{queue}' in use"),
            50,
            40,
        ));
    }
    if if_empty && msgs > 0 {
        return Err(chan_err(
            REPLY_PRECONDITION_FAILED,
            format!("queue '{queue}' not empty"),
            50,
            40,
        ));
    }
    routing::remove_queue_meta(&mut st.routing, &rt.port, vhost, queue);
    st.queues.remove(&key);
    st.consumers.remove(&key);
    st.rr_cursor.remove(&key);
    broker_store::delete_queue_log(&rt.port, vhost, queue);
    Ok(msgs as u32)
}

pub fn set_qos(rt: &AmqpRuntime, conn_id: u64, channel: u16, prefetch: u16, global: bool) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
        ch.prefetch_count = prefetch;
        ch.prefetch_global = global;
    }
    let qkeys: Vec<(String, String)> = st.consumers.keys().cloned().collect();
    for (vh, qn) in qkeys {
        dispatch_queue(&mut st, &rt.port, &vh, &qn);
    }
}

pub fn set_flow(rt: &AmqpRuntime, conn_id: u64, channel: u16, active: bool) {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
        ch.flow_active = active;
    }
    if active {
        let qkeys: Vec<(String, String)> = st.consumers.keys().cloned().collect();
        for (vh, qn) in qkeys {
            dispatch_queue(&mut st, &rt.port, &vh, &qn);
        }
    }
}

pub fn confirm_select(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
        if ch.tx_mode {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                "cannot put a tx channel in confirm mode",
                85,
                10,
            ));
        }
        ch.confirm_mode = true;
    }
    Ok(())
}

pub fn tx_select(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    let mut st = rt
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ch) = st.channels.get_mut(&(conn_id, channel)) {
        if ch.confirm_mode {
            return Err(chan_err(
                REPLY_PRECONDITION_FAILED,
                "cannot put a confirm channel in tx mode",
                90,
                10,
            ));
        }
        ch.tx_mode = true;
    }
    Ok(())
}
