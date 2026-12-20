//! Typed AMQP 0-9-1 + RabbitMQ extension method decoders and encoders (04-4).

use super::codec::{
    read_longstr, read_shortstr, read_table, read_u16, read_u32, read_u64, read_u8, reader,
    FieldTable,
};

/// Decoded client-to-server AMQP 0-9-1 method call.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientMethod {
    ConnectionStartOk {
        mechanism: String,
        response: Vec<u8>,
    },
    ConnectionTuneOk {
        channel_max: u16,
        frame_max: u32,
        heartbeat: u16,
    },
    ConnectionOpen {
        vhost: String,
    },
    ConnectionClose {
        reply_code: u16,
        reply_text: String,
    },
    ConnectionCloseOk,
    ChannelOpen,
    ChannelFlow {
        active: bool,
    },
    ChannelClose {
        reply_code: u16,
        reply_text: String,
    },
    ChannelCloseOk,
    ExchangeDeclare {
        exchange: String,
        kind: String,
        passive: bool,
        durable: bool,
        auto_delete: bool,
        internal: bool,
        nowait: bool,
        arguments: FieldTable,
    },
    ExchangeDelete {
        exchange: String,
        if_unused: bool,
        nowait: bool,
    },
    QueueDeclare {
        queue: String,
        passive: bool,
        durable: bool,
        exclusive: bool,
        auto_delete: bool,
        nowait: bool,
        arguments: FieldTable,
    },
    QueueBind {
        queue: String,
        exchange: String,
        routing_key: String,
        nowait: bool,
        arguments: FieldTable,
    },
    QueueUnbind {
        queue: String,
        exchange: String,
        routing_key: String,
        arguments: FieldTable,
    },
    QueuePurge {
        queue: String,
        nowait: bool,
    },
    QueueDelete {
        queue: String,
        if_unused: bool,
        if_empty: bool,
        nowait: bool,
    },
    BasicQos {
        prefetch_size: u32,
        prefetch_count: u16,
        global: bool,
    },
    BasicConsume {
        queue: String,
        consumer_tag: String,
        no_local: bool,
        no_ack: bool,
        exclusive: bool,
        nowait: bool,
        arguments: FieldTable,
    },
    BasicCancel {
        consumer_tag: String,
        nowait: bool,
    },
    BasicPublish {
        exchange: String,
        routing_key: String,
        mandatory: bool,
        immediate: bool,
    },
    BasicGet {
        queue: String,
        no_ack: bool,
    },
    BasicAck {
        delivery_tag: u64,
        multiple: bool,
    },
    BasicReject {
        delivery_tag: u64,
        requeue: bool,
    },
    BasicRecover {
        requeue: bool,
    },
    BasicNack {
        delivery_tag: u64,
        multiple: bool,
        requeue: bool,
    },
    ConfirmSelect {
        nowait: bool,
    },
    TxSelect,
    TxCommit,
    TxRollback,
    Unknown {
        class_id: u16,
        method_id: u16,
    },
}

pub fn decode_client_method(
    class_id: u16,
    method_id: u16,
    args: &[u8],
) -> Result<ClientMethod, String> {
    let mut r = reader(args);
    Ok(match (class_id, method_id) {
        (10, 11) => {
            let _props = read_table(&mut r)?;
            let mechanism = read_shortstr(&mut r)?;
            let response = read_longstr(&mut r)?;
            let _locale = read_shortstr(&mut r)?;
            ClientMethod::ConnectionStartOk {
                mechanism,
                response,
            }
        }
        (10, 31) => ClientMethod::ConnectionTuneOk {
            channel_max: read_u16(&mut r)?,
            frame_max: read_u32(&mut r)?,
            heartbeat: read_u16(&mut r)?,
        },
        (10, 40) => {
            let vhost = read_shortstr(&mut r)?;
            let _cap = read_shortstr(&mut r)?;
            let _insist = read_u8(&mut r)?;
            ClientMethod::ConnectionOpen { vhost }
        }
        (10, 50) => {
            let reply_code = read_u16(&mut r)?;
            let reply_text = read_shortstr(&mut r)?;
            let _cid = read_u16(&mut r)?;
            let _mid = read_u16(&mut r)?;
            ClientMethod::ConnectionClose {
                reply_code,
                reply_text,
            }
        }
        (10, 51) => ClientMethod::ConnectionCloseOk,
        (20, 10) => {
            let _oob = read_shortstr(&mut r)?;
            ClientMethod::ChannelOpen
        }
        (20, 20) => ClientMethod::ChannelFlow {
            active: read_u8(&mut r)? & 1 != 0,
        },
        (20, 40) => {
            let reply_code = read_u16(&mut r)?;
            let reply_text = read_shortstr(&mut r)?;
            let _cid = read_u16(&mut r)?;
            let _mid = read_u16(&mut r)?;
            ClientMethod::ChannelClose {
                reply_code,
                reply_text,
            }
        }
        (20, 41) => ClientMethod::ChannelCloseOk,
        (40, 10) => {
            let _ticket = read_u16(&mut r)?;
            let exchange = read_shortstr(&mut r)?;
            let kind = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            let arguments = read_table(&mut r)?;
            ClientMethod::ExchangeDeclare {
                exchange,
                kind,
                passive: bits & 0x01 != 0,
                durable: bits & 0x02 != 0,
                auto_delete: bits & 0x04 != 0,
                internal: bits & 0x08 != 0,
                nowait: bits & 0x10 != 0,
                arguments,
            }
        }
        (40, 20) => {
            let _ticket = read_u16(&mut r)?;
            let exchange = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            ClientMethod::ExchangeDelete {
                exchange,
                if_unused: bits & 0x01 != 0,
                nowait: bits & 0x02 != 0,
            }
        }
        (50, 10) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            let arguments = read_table(&mut r)?;
            ClientMethod::QueueDeclare {
                queue,
                passive: bits & 0x01 != 0,
                durable: bits & 0x02 != 0,
                exclusive: bits & 0x04 != 0,
                auto_delete: bits & 0x08 != 0,
                nowait: bits & 0x10 != 0,
                arguments,
            }
        }
        (50, 20) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let exchange = read_shortstr(&mut r)?;
            let routing_key = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            let arguments = read_table(&mut r)?;
            ClientMethod::QueueBind {
                queue,
                exchange,
                routing_key,
                nowait: bits & 0x01 != 0,
                arguments,
            }
        }
        (50, 50) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let exchange = read_shortstr(&mut r)?;
            let routing_key = read_shortstr(&mut r)?;
            let arguments = read_table(&mut r)?;
            ClientMethod::QueueUnbind {
                queue,
                exchange,
                routing_key,
                arguments,
            }
        }
        (50, 30) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            ClientMethod::QueuePurge {
                queue,
                nowait: bits & 0x01 != 0,
            }
        }
        (50, 40) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            ClientMethod::QueueDelete {
                queue,
                if_unused: bits & 0x01 != 0,
                if_empty: bits & 0x02 != 0,
                nowait: bits & 0x04 != 0,
            }
        }
        (60, 10) => ClientMethod::BasicQos {
            prefetch_size: read_u32(&mut r)?,
            prefetch_count: read_u16(&mut r)?,
            global: read_u8(&mut r)? & 0x01 != 0,
        },
        (60, 20) => {
            let _ticket = read_u16(&mut r)?;
            let queue = read_shortstr(&mut r)?;
            let consumer_tag = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            let arguments = read_table(&mut r)?;
            ClientMethod::BasicConsume {
                queue,
                consumer_tag,
                no_local: bits & 0x01 != 0,
                no_ack: bits & 0x02 != 0,
                exclusive: bits & 0x04 != 0,
                nowait: bits & 0x08 != 0,
                arguments,
            }
        }
        (60, 30) => ClientMethod::BasicCancel {
            consumer_tag: read_shortstr(&mut r)?,
            nowait: read_u8(&mut r)? & 0x01 != 0,
        },
        (60, 40) => {
            let _ticket = read_u16(&mut r)?;
            let exchange = read_shortstr(&mut r)?;
            let routing_key = read_shortstr(&mut r)?;
            let bits = read_u8(&mut r)?;
            ClientMethod::BasicPublish {
                exchange,
                routing_key,
                mandatory: bits & 0x01 != 0,
                immediate: bits & 0x02 != 0,
            }
        }
        (60, 70) => {
            let _ticket = read_u16(&mut r)?;
            ClientMethod::BasicGet {
                queue: read_shortstr(&mut r)?,
                no_ack: read_u8(&mut r)? & 0x01 != 0,
            }
        }
        (60, 80) => ClientMethod::BasicAck {
            delivery_tag: read_u64(&mut r)?,
            multiple: read_u8(&mut r)? & 0x01 != 0,
        },
        (60, 90) => ClientMethod::BasicReject {
            delivery_tag: read_u64(&mut r)?,
            requeue: read_u8(&mut r)? & 0x01 != 0,
        },
        (60, 110) => ClientMethod::BasicRecover {
            requeue: read_u8(&mut r)? & 0x01 != 0,
        },
        (60, 120) => {
            let delivery_tag = read_u64(&mut r)?;
            let bits = read_u8(&mut r)?;
            ClientMethod::BasicNack {
                delivery_tag,
                multiple: bits & 0x01 != 0,
                requeue: bits & 0x02 != 0,
            }
        }
        (85, 10) => ClientMethod::ConfirmSelect {
            nowait: read_u8(&mut r)? & 0x01 != 0,
        },
        (90, 10) => ClientMethod::TxSelect,
        (90, 20) => ClientMethod::TxCommit,
        (90, 30) => ClientMethod::TxRollback,
        _ => ClientMethod::Unknown {
            class_id,
            method_id,
        },
    })
}

pub use super::methods_enc::*;
