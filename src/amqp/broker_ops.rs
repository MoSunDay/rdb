//! AMQP 0-9-1 Exchange/Queue/QoS/Confirm/Tx broker operations (`04-4` & `10-5` T19).

use std::sync::Arc;

use super::broker::{enforce_amqp_write_fence, get_queue_bucket, queue_bucket, AmqpRuntime};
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
    let mut r = rt
        .routing
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::declare_exchange(
        &mut r,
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
    let mut r = rt
        .routing
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::delete_exchange(&mut r, &rt.port, vhost, name, if_unused)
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
    let meta = {
        let mut r = rt
            .routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !name.is_empty() {
            if let Some(existing) = r.queues.get(&(vhost.to_string(), name.to_string())) {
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
        routing::declare_queue(
            &mut r,
            &rt.port,
            vhost,
            name,
            passive,
            durable,
            exclusive,
            auto_delete,
            conn_id,
            arguments,
        )?
    };
    let bucket = queue_bucket(rt, vhost, &meta.name);
    let qb = bucket
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok((meta, qb.msgs.len() as u32, qb.consumers.len() as u32))
}

pub fn bind_queue(
    rt: &AmqpRuntime,
    vhost: &str,
    queue: &str,
    exchange: &str,
    routing_key: &str,
    arguments: &FieldTable,
) -> Result<(), AmqpError> {
    let mut r = rt
        .routing
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::bind_queue(
        &mut r,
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
    let mut r = rt
        .routing
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    routing::unbind_queue(
        &mut r,
        &rt.port,
        vhost,
        queue,
        exchange,
        routing_key,
        arguments,
    )
}

pub fn purge_queue(rt: &AmqpRuntime, vhost: &str, queue: &str) -> Result<u32, AmqpError> {
    let exists = rt
        .routing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .contains_key(&(vhost.to_string(), queue.to_string()));
    if !exists {
        return Err(chan_err(
            REPLY_NOT_FOUND,
            format!("no queue '{queue}'"),
            50,
            30,
        ));
    }
    rt.fast_store.flush_all_sync();
    let count = if let Some(bucket) = get_queue_bucket(rt, vhost, queue) {
        let mut qb = bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = qb.msgs.len() as u32;
        qb.msgs.clear();
        n
    } else {
        0
    };
    rt.fast_store.invalidate_queue(vhost, queue);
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
    let key = (vhost.to_string(), queue.to_string());
    let exists = rt
        .routing
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .queues
        .contains_key(&key);
    if !exists {
        return Ok(0);
    }
    let (consumers, msgs) = if let Some(bucket) = get_queue_bucket(rt, vhost, queue) {
        let qb = bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (qb.consumers.len(), qb.msgs.len())
    } else {
        (0, 0)
    };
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
    {
        let mut r = rt
            .routing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        routing::remove_queue_meta(&mut r, &rt.port, vhost, queue);
    }
    rt.fast_store.flush_all_sync();
    rt.fast_store.invalidate_queue(vhost, queue);
    rt.queues.remove(&key);
    broker_store::delete_queue_log(&rt.port, vhost, queue);
    Ok(msgs as u32)
}

pub fn set_qos(rt: &AmqpRuntime, conn_id: u64, channel: u16, prefetch: u16, global: bool) {
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ch.prefetch_count = prefetch;
        ch.prefetch_global = global;
    }
    let qkeys: Vec<(String, String)> = rt.queues.iter().map(|e| e.key().clone()).collect();
    for (vh, qn) in qkeys {
        dispatch_queue(rt, &vh, &qn);
    }
}

pub fn set_flow(rt: &AmqpRuntime, conn_id: u64, channel: u16, active: bool) {
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ch.flow_active = active;
    }
    if active {
        let qkeys: Vec<(String, String)> = rt.queues.iter().map(|e| e.key().clone()).collect();
        for (vh, qn) in qkeys {
            dispatch_queue(rt, &vh, &qn);
        }
    }
}

pub fn confirm_select(rt: &AmqpRuntime, conn_id: u64, channel: u16) -> Result<(), AmqpError> {
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    if let Some(ch_arc) = rt
        .channels
        .get(&(conn_id, channel))
        .map(|e| Arc::clone(e.value()))
    {
        let mut ch = ch_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
