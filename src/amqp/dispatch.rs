//! AMQP 0-9-1 per-channel method dispatch (04-4).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::broker::{self, AmqpRuntime};
use super::broker_settle;
pub(super) use super::dispatch_basic::{
    finish_publish, handle_basic_get, send_channel_error, PendingPublish,
};
use super::handshake::ConnParams;
use super::methods::ClientMethod;
use super::methods_enc::{
    encode_basic_cancel_ok, encode_basic_consume_ok, encode_channel_flow_ok,
    encode_channel_open_ok, encode_connection_close, encode_empty_ok, encode_queue_count_ok,
    encode_queue_declare_ok,
};
use super::{AmqpError, REPLY_CHANNEL_ERROR, REPLY_NOT_IMPLEMENTED, REPLY_SUCCESS};

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_method(
    channel: u16,
    method: ClientMethod,
    conn_id: u64,
    params: &ConnParams,
    rt: &Arc<AmqpRuntime>,
    tx: &UnboundedSender<Vec<u8>>,
    open_channels: &mut BTreeSet<u16>,
    closing_channels: &mut BTreeSet<u16>,
    pending: &mut BTreeMap<u16, PendingPublish>,
) -> bool {
    let needs_barrier = matches!(
        method,
        ClientMethod::ConnectionClose { .. }
            | ClientMethod::ChannelClose { .. }
            | ClientMethod::BasicGet { .. }
            | ClientMethod::BasicConsume { .. }
            | ClientMethod::QueueDeclare { .. }
            | ClientMethod::QueuePurge { .. }
            | ClientMethod::QueueDelete { .. }
            | ClientMethod::TxCommit
    );
    if needs_barrier && rt.fast_store.has_pending() {
        let rt_c = Arc::clone(rt);
        let _ = tokio::task::spawn_blocking(move || rt_c.fast_store.flush_all_sync()).await;
    }
    match method {
        ClientMethod::ConnectionClose { .. } => {
            let _ = tx.send(encode_empty_ok(0, 10, 51));
            return false;
        }
        ClientMethod::ConnectionCloseOk => return false,
        ClientMethod::ChannelCloseOk => {
            closing_channels.remove(&channel);
            return true;
        }
        ClientMethod::ChannelOpen => {
            if channel == 0 || (params.channel_max > 0 && channel > params.channel_max) {
                let _ = tx.send(encode_connection_close(
                    REPLY_CHANNEL_ERROR,
                    "invalid channel number",
                    20,
                    10,
                ));
                return false;
            }
            open_channels.insert(channel);
            closing_channels.remove(&channel);
            broker::open_channel(rt, conn_id, channel, &params.vhost, params.frame_max);
            let _ = tx.send(encode_channel_open_ok(channel));
            return true;
        }
        ClientMethod::ChannelClose { .. } => {
            open_channels.remove(&channel);
            pending.remove(&channel);
            broker::close_channel(rt, conn_id, channel);
            let _ = tx.send(encode_empty_ok(channel, 20, 41));
            return true;
        }
        _ if closing_channels.contains(&channel) => return true,
        _ if channel == 0 || !open_channels.contains(&channel) => {
            let _ = tx.send(encode_connection_close(
                REPLY_CHANNEL_ERROR,
                "channel not open",
                0,
                0,
            ));
            return false;
        }
        _ => {}
    }
    let res: Result<(), AmqpError> = match method {
        ClientMethod::ChannelFlow { active } => {
            broker::set_flow(rt, conn_id, channel, active);
            let _ = tx.send(encode_channel_flow_ok(channel, active));
            Ok(())
        }
        ClientMethod::ExchangeDeclare {
            exchange,
            kind,
            passive,
            durable,
            auto_delete,
            internal,
            nowait,
            ..
        } => broker::declare_exchange(
            rt,
            &params.vhost,
            &exchange,
            &kind,
            passive,
            durable,
            auto_delete,
            internal,
        )
        .map(|()| {
            if !nowait {
                let _ = tx.send(encode_empty_ok(channel, 40, 11));
            }
        }),
        ClientMethod::ExchangeDelete {
            exchange,
            if_unused,
            nowait,
        } => broker::delete_exchange(rt, &params.vhost, &exchange, if_unused).map(|()| {
            if !nowait {
                let _ = tx.send(encode_empty_ok(channel, 40, 21));
            }
        }),
        ClientMethod::QueueDeclare {
            queue,
            passive,
            durable,
            exclusive,
            auto_delete,
            nowait,
            arguments,
        } => broker::declare_queue(
            rt,
            &params.vhost,
            &queue,
            passive,
            durable,
            exclusive,
            auto_delete,
            conn_id,
            &arguments,
        )
        .map(|(meta, msgs, cons)| {
            if !nowait {
                let _ = tx.send(encode_queue_declare_ok(channel, &meta.name, msgs, cons));
            }
        }),
        ClientMethod::QueueBind {
            queue,
            exchange,
            routing_key,
            nowait,
            arguments,
        } => broker::bind_queue(
            rt,
            &params.vhost,
            &queue,
            &exchange,
            &routing_key,
            &arguments,
        )
        .map(|()| {
            if !nowait {
                let _ = tx.send(encode_empty_ok(channel, 50, 21));
            }
        }),
        ClientMethod::QueueUnbind {
            queue,
            exchange,
            routing_key,
            arguments,
        } => broker::unbind_queue(
            rt,
            &params.vhost,
            &queue,
            &exchange,
            &routing_key,
            &arguments,
        )
        .map(|()| {
            let _ = tx.send(encode_empty_ok(channel, 50, 51));
        }),
        ClientMethod::QueuePurge { queue, nowait } => {
            broker::purge_queue(rt, &params.vhost, &queue).map(|n| {
                if !nowait {
                    let _ = tx.send(encode_queue_count_ok(channel, 31, n));
                }
            })
        }
        ClientMethod::QueueDelete {
            queue,
            if_unused,
            if_empty,
            nowait,
        } => broker::delete_queue(rt, &params.vhost, &queue, if_unused, if_empty).map(|n| {
            if !nowait {
                let _ = tx.send(encode_queue_count_ok(channel, 41, n));
            }
        }),
        ClientMethod::BasicQos {
            prefetch_count,
            global,
            ..
        } => {
            broker::set_qos(rt, conn_id, channel, prefetch_count, global);
            let _ = tx.send(encode_empty_ok(channel, 60, 11));
            Ok(())
        }
        ClientMethod::BasicConsume {
            queue,
            consumer_tag,
            no_ack,
            nowait,
            ..
        } => broker_settle::register_consumer(
            rt,
            conn_id,
            channel,
            &params.vhost,
            &queue,
            &consumer_tag,
            no_ack,
            params.frame_max,
            tx.clone(),
        )
        .map(|tag| {
            if !nowait {
                let _ = tx.send(encode_basic_consume_ok(channel, &tag));
            }
            broker_settle::dispatch_consumer_queue(rt, &params.vhost, &queue);
        }),
        ClientMethod::BasicCancel {
            consumer_tag,
            nowait,
        } => {
            broker_settle::cancel_consumer(rt, conn_id, channel, &consumer_tag);
            if !nowait {
                let _ = tx.send(encode_basic_cancel_ok(channel, &consumer_tag));
            }
            Ok(())
        }
        ClientMethod::BasicPublish {
            exchange,
            routing_key,
            mandatory,
            ..
        } => {
            pending.insert(
                channel,
                PendingPublish {
                    exchange,
                    routing_key,
                    mandatory,
                    props: None,
                    expected_size: 0,
                    body: Vec::new(),
                },
            );
            Ok(())
        }
        ClientMethod::BasicGet { queue, no_ack } => handle_basic_get(
            rt,
            conn_id,
            channel,
            &params.vhost,
            &queue,
            no_ack,
            params.frame_max,
            tx,
        ),
        ClientMethod::BasicAck {
            delivery_tag,
            multiple,
        } => broker_settle::basic_ack(rt, conn_id, channel, delivery_tag, multiple),
        ClientMethod::BasicReject {
            delivery_tag,
            requeue,
        } => broker_settle::basic_nack_or_reject(
            rt,
            conn_id,
            channel,
            delivery_tag,
            false,
            requeue,
            90,
        ),
        ClientMethod::BasicNack {
            delivery_tag,
            multiple,
            requeue,
        } => broker_settle::basic_nack_or_reject(
            rt,
            conn_id,
            channel,
            delivery_tag,
            multiple,
            requeue,
            120,
        ),
        ClientMethod::BasicRecover { .. } => {
            broker_settle::basic_recover(rt, conn_id, channel);
            let _ = tx.send(encode_empty_ok(channel, 60, 111));
            Ok(())
        }
        ClientMethod::ConfirmSelect { nowait } => {
            broker::confirm_select(rt, conn_id, channel).map(|()| {
                if !nowait {
                    let _ = tx.send(encode_empty_ok(channel, 85, 11));
                }
            })
        }
        ClientMethod::TxSelect => broker::tx_select(rt, conn_id, channel).map(|()| {
            let _ = tx.send(encode_empty_ok(channel, 90, 11));
        }),
        ClientMethod::TxCommit => broker_settle::tx_commit(rt, conn_id, channel).map(|()| {
            let _ = tx.send(encode_empty_ok(channel, 90, 21));
        }),
        ClientMethod::TxRollback => broker_settle::tx_rollback(rt, conn_id, channel).map(|()| {
            let _ = tx.send(encode_empty_ok(channel, 90, 31));
        }),
        ClientMethod::Unknown {
            class_id,
            method_id,
        } => Err(super::conn_err(
            REPLY_NOT_IMPLEMENTED,
            format!("unsupported method ({class_id},{method_id})"),
            class_id,
            method_id,
        )),
        _ => Ok(()),
    };
    if let Err(err) = res {
        if err.connection_level {
            let _ = tx.send(encode_connection_close(
                err.code,
                &err.text,
                err.class_id,
                err.method_id,
            ));
            return false;
        }
        send_channel_error(
            rt,
            conn_id,
            channel,
            err,
            tx,
            open_channels,
            closing_channels,
        );
    }
    let _ = REPLY_SUCCESS;
    true
}
