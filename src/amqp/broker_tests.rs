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

#[test]
fn persistent_dlx_ttl_out_of_order_ack_tx_and_crash_restart_zero_loss_no_dup() {
    use crate::amqp::{broker_ops, broker_store};
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(crate::store::open(dir.path().to_str().unwrap()).unwrap());
    let port = crate::storage_port::from_store(store);

    let rt1 = broker::new_runtime_server(port.clone());
    broker::open_channel(&rt1, 1, 1, "/", 131_072);
    broker_ops::declare_exchange(&rt1, "/", "dlx.ex", "direct", false, true, false, false).unwrap();
    broker_ops::declare_queue(&rt1, "/", "q.dlx", false, true, false, false, 1, &FieldTable::new()).unwrap();
    broker_ops::bind_queue(&rt1, "/", "q.dlx", "dlx.ex", "dead", &FieldTable::new()).unwrap();
    let mut args = FieldTable::new();
    args.insert("x-dead-letter-exchange".into(), str_val("dlx.ex"));
    args.insert("x-dead-letter-routing-key".into(), str_val("dead"));
    broker_ops::declare_queue(&rt1, "/", "q.src", false, true, false, false, 1, &args).unwrap();

    let persist_props = |exp: Option<&str>| BasicProperties {
        delivery_mode: Some(2),
        expiration: exp.map(str::to_string),
        ..Default::default()
    };
    for (body, exp) in [
        (&b"m0-unacked"[..], None),
        (&b"m1-ooo-ack"[..], None),
        (&b"m2-ooo-ack"[..], None),
        (&b"m3-nack-dlx"[..], None),
        (&b"m4-ttl-dlx"[..], Some("30")),
    ] {
        broker_deliver::publish_message(
            &rt1,
            1,
            1,
            PublishInput {
                exchange: String::new(),
                routing_key: "q.src".into(),
                mandatory: false,
                props: persist_props(exp),
                body: body.to_vec(),
            },
        )
        .unwrap();
    }
    let g0 = broker_settle::basic_get(&rt1, 1, 1, "/", "q.src", false).unwrap().unwrap();
    let g1 = broker_settle::basic_get(&rt1, 1, 1, "/", "q.src", false).unwrap().unwrap();
    let g2 = broker_settle::basic_get(&rt1, 1, 1, "/", "q.src", false).unwrap().unwrap();
    let g3 = broker_settle::basic_get(&rt1, 1, 1, "/", "q.src", false).unwrap().unwrap();
    assert_eq!(g0.msg.body, b"m0-unacked");

    broker_settle::basic_ack(&rt1, 1, 1, g2.delivery_tag, false).unwrap();
    broker_settle::basic_ack(&rt1, 1, 1, g1.delivery_tag, false).unwrap();
    broker_settle::basic_nack_or_reject(&rt1, 1, 1, g3.delivery_tag, false, false, 90).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(45));
    assert!(broker_settle::basic_get(&rt1, 1, 1, "/", "q.src", false).unwrap().is_none());

    broker::open_channel(&rt1, 1, 2, "/", 131_072);
    broker::tx_select(&rt1, 1, 2).unwrap();
    broker_deliver::publish_message(
        &rt1,
        1,
        2,
        PublishInput {
            exchange: String::new(),
            routing_key: "q.src".into(),
            mandatory: false,
            props: persist_props(None),
            body: b"m5-tx-committed".to_vec(),
        },
    )
    .unwrap();
    broker_settle::tx_commit(&rt1, 1, 2).unwrap();

    let cur = broker_store::load_cursor(&port, "/", "q.src");
    assert_eq!(cur.head_offset, 0);
    assert!(cur.acked_offsets.is_empty());
    assert_eq!(cur.acked_ranges, vec![(1, 4)]);

    drop(rt1);
    let rt2 = broker::new_runtime(port);
    broker::open_channel(&rt2, 2, 1, "/", 131_072);

    let mut src_bodies = Vec::new();
    while let Some(g) = broker_settle::basic_get(&rt2, 2, 1, "/", "q.src", true).unwrap() {
        src_bodies.push(g.msg.body);
    }
    assert_eq!(src_bodies, vec![b"m0-unacked".to_vec(), b"m5-tx-committed".to_vec()]);

    let mut dlx_bodies = Vec::new();
    while let Some(g) = broker_settle::basic_get(&rt2, 2, 1, "/", "q.dlx", true).unwrap() {
        dlx_bodies.push((
            g.msg.body,
            g.msg.props.headers.as_ref().and_then(|h| h.get("x-first-death-reason").cloned()),
        ));
    }
    assert_eq!(dlx_bodies.len(), 2);
    assert!(dlx_bodies.contains(&(b"m3-nack-dlx".to_vec(), Some(str_val("rejected")))));
    assert!(dlx_bodies.contains(&(b"m4-ttl-dlx".to_vec(), Some(str_val("expired")))));
}

#[test]
fn tx_commit_is_atomic_on_invalid_settle_tag_and_missing_exchange() {
    let sh = shared_with(test_config());
    let rt = broker::new_runtime(crate::state::storage_port(&sh));
    broker::open_channel(&rt, 1, 1, "/", 131_072);
    broker::declare_queue(&rt, "/", "q.tx", false, true, false, false, 1, &FieldTable::new()).unwrap();
    super::broker_ops::tx_select(&rt, 1, 1).unwrap();
    broker_deliver::publish_message(
        &rt, 1, 1,
        PublishInput { exchange: "".into(), routing_key: "q.tx".into(), mandatory: false, props: BasicProperties::default(), body: b"must-not-leak".to_vec() },
    ).unwrap();
    broker_settle::basic_ack(&rt, 1, 1, 999, false).unwrap();
    let err = broker_settle::tx_commit(&rt, 1, 1).unwrap_err();
    assert_eq!(err.code, REPLY_PRECONDITION_FAILED);
    assert!(broker_settle::basic_get(&rt, 1, 1, "/", "q.tx", true).unwrap().is_none(), "tx publish leaked on failed commit");

    broker_settle::tx_rollback(&rt, 1, 1).unwrap();
    broker_deliver::publish_message(
        &rt, 1, 1,
        PublishInput { exchange: "".into(), routing_key: "q.tx".into(), mandatory: false, props: BasicProperties::default(), body: b"must-not-leak-2".to_vec() },
    ).unwrap();
    broker_deliver::publish_message(
        &rt, 1, 1,
        PublishInput { exchange: "no.such.ex".into(), routing_key: "q.tx".into(), mandatory: false, props: BasicProperties::default(), body: b"bad".to_vec() },
    ).unwrap();
    let err2 = broker_settle::tx_commit(&rt, 1, 1).unwrap_err();
    assert_eq!(err2.code, REPLY_NOT_FOUND);
    assert!(broker_settle::basic_get(&rt, 1, 1, "/", "q.tx", true).unwrap().is_none());
}

#[test]
fn basic_nack_multiple_requeue_preserves_fifo_order() {
    let sh = shared_with(test_config());
    let rt = broker::new_runtime(crate::state::storage_port(&sh));
    broker::open_channel(&rt, 1, 1, "/", 131_072);
    broker::declare_queue(&rt, "/", "q.fifo", false, true, false, false, 1, &FieldTable::new()).unwrap();
    for b in [b"m1", b"m2", b"m3", b"m4"] {
        broker_deliver::publish_message(
            &rt, 1, 1,
            PublishInput { exchange: "".into(), routing_key: "q.fifo".into(), mandatory: false, props: BasicProperties::default(), body: b.to_vec() },
        ).unwrap();
    }
    let g1 = broker_settle::basic_get(&rt, 1, 1, "/", "q.fifo", false).unwrap().unwrap();
    let g2 = broker_settle::basic_get(&rt, 1, 1, "/", "q.fifo", false).unwrap().unwrap();
    let g3 = broker_settle::basic_get(&rt, 1, 1, "/", "q.fifo", false).unwrap().unwrap();
    assert_eq!((g1.msg.body.as_slice(), g2.msg.body.as_slice(), g3.msg.body.as_slice()), (&b"m1"[..], &b"m2"[..], &b"m3"[..]));
    broker_settle::basic_nack_or_reject(&rt, 1, 1, g3.delivery_tag, true, true, 120).unwrap();
    let mut got = Vec::new();
    while let Some(g) = broker_settle::basic_get(&rt, 1, 1, "/", "q.fifo", true).unwrap() {
        got.push(g.msg.body);
    }
    assert_eq!(got, vec![b"m1".to_vec(), b"m2".to_vec(), b"m3".to_vec(), b"m4".to_vec()]);
}

#[test]
fn tx_commit_batch_and_nack_multiple_dlx_survive_recovery() {
    use super::broker_store;
    let sh = shared_with(test_config());
    let port = crate::state::storage_port(&sh);
    let rt = broker::new_runtime(port.clone());
    broker::open_channel(&rt, 1, 1, "/", 131_072);
    broker::declare_exchange(&rt, "/", "ex.dlx", "direct", false, true, false, false).unwrap();
    broker::declare_queue(&rt, "/", "q.dlx", false, true, false, false, 1, &FieldTable::new()).unwrap();
    broker::bind_queue(&rt, "/", "q.dlx", "ex.dlx", "dead", &FieldTable::new()).unwrap();

    let mut qargs = FieldTable::new();
    qargs.insert("x-dead-letter-exchange".into(), FieldValue::LongString(b"ex.dlx".to_vec()));
    qargs.insert("x-dead-letter-routing-key".into(), FieldValue::LongString(b"dead".to_vec()));
    broker::declare_queue(&rt, "/", "q.src", false, true, false, false, 1, &qargs).unwrap();

    // 1. Atomic 100-msg durable Tx.Commit
    broker::tx_select(&rt, 1, 1).unwrap();
    let persist = BasicProperties { delivery_mode: Some(2), ..BasicProperties::default() };
    for i in 0..100u32 {
        broker_deliver::publish_message(
            &rt,
            1,
            1,
            PublishInput {
                exchange: String::new(),
                routing_key: "q.src".into(),
                mandatory: false,
                props: persist.clone(),
                body: format!("tx-msg-{i:03}").into_bytes(),
            },
        )
        .unwrap();
    }
    broker_settle::tx_commit(&rt, 1, 1).unwrap();

    // Simulated cold recovery before consume must see all 100 messages in order
    let rec_src = broker_store::recover_queue_messages(&port, "/", "q.src");
    assert_eq!(rec_src.len(), 100);
    assert_eq!(rec_src[0].body, b"tx-msg-000");
    assert_eq!(rec_src[99].body, b"tx-msg-099");

    // 2. Consume all 100 without ack, then batch Nack(multiple=true, requeue=false) -> DLX
    broker::open_channel(&rt, 1, 2, "/", 131_072);
    let mut last_tag = 0u64;
    for _ in 0..100 {
        let g = broker_settle::basic_get(&rt, 1, 2, "/", "q.src", false).unwrap().unwrap();
        last_tag = g.delivery_tag;
    }
    broker_settle::basic_nack_or_reject(&rt, 1, 2, last_tag, true, false, 120).unwrap();

    // Verify source queue empty & DLX has all 100 messages with exact x-first-death headers + RPO=0 recovery
    assert!(broker_store::recover_queue_messages(&port, "/", "q.src").is_empty());
    let rec_dlx = broker_store::recover_queue_messages(&port, "/", "q.dlx");
    assert_eq!(rec_dlx.len(), 100);
    assert_eq!(rec_dlx[0].body, b"tx-msg-000");
    assert_eq!(rec_dlx[99].body, b"tx-msg-099");
    let hdrs = rec_dlx[0].props.headers.as_ref().expect("dlx headers");
    assert_eq!(hdrs.get("x-first-death-queue"), Some(&FieldValue::LongString(b"q.src".to_vec())));
    assert_eq!(hdrs.get("x-first-death-reason"), Some(&FieldValue::LongString(b"rejected".to_vec())));
}
