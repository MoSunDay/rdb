//! AMQP 0-9-1 server-to-client method frame encoders (04-4).

use super::codec::{
    encode_method_frame, put_longstr, put_shortstr, put_table, put_u16, put_u32, put_u64, put_u8,
    FieldTable,
};

pub fn encode_empty_ok(channel: u16, class_id: u16, method_id: u16) -> Vec<u8> {
    encode_method_frame(channel, class_id, method_id, &[])
}

pub fn encode_connection_close(code: u16, text: &str, class_id: u16, method_id: u16) -> Vec<u8> {
    let mut a = Vec::new();
    put_u16(&mut a, code);
    put_shortstr(&mut a, text);
    put_u16(&mut a, class_id);
    put_u16(&mut a, method_id);
    encode_method_frame(0, 10, 50, &a)
}

pub fn encode_channel_open_ok(channel: u16) -> Vec<u8> {
    let mut a = Vec::new();
    put_longstr(&mut a, b"");
    encode_method_frame(channel, 20, 11, &a)
}

pub fn encode_channel_flow_ok(channel: u16, active: bool) -> Vec<u8> {
    encode_method_frame(channel, 20, 21, &[active as u8])
}

pub fn encode_channel_close(
    channel: u16,
    code: u16,
    text: &str,
    class_id: u16,
    method_id: u16,
) -> Vec<u8> {
    let mut a = Vec::new();
    put_u16(&mut a, code);
    put_shortstr(&mut a, text);
    put_u16(&mut a, class_id);
    put_u16(&mut a, method_id);
    encode_method_frame(channel, 20, 40, &a)
}

pub fn encode_queue_declare_ok(channel: u16, queue: &str, msgs: u32, consumers: u32) -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, queue);
    put_u32(&mut a, msgs);
    put_u32(&mut a, consumers);
    encode_method_frame(channel, 50, 11, &a)
}

pub fn encode_queue_count_ok(channel: u16, method_id: u16, count: u32) -> Vec<u8> {
    let mut a = Vec::new();
    put_u32(&mut a, count);
    encode_method_frame(channel, 50, method_id, &a)
}

pub fn encode_basic_consume_ok(channel: u16, tag: &str) -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, tag);
    encode_method_frame(channel, 60, 21, &a)
}

pub fn encode_basic_cancel_ok(channel: u16, tag: &str) -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, tag);
    encode_method_frame(channel, 60, 31, &a)
}

pub fn encode_basic_return(
    channel: u16,
    reply_code: u16,
    reply_text: &str,
    exchange: &str,
    routing_key: &str,
) -> Vec<u8> {
    let mut a = Vec::new();
    put_u16(&mut a, reply_code);
    put_shortstr(&mut a, reply_text);
    put_shortstr(&mut a, exchange);
    put_shortstr(&mut a, routing_key);
    encode_method_frame(channel, 60, 50, &a)
}

pub fn encode_basic_deliver(
    channel: u16,
    consumer_tag: &str,
    delivery_tag: u64,
    redelivered: bool,
    exchange: &str,
    routing_key: &str,
) -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, consumer_tag);
    put_u64(&mut a, delivery_tag);
    put_u8(&mut a, redelivered as u8);
    put_shortstr(&mut a, exchange);
    put_shortstr(&mut a, routing_key);
    encode_method_frame(channel, 60, 60, &a)
}

pub fn encode_basic_get_ok(
    channel: u16,
    delivery_tag: u64,
    redelivered: bool,
    exchange: &str,
    routing_key: &str,
    message_count: u32,
) -> Vec<u8> {
    let mut a = Vec::new();
    put_u64(&mut a, delivery_tag);
    put_u8(&mut a, redelivered as u8);
    put_shortstr(&mut a, exchange);
    put_shortstr(&mut a, routing_key);
    put_u32(&mut a, message_count);
    encode_method_frame(channel, 60, 71, &a)
}

pub fn encode_basic_get_empty(channel: u16) -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, "");
    encode_method_frame(channel, 60, 72, &a)
}

pub fn encode_basic_ack(channel: u16, delivery_tag: u64, multiple: bool) -> Vec<u8> {
    let mut a = Vec::new();
    put_u64(&mut a, delivery_tag);
    put_u8(&mut a, multiple as u8);
    encode_method_frame(channel, 60, 80, &a)
}

pub fn encode_basic_nack(
    channel: u16,
    delivery_tag: u64,
    multiple: bool,
    requeue: bool,
) -> Vec<u8> {
    let mut a = Vec::new();
    put_u64(&mut a, delivery_tag);
    put_u8(&mut a, (multiple as u8) | ((requeue as u8) << 1));
    encode_method_frame(channel, 60, 120, &a)
}

pub fn encode_connection_start(props: &FieldTable) -> Vec<u8> {
    let mut a = Vec::new();
    put_u8(&mut a, 0);
    put_u8(&mut a, 9);
    put_table(&mut a, props);
    put_longstr(&mut a, b"PLAIN AMQPLAIN");
    put_longstr(&mut a, b"en_US");
    encode_method_frame(0, 10, 10, &a)
}

pub fn encode_connection_tune(channel_max: u16, frame_max: u32, heartbeat: u16) -> Vec<u8> {
    let mut a = Vec::new();
    put_u16(&mut a, channel_max);
    put_u32(&mut a, frame_max);
    put_u16(&mut a, heartbeat);
    encode_method_frame(0, 10, 30, &a)
}

pub fn encode_connection_open_ok() -> Vec<u8> {
    let mut a = Vec::new();
    put_shortstr(&mut a, "");
    encode_method_frame(0, 10, 41, &a)
}
