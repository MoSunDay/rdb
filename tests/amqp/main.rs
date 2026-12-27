//! AMQP 0-9-1 (RabbitMQ) end-to-end protocol conformance suite (04-4).

#[path = "../common/mod.rs"]
mod common;

mod amqp_durability_wire_e2e;
mod amqp_protocol_conformance_e2e;
mod amqp_reliability_e2e;
mod fixture;
mod amqp_tx_batch_dlx_sigkill_e2e;
