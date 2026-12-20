//! AMQP 0-9-1 Basic publish/get completion and channel error framing (04-4).

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;

use super::broker::{self, AmqpRuntime, PublishInput};
use super::broker_deliver;
use super::broker_settle;
use super::codec::{encode_body_frames, encode_header_frame, BasicProperties};
use super::methods_enc::{
    encode_basic_ack, encode_basic_get_empty, encode_basic_get_ok, encode_basic_return,
    encode_channel_close,
};
use super::{AmqpError, REPLY_NO_ROUTE};

pub(super) struct PendingPublish {
    pub exchange: String,
    pub routing_key: String,
    pub mandatory: bool,
    pub props: Option<BasicProperties>,
    pub expected_size: u64,
    pub body: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_publish(
    rt: &Arc<AmqpRuntime>,
    conn_id: u64,
    channel: u16,
    frame_max: u32,
    done: PendingPublish,
    tx: &UnboundedSender<Vec<u8>>,
    open_channels: &mut BTreeSet<u16>,
    closing_channels: &mut BTreeSet<u16>,
) {
    let props = done.props.unwrap_or_default();
    let input = PublishInput {
        exchange: done.exchange.clone(),
        routing_key: done.routing_key.clone(),
        mandatory: done.mandatory,
        props: props.clone(),
        body: done.body.clone(),
    };
    let rt_c = Arc::clone(rt);
    let res = tokio::task::spawn_blocking(move || {
        broker_deliver::publish_message(&rt_c, conn_id, channel, input)
    })
    .await
    .unwrap_or_else(|e| {
        Err(super::chan_err(
            super::REPLY_INTERNAL_ERROR,
            e.to_string(),
            60,
            40,
        ))
    });
    match res {
        Ok(out) => {
            if out.returned {
                let mut wire = encode_basic_return(
                    channel,
                    REPLY_NO_ROUTE,
                    "NO_ROUTE",
                    &done.exchange,
                    &done.routing_key,
                );
                wire.extend_from_slice(&encode_header_frame(
                    channel,
                    60,
                    done.body.len() as u64,
                    &props,
                ));
                for bf in encode_body_frames(channel, &done.body, frame_max) {
                    wire.extend_from_slice(&bf);
                }
                let _ = tx.send(wire);
            }
            if let Some(seq) = out.confirm_tag {
                let _ = tx.send(encode_basic_ack(channel, seq, false));
            }
        }
        Err(err) => {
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
    }
}

pub(super) fn send_channel_error(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    err: AmqpError,
    tx: &UnboundedSender<Vec<u8>>,
    open_channels: &mut BTreeSet<u16>,
    closing_channels: &mut BTreeSet<u16>,
) {
    open_channels.remove(&channel);
    closing_channels.insert(channel);
    broker::close_channel(rt, conn_id, channel);
    let _ = tx.send(encode_channel_close(
        channel,
        err.code,
        &err.text,
        err.class_id,
        err.method_id,
    ));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_basic_get(
    rt: &AmqpRuntime,
    conn_id: u64,
    channel: u16,
    vhost: &str,
    queue: &str,
    no_ack: bool,
    frame_max: u32,
    tx: &UnboundedSender<Vec<u8>>,
) -> Result<(), AmqpError> {
    broker_settle::basic_get(rt, conn_id, channel, vhost, queue, no_ack).map(|opt| match opt {
        Some(g) => {
            let mut wire = encode_basic_get_ok(
                channel,
                g.delivery_tag,
                g.msg.redelivered,
                &g.msg.exchange,
                &g.msg.routing_key,
                g.remaining,
            );
            wire.extend_from_slice(&encode_header_frame(
                channel,
                60,
                g.msg.body.len() as u64,
                &g.msg.props,
            ));
            for bf in encode_body_frames(channel, &g.msg.body, frame_max) {
                wire.extend_from_slice(&bf);
            }
            let _ = tx.send(wire);
        }
        None => {
            let _ = tx.send(encode_basic_get_empty(channel));
        }
    })
}
