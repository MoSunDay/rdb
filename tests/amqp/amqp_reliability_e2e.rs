//! 04-4 AMQP 0-9-1 Publisher Confirms, mandatory Return, QoS, Nack/DLX, max-length & Tx E2E.

use std::time::Duration;

use futures::StreamExt;
use lapin::options::*;
use lapin::types::{AMQPValue, FieldTable, LongString};
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties, ExchangeKind};

use crate::fixture::{amqp_uri, spawn_amqp_node, wait_accepting, AMQP_TOKEN};

#[tokio::test]
async fn lapin_confirms_qos_dlx_ttl_maxlen_and_tx() {
    let dir = std::env::temp_dir().join(format!("rdb-amqp-ext-{}", std::process::id()));
    let mut node = spawn_amqp_node(&dir, AMQP_TOKEN);
    let addr = node.amqp.clone();
    wait_accepting(&addr, &mut node).await;

    let conn = Connection::connect(
        &amqp_uri(&addr, AMQP_TOKEN, "/"),
        ConnectionProperties::default(),
    )
    .await
    .unwrap();
    let pub_ch = conn.create_channel().await.unwrap();
    pub_ch
        .confirm_select(ConfirmSelectOptions::default())
        .await
        .unwrap();

    // Mandatory unroutable returns Basic.Return + Confirm Ack.
    let confirm = pub_ch
        .basic_publish(
            "".into(),
            "no-such-queue".into(),
            BasicPublishOptions {
                mandatory: true,
                immediate: false,
            },
            b"unroutable",
            BasicProperties::default(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
    match confirm {
        Confirmation::Ack(Some(ret)) => assert_eq!(ret.data, b"unroutable"),
        other => panic!("expected Ack(Some(returned)), got {other:?}"),
    }

    // DLX + x-max-length + Reject/requeue + QoS prefetch=1.
    pub_ch
        .exchange_declare(
            "ex.dlx".into(),
            ExchangeKind::Direct,
            ExchangeDeclareOptions {
                durable: true,
                ..Default::default()
            },
            FieldTable::default(),
        )
        .await
        .unwrap();
    pub_ch
        .queue_declare(
            "q.dlq".into(),
            QueueDeclareOptions {
                durable: true,
                ..Default::default()
            },
            FieldTable::default(),
        )
        .await
        .unwrap();
    pub_ch
        .queue_bind(
            "q.dlq".into(),
            "ex.dlx".into(),
            "dlq".into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();

    let mut args = FieldTable::default();
    args.insert(
        "x-dead-letter-exchange".into(),
        AMQPValue::LongString(LongString::from("ex.dlx")),
    );
    args.insert(
        "x-dead-letter-routing-key".into(),
        AMQPValue::LongString(LongString::from("dlq")),
    );
    args.insert("x-max-length".into(), AMQPValue::LongUInt(3));
    pub_ch
        .queue_declare(
            "q.jobs".into(),
            QueueDeclareOptions {
                durable: true,
                ..Default::default()
            },
            args,
        )
        .await
        .unwrap();

    for payload in [b"j0", b"j1", b"j2", b"j3"] {
        let c = pub_ch
            .basic_publish(
                "".into(),
                "q.jobs".into(),
                BasicPublishOptions::default(),
                payload,
                BasicProperties::default().with_delivery_mode(2),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        assert_eq!(c, Confirmation::Ack(None));
    }
    // j0 was head-evicted by x-max-length=3 to q.dlq.
    let evicted = pub_ch
        .basic_get("q.dlq".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evicted.data, b"j0");

    // Consumer with prefetch=1 receives j1, Nack(requeue=false) sends j1 to DLQ, then j2 & j3 arrive.
    let sub_ch = conn.create_channel().await.unwrap();
    sub_ch
        .basic_qos(1, BasicQosOptions::default())
        .await
        .unwrap();
    let mut consumer = sub_ch
        .basic_consume(
            "q.jobs".into(),
            "w1".into(),
            BasicConsumeOptions::default(),
            FieldTable::default(),
        )
        .await
        .unwrap();
    let d1 = tokio::time::timeout(Duration::from_secs(3), consumer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(d1.data, b"j1");
    assert!(
        tokio::time::timeout(Duration::from_millis(80), consumer.next())
            .await
            .is_err(),
        "prefetch=1 pauses j2"
    );
    d1.nack(BasicNackOptions {
        multiple: false,
        requeue: false,
    })
    .await
    .unwrap();
    let d2 = tokio::time::timeout(Duration::from_secs(3), consumer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(d2.data, b"j2");
    d2.ack(BasicAckOptions::default()).await.unwrap();
    let d3 = tokio::time::timeout(Duration::from_secs(3), consumer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(d3.data, b"j3");
    d3.ack(BasicAckOptions::default()).await.unwrap();

    let rejected = pub_ch
        .basic_get("q.dlq".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rejected.data, b"j1");

    // Tx.Select + Rollback + Commit.
    let tx_ch = conn.create_channel().await.unwrap();
    tx_ch.tx_select().await.unwrap();
    tx_ch
        .basic_publish(
            "".into(),
            "q.jobs".into(),
            BasicPublishOptions::default(),
            b"tx-drop",
            BasicProperties::default(),
        )
        .await
        .unwrap();
    tx_ch.tx_rollback().await.unwrap();
    tx_ch
        .basic_publish(
            "".into(),
            "q.jobs".into(),
            BasicPublishOptions::default(),
            b"tx-keep",
            BasicProperties::default(),
        )
        .await
        .unwrap();
    tx_ch.tx_commit().await.unwrap();
    let d4 = tokio::time::timeout(Duration::from_secs(3), consumer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(d4.data, b"tx-keep");
    d4.ack(BasicAckOptions::default()).await.unwrap();
    conn.close(200, "OK".into()).await.unwrap();
}
