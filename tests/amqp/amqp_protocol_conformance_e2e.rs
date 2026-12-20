//! 04-4 RabbitMQ / AMQP 0-9-1 conformance E2E tests against the real `rdb` binary
//! using the official Rust `lapin` v4 client (auth, vhost, 4 exchange types, 404/406).

use lapin::options::*;
use lapin::types::{AMQPValue, FieldTable, LongString};
use lapin::{BasicProperties, Connection, ConnectionProperties, ExchangeKind};

use crate::fixture::{amqp_uri, spawn_amqp_node, wait_accepting, AMQP_TOKEN};

#[tokio::test]
async fn lapin_auth_vhost_and_all_four_exchange_types() {
    let dir = std::env::temp_dir().join(format!("rdb-amqp-route-{}", std::process::id()));
    let mut node = spawn_amqp_node(&dir, AMQP_TOKEN);
    let addr = node.amqp.clone();
    wait_accepting(&addr, &mut node).await;

    // Wrong password -> 403 ACCESS_REFUSED.
    let bad = Connection::connect(
        &amqp_uri(&addr, "wrong", "/"),
        ConnectionProperties::default(),
    )
    .await;
    assert!(bad.is_err(), "wrong password must be refused");

    let conn = Connection::connect(
        &amqp_uri(&addr, AMQP_TOKEN, "app"),
        ConnectionProperties::default(),
    )
    .await
    .expect("lapin connect vhost=app");
    let ch = conn.create_channel().await.unwrap();

    // 1. Default "" exchange direct-to-queue.
    ch.queue_declare(
        "q.default".into(),
        QueueDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.basic_publish(
        "".into(),
        "q.default".into(),
        BasicPublishOptions::default(),
        b"def-msg",
        BasicProperties::default(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    let got = ch
        .basic_get("q.default".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.data, b"def-msg");

    // 2. Direct & Fanout exchanges.
    ch.exchange_declare(
        "ex.direct".into(),
        ExchangeKind::Direct,
        ExchangeDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.exchange_declare(
        "ex.fanout".into(),
        ExchangeKind::Fanout,
        ExchangeDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    for q in ["q.d1", "q.f1", "q.f2"] {
        ch.queue_declare(
            q.into(),
            QueueDeclareOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
    }
    ch.queue_bind(
        "q.d1".into(),
        "ex.direct".into(),
        "rk.ok".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.f1".into(),
        "ex.fanout".into(),
        "".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.f2".into(),
        "ex.fanout".into(),
        "".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.basic_publish(
        "ex.direct".into(),
        "rk.ok".into(),
        BasicPublishOptions::default(),
        b"d-ok",
        BasicProperties::default(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    ch.basic_publish(
        "ex.fanout".into(),
        "ignored".into(),
        BasicPublishOptions::default(),
        b"f-all",
        BasicProperties::default(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        ch.basic_get("q.d1".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"d-ok"
    );
    assert_eq!(
        ch.basic_get("q.f1".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"f-all"
    );
    assert_eq!(
        ch.basic_get("q.f2".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"f-all"
    );

    // 3. Topic exchange (* and # wildcards).
    ch.exchange_declare(
        "ex.topic".into(),
        ExchangeKind::Topic,
        ExchangeDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.t1".into(),
        QueueDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.t2".into(),
        QueueDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.t1".into(),
        "ex.topic".into(),
        "*.orange.*".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.t2".into(),
        "ex.topic".into(),
        "lazy.#".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.basic_publish(
        "ex.topic".into(),
        "quick.orange.rabbit".into(),
        BasicPublishOptions::default(),
        b"t1",
        BasicProperties::default(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    ch.basic_publish(
        "ex.topic".into(),
        "lazy.brown.fox".into(),
        BasicPublishOptions::default(),
        b"t2",
        BasicProperties::default(),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    assert_eq!(
        ch.basic_get("q.t1".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"t1"
    );
    assert_eq!(
        ch.basic_get("q.t2".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"t2"
    );

    // 4. Headers exchange (x-match=all and x-match=any).
    ch.exchange_declare(
        "ex.hdr".into(),
        ExchangeKind::Headers,
        ExchangeDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.hall".into(),
        QueueDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.hany".into(),
        QueueDeclareOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();
    let mut b_all = FieldTable::default();
    b_all.insert(
        "x-match".into(),
        AMQPValue::LongString(LongString::from("all")),
    );
    b_all.insert("fmt".into(), AMQPValue::LongString(LongString::from("pdf")));
    b_all.insert(
        "kind".into(),
        AMQPValue::LongString(LongString::from("inv")),
    );
    let mut b_any = FieldTable::default();
    b_any.insert(
        "x-match".into(),
        AMQPValue::LongString(LongString::from("any")),
    );
    b_any.insert("fmt".into(), AMQPValue::LongString(LongString::from("pdf")));
    b_any.insert(
        "kind".into(),
        AMQPValue::LongString(LongString::from("inv")),
    );
    ch.queue_bind(
        "q.hall".into(),
        "ex.hdr".into(),
        "".into(),
        QueueBindOptions::default(),
        b_all,
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.hany".into(),
        "ex.hdr".into(),
        "".into(),
        QueueBindOptions::default(),
        b_any,
    )
    .await
    .unwrap();
    let mut h1 = FieldTable::default();
    h1.insert("fmt".into(), AMQPValue::LongString(LongString::from("pdf")));
    ch.basic_publish(
        "ex.hdr".into(),
        "".into(),
        BasicPublishOptions::default(),
        b"only-any",
        BasicProperties::default().with_headers(h1),
    )
    .await
    .unwrap()
    .await
    .unwrap();
    assert!(ch
        .basic_get("q.hall".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        ch.basic_get("q.hany".into(), BasicGetOptions { no_ack: true })
            .await
            .unwrap()
            .unwrap()
            .data,
        b"only-any"
    );

    // 5. Vhost isolation: vhost "other" cannot see "q.default" from vhost "app" (404 NOT_FOUND).
    let conn2 = Connection::connect(
        &amqp_uri(&addr, AMQP_TOKEN, "other"),
        ConnectionProperties::default(),
    )
    .await
    .unwrap();
    let ch2 = conn2.create_channel().await.unwrap();
    let missing = ch2
        .queue_declare(
            "q.default".into(),
            QueueDeclareOptions {
                passive: true,
                ..Default::default()
            },
            FieldTable::default(),
        )
        .await;
    assert!(
        missing.is_err(),
        "vhost isolation must reject passive declare with 404"
    );

    // 6. Conflicting re-declare triggers 406 PRECONDITION_FAILED on channel.
    let ch3 = conn.create_channel().await.unwrap();
    let conflict = ch3
        .queue_declare(
            "q.default".into(),
            QueueDeclareOptions {
                durable: true,
                ..Default::default()
            },
            FieldTable::default(),
        )
        .await;
    assert!(
        conflict.is_err(),
        "conflicting durable flag must fail with 406"
    );
    conn.close(200, "OK".into()).await.unwrap();
    conn2.close(200, "OK".into()).await.unwrap();
}
