//! Unit tests for AMQP broker persistence, DLX, TTL, max-length, QoS, Tx, and redelivery (04-4).

use std::time::Duration;

use tokio::sync::mpsc;

use super::broker::{self, PublishInput};
use super::broker_deliver;
use super::broker_settle;
use super::codec::{BasicProperties, FieldTable, FieldValue};
use super::{REPLY_NOT_FOUND, REPLY_PRECONDITION_FAILED};
use crate::state::testutil::{shared_with, test_config};

fn str_val(s: &str) -> FieldValue {
    FieldValue::LongString(s.as_bytes().to_vec())
}

#[test]
fn durable_logport_restart_recovers_only_unacked_messages() {
    let sh = shared_with(test_config());
    let port = crate::state::storage_port(&sh);
    let rt = broker::new_runtime(port.clone());
    broker::open_channel(&rt, 1, 1, "/", 131_072);
    broker::declare_exchange(&rt, "/", "orders", "direct", false, true, false, false).unwrap();
    broker::declare_queue(
        &rt,
        "/",
        "q.orders",
        false,
        true,
        false,
        false,
        1,
        &FieldTable::new(),
    )
    .unwrap();
    broker::bind_queue(&rt, "/", "q.orders", "orders", "new", &FieldTable::new()).unwrap();
    broker::confirm_select(&rt, 1, 1).unwrap();

    for body in [b"m1".as_slice(), b"m2".as_slice(), b"m3".as_slice()] {
        let out = broker_deliver::publish_message(
            &rt,
            1,
            1,
            PublishInput {
                exchange: "orders".into(),
                routing_key: "new".into(),
                mandatory: true,
                props: BasicProperties {
                    delivery_mode: Some(2),
                    ..Default::default()
                },
                body: body.to_vec(),
            },
        )
        .unwrap();
        assert!(!out.returned);
        assert!(out.confirm_tag.is_some());
    }
    // Consume + ack m1; leave m2 and m3 unacked.
    let g1 = broker_settle::basic_get(&rt, 1, 1, "/", "q.orders", false)
        .unwrap()
        .unwrap();
    assert_eq!(g1.msg.body, b"m1");
    broker_settle::basic_ack(&rt, 1, 1, g1.delivery_tag, false).unwrap();

    // Simulate broker restart: fresh runtime reading same StoragePort.
    let rt2 = broker::new_runtime(port);
    broker::open_channel(&rt2, 2, 1, "/", 131_072);
    let g2 = broker_settle::basic_get(&rt2, 2, 1, "/", "q.orders", true)
        .unwrap()
        .unwrap();
    let g3 = broker_settle::basic_get(&rt2, 2, 1, "/", "q.orders", true)
        .unwrap()
        .unwrap();
    assert_eq!(
        (g2.msg.body.as_slice(), g3.msg.body.as_slice()),
        (b"m2".as_slice(), b"m3".as_slice())
    );
    assert!(broker_settle::basic_get(&rt2, 2, 1, "/", "q.orders", true)
        .unwrap()
        .is_none());
}

#[test]
fn dlx_maxlen_ttl_qos_tx_and_disconnect_redelivery() {
    let sh = shared_with(test_config());
    let port = crate::state::storage_port(&sh);
    let rt = broker::new_runtime(port);
    broker::open_channel(&rt, 1, 1, "/", 131_072);
    broker::declare_exchange(&rt, "/", "dlx", "direct", false, true, false, false).unwrap();
    broker::declare_queue(
        &rt,
        "/",
        "q.dead",
        false,
        true,
        false,
        false,
        1,
        &FieldTable::new(),
    )
    .unwrap();
    broker::bind_queue(&rt, "/", "q.dead", "dlx", "dead.rk", &FieldTable::new()).unwrap();

    let mut qargs = FieldTable::new();
    qargs.insert("x-dead-letter-exchange".into(), str_val("dlx"));
    qargs.insert("x-dead-letter-routing-key".into(), str_val("dead.rk"));
    qargs.insert("x-max-length".into(), FieldValue::U32(2));
    broker::declare_queue(&rt, "/", "q.work", false, true, false, false, 1, &qargs).unwrap();

    // Conflict check -> 406 PRECONDITION_FAILED; passive missing -> 404 NOT_FOUND.
    assert_eq!(
        broker::declare_queue(
            &rt,
            "/",
            "q.work",
            false,
            false,
            false,
            false,
            1,
            &FieldTable::new()
        )
        .unwrap_err()
        .code,
        REPLY_PRECONDITION_FAILED
    );
    assert_eq!(
        broker::declare_queue(
            &rt,
            "/",
            "q.missing",
            true,
            false,
            false,
            false,
            1,
            &FieldTable::new()
        )
        .unwrap_err()
        .code,
        REPLY_NOT_FOUND
    );

    // Push 3 messages into max-length=2 queue -> msg1 evicted to DLX ("maxlen").
    for body in [b"a", b"b", b"c"] {
        broker_deliver::publish_message(
            &rt,
            1,
            1,
            PublishInput {
                exchange: String::new(),
                routing_key: "q.work".into(),
                mandatory: false,
                props: BasicProperties::default(),
                body: body.to_vec(),
            },
        )
        .unwrap();
    }
    let dl1 = broker_settle::basic_get(&rt, 1, 1, "/", "q.dead", true)
        .unwrap()
        .unwrap();
    assert_eq!(dl1.msg.body, b"a");
    assert_eq!(
        dl1.msg
            .props
            .headers
            .as_ref()
            .unwrap()
            .get("x-first-death-reason"),
        Some(&str_val("maxlen"))
    );

    // QoS prefetch=1: consumer receives only "b" until Ack; disconnect redelivers "b".
    broker::open_channel(&rt, 2, 1, "/", 131_072);
    broker::set_qos(&rt, 2, 1, 1, false);
    let (tx, mut rx) = mpsc::unbounded_channel();
    broker_settle::register_consumer(&rt, 2, 1, "/", "q.work", "c1", false, 131_072, tx).unwrap();
    broker_settle::dispatch_consumer_queue(&rt, "/", "q.work");
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err(), "prefetch=1 blocks second delivery");

    // Abrupt disconnect of conn 2 requeues "b" with redelivered=true.
    broker::cleanup_connection(&rt, 2);
    let redel = broker_settle::basic_get(&rt, 1, 1, "/", "q.work", false)
        .unwrap()
        .unwrap();
    assert_eq!(redel.msg.body, b"b");
    assert!(redel.msg.redelivered);
    // Reject without requeue routes "b" to DLX ("rejected").
    broker_settle::basic_nack_or_reject(&rt, 1, 1, redel.delivery_tag, false, false, 90).unwrap();
    let dl2 = broker_settle::basic_get(&rt, 1, 1, "/", "q.dead", true)
        .unwrap()
        .unwrap();
    assert_eq!(dl2.msg.body, b"b");
    assert_eq!(
        dl2.msg
            .props
            .headers
            .as_ref()
            .unwrap()
            .get("x-first-death-reason"),
        Some(&str_val("rejected"))
    );

    // Per-message TTL expiration routes to DLX ("expired").
    broker_deliver::publish_message(
        &rt,
        1,
        1,
        PublishInput {
            exchange: String::new(),
            routing_key: "q.work".into(),
            mandatory: false,
            props: BasicProperties {
                expiration: Some("10".into()),
                ..Default::default()
            },
            body: b"ttl-exp".to_vec(),
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(25));
    let _ = broker_settle::basic_get(&rt, 1, 1, "/", "q.work", true).unwrap(); // consumes "c" & sweeps expired
    let dl3 = broker_settle::basic_get(&rt, 1, 1, "/", "q.dead", true)
        .unwrap()
        .unwrap();
    assert_eq!(dl3.msg.body, b"ttl-exp");
    assert_eq!(
        dl3.msg
            .props
            .headers
            .as_ref()
            .unwrap()
            .get("x-first-death-reason"),
        Some(&str_val("expired"))
    );

    // Tx rollback discards, Tx commit delivers.
    broker::open_channel(&rt, 1, 2, "/", 131_072);
    broker::tx_select(&rt, 1, 2).unwrap();
    broker_deliver::publish_message(
        &rt,
        1,
        2,
        PublishInput {
            exchange: String::new(),
            routing_key: "q.work".into(),
            mandatory: false,
            props: BasicProperties::default(),
            body: b"rolled-back".to_vec(),
        },
    )
    .unwrap();
    broker_settle::tx_rollback(&rt, 1, 2).unwrap();
    assert!(broker_settle::basic_get(&rt, 1, 1, "/", "q.work", true)
        .unwrap()
        .is_none());
    broker_deliver::publish_message(
        &rt,
        1,
        2,
        PublishInput {
            exchange: String::new(),
            routing_key: "q.work".into(),
            mandatory: false,
            props: BasicProperties::default(),
            body: b"committed".to_vec(),
        },
    )
    .unwrap();
    broker_settle::tx_commit(&rt, 1, 2).unwrap();
    let g = broker_settle::basic_get(&rt, 1, 1, "/", "q.work", true)
        .unwrap()
        .unwrap();
    assert_eq!(g.msg.body, b"committed");
}
