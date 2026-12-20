//! 04-4 AMQP 0-9-1 disconnect redelivery, SIGKILL restart durability & raw wire guards E2E.

use lapin::options::*;
use lapin::types::FieldTable;
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties, ExchangeKind};
use rdb::amqp::codec::{encode_raw_frame, put_table, FieldTable as RdbTable, FieldValue as RdbVal};
use rdb::amqp::{FRAME_HEARTBEAT, PROTOCOL_HEADER, REPLY_ACCESS_REFUSED, REPLY_FRAME_ERROR};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::fixture::{amqp_uri, spawn_amqp_node, wait_accepting, AMQP_TOKEN};

#[tokio::test]
async fn lapin_disconnect_redelivery_restart_durability_and_wire_guards() {
    let dir = std::env::temp_dir().join(format!("rdb-amqp-dur-{}", std::process::id()));
    let mut node = spawn_amqp_node(&dir, AMQP_TOKEN);
    let addr = node.amqp.clone();
    wait_accepting(&addr, &mut node).await;

    let conn = Connection::connect(
        &amqp_uri(&addr, AMQP_TOKEN, "/"),
        ConnectionProperties::default(),
    )
    .await
    .unwrap();
    let ch = conn.create_channel().await.unwrap();
    ch.confirm_select(ConfirmSelectOptions::default())
        .await
        .unwrap();
    ch.exchange_declare(
        "ex.dur".into(),
        ExchangeKind::Direct,
        ExchangeDeclareOptions {
            durable: true,
            ..Default::default()
        },
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_declare(
        "q.dur".into(),
        QueueDeclareOptions {
            durable: true,
            ..Default::default()
        },
        FieldTable::default(),
    )
    .await
    .unwrap();
    ch.queue_bind(
        "q.dur".into(),
        "ex.dur".into(),
        "k".into(),
        QueueBindOptions::default(),
        FieldTable::default(),
    )
    .await
    .unwrap();

    for payload in [b"p1", b"p2", b"p3"] {
        let c = ch
            .basic_publish(
                "ex.dur".into(),
                "k".into(),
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

    // Consumer 1 reads p1 without ack and drops connection -> p1 redelivered to Consumer 2.
    {
        let c1 = Connection::connect(
            &amqp_uri(&addr, AMQP_TOKEN, "/"),
            ConnectionProperties::default(),
        )
        .await
        .unwrap();
        let ch1 = c1.create_channel().await.unwrap();
        let g1 = ch1
            .basic_get("q.dur".into(), BasicGetOptions { no_ack: false })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(g1.data, b"p1");
        assert!(!g1.redelivered);
        c1.close(200, "drop".into()).await.unwrap();
    }
    let g1_redel = ch
        .basic_get("q.dur".into(), BasicGetOptions { no_ack: false })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g1_redel.data, b"p1");
    assert!(
        g1_redel.redelivered,
        "unacked msg must be redelivered after close"
    );
    g1_redel.ack(BasicAckOptions::default()).await.unwrap();
    conn.close(200, "OK".into()).await.unwrap();

    // SIGKILL + respawn: durable exchange/queue/binding + surviving p2, p3 recover from LogPort.
    node.respawn();
    wait_accepting(&addr, &mut node).await;
    let conn2 = Connection::connect(
        &amqp_uri(&addr, AMQP_TOKEN, "/"),
        ConnectionProperties::default(),
    )
    .await
    .unwrap();
    let ch2 = conn2.create_channel().await.unwrap();
    let p2 = ch2
        .basic_get("q.dur".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .unwrap();
    let p3 = ch2
        .basic_get("q.dur".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (p2.data.as_slice(), p3.data.as_slice()),
        (b"p2".as_slice(), b"p3".as_slice())
    );
    assert!(ch2
        .basic_get("q.dur".into(), BasicGetOptions { no_ack: true })
        .await
        .unwrap()
        .is_none());
    conn2.close(200, "OK".into()).await.unwrap();

    // Raw wire guard 1: invalid protocol header replies AMQP\0\0\9\1 and closes.
    let mut s = TcpStream::connect(&addr).await.unwrap();
    s.write_all(b"AMQP\x00\x00\x08\x00").await.unwrap();
    let mut reply = [0u8; 8];
    s.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, PROTOCOL_HEADER);

    // Raw wire guard 2: bad 0xCE frame-end replies Connection.Close(501 FRAME_ERROR).
    let mut s2 = TcpStream::connect(&addr).await.unwrap();
    s2.write_all(&PROTOCOL_HEADER).await.unwrap();
    let mut hdr = [0u8; 7];
    s2.read_exact(&mut hdr).await.unwrap();
    let sz = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
    let mut skip = vec![0u8; sz + 1];
    s2.read_exact(&mut skip).await.unwrap();
    // Send valid AMQPLAIN StartOk with bad password -> 403 ACCESS_REFUSED.
    let mut bad_auth = RdbTable::new();
    bad_auth.insert("LOGIN".into(), RdbVal::LongString(b"guest".to_vec()));
    bad_auth.insert("PASSWORD".into(), RdbVal::LongString(b"nope".to_vec()));
    let mut raw_tbl = Vec::new();
    put_table(&mut raw_tbl, &bad_auth);
    let mut args = vec![0, 0, 0, 0]; // empty client_properties
    args.push(8);
    args.extend_from_slice(b"AMQPLAIN");
    args.extend_from_slice(&((raw_tbl.len() - 4) as u32).to_be_bytes());
    args.extend_from_slice(&raw_tbl[4..]);
    args.push(5);
    args.extend_from_slice(b"en_US");
    let mut start_ok = rdb::amqp::codec::encode_method_frame(0, 10, 11, &args);
    s2.write_all(&start_ok).await.unwrap();
    s2.read_exact(&mut hdr).await.unwrap();
    let sz = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
    let mut close_body = vec![0u8; sz + 1];
    s2.read_exact(&mut close_body).await.unwrap();
    let code = u16::from_be_bytes([close_body[4], close_body[5]]);
    assert_eq!(code, REPLY_ACCESS_REFUSED);

    // Bad frame-end (0x00 instead of 0xCE) -> 501 FRAME_ERROR.
    let mut s3 = TcpStream::connect(&addr).await.unwrap();
    s3.write_all(&PROTOCOL_HEADER).await.unwrap();
    s3.read_exact(&mut hdr).await.unwrap();
    let sz = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
    let mut skip3 = vec![0u8; sz + 1];
    s3.read_exact(&mut skip3).await.unwrap();
    let bad_end = encode_raw_frame(FRAME_HEARTBEAT, 0, &[]);
    start_ok.clear();
    start_ok.extend_from_slice(&bad_end);
    *start_ok.last_mut().unwrap() = 0x00;
    s3.write_all(&start_ok).await.unwrap();
    s3.read_exact(&mut hdr).await.unwrap();
    let sz3 = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
    let mut err_body = vec![0u8; sz3 + 1];
    s3.read_exact(&mut err_body).await.unwrap();
    assert_eq!(
        u16::from_be_bytes([err_body[4], err_body[5]]),
        REPLY_FRAME_ERROR
    );
}
