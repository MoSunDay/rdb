//! RabbitMQ / AMQP 0-9-1 protocol frontend backed by `StoragePort::LogPort`
//! and `CF_MQ_META` (slot-free, aligned with `orkv-log`) (04-4).

pub mod broker;
pub mod broker_deliver;
pub mod broker_ops;
pub mod broker_settle;
pub mod broker_store;
#[cfg(test)]
mod broker_tests;
pub mod codec;
pub mod dispatch;
pub mod dispatch_basic;
pub mod extent_bridge;
pub mod extent_queue;
pub mod fast_codec;
pub mod fast_store;
pub mod fast_store_cursor;
pub mod field_table;
pub mod handshake;
pub mod methods;
pub mod methods_enc;
pub mod routing;
pub mod routing_meta;
pub mod settle_batch_fast;
pub mod serve;

pub use serve::{bind, serve};

/// AMQP 0-9-1 protocol header (`AMQP\x00\x00\x09\x01`).
pub const PROTOCOL_HEADER: [u8; 8] = [b'A', b'M', b'Q', b'P', 0, 0, 9, 1];

/// AMQP frame type tags.
pub const FRAME_METHOD: u8 = 1;
pub const FRAME_HEADER: u8 = 2;
pub const FRAME_BODY: u8 = 3;
pub const FRAME_HEARTBEAT: u8 = 8;

/// Mandatory frame trailer octet.
pub const FRAME_END: u8 = 0xCE;

/// Standard AMQP 0-9-1 reply codes.
pub const REPLY_SUCCESS: u16 = 200;
pub const REPLY_NO_ROUTE: u16 = 312;
pub const REPLY_ACCESS_REFUSED: u16 = 403;
pub const REPLY_NOT_FOUND: u16 = 404;
pub const REPLY_RESOURCE_LOCKED: u16 = 405;
pub const REPLY_PRECONDITION_FAILED: u16 = 406;
pub const REPLY_FRAME_ERROR: u16 = 501;
pub const REPLY_SYNTAX_ERROR: u16 = 502;
pub const REPLY_COMMAND_INVALID: u16 = 503;
pub const REPLY_CHANNEL_ERROR: u16 = 504;
pub const REPLY_NOT_IMPLEMENTED: u16 = 540;
pub const REPLY_INTERNAL_ERROR: u16 = 541;

/// Structured AMQP exception (channel-level or connection-level).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmqpError {
    pub code: u16,
    pub text: String,
    pub class_id: u16,
    pub method_id: u16,
    pub connection_level: bool,
}

pub fn chan_err(code: u16, text: impl Into<String>, class_id: u16, method_id: u16) -> AmqpError {
    AmqpError {
        code,
        text: text.into(),
        class_id,
        method_id,
        connection_level: false,
    }
}

pub fn conn_err(code: u16, text: impl Into<String>, class_id: u16, method_id: u16) -> AmqpError {
    AmqpError {
        code,
        text: text.into(),
        class_id,
        method_id,
        connection_level: true,
    }
}

/// Wipe all persisted AMQP metadata + live runtime state (`FLUSHDB`).
pub fn clear_all(port: &crate::storage_port::StoragePort) {
    routing::clear_all_meta(port);
    broker::clear_all_state(port);
}
