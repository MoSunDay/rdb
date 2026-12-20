//! Wire request/response helpers for `04-3` Kafka protocol conformance E2E tests.

use super::{kafka_req, kafka_round};
use rdb::kafka::frame::{
    put_array_len, put_bool, put_bytes, put_i16, put_i32, put_i64, put_i8, put_nullable_string,
    put_string, Reader,
};
use rdb::kafka::record::BatchRecord;
use rdb::kafka::{
    API_KEY_CREATE_TOPICS, API_KEY_DELETE_RECORDS, API_KEY_FETCH, API_KEY_INIT_PRODUCER_ID,
    API_KEY_LIST_OFFSETS, API_KEY_PRODUCE,
};
use tokio::net::TcpStream;

pub async fn call_classic(
    sock: &mut TcpStream,
    api_key: i16,
    version: i16,
    corr: i32,
    body: &[u8],
) -> Vec<u8> {
    let raw = kafka_round(sock, &kafka_req(api_key, version, corr, false, body)).await;
    assert_eq!(i32::from_be_bytes(raw[..4].try_into().unwrap()), corr);
    raw[4..].to_vec()
}

pub fn mk_rec<'a>(dt: i64, k: Option<&'a [u8]>, v: Option<&'a [u8]>) -> BatchRecord<'a> {
    BatchRecord {
        timestamp_delta: dt,
        key: k,
        value: v,
        headers: vec![],
    }
}

pub async fn produce_raw(
    sock: &mut TcpStream,
    corr: i32,
    acks: i16,
    topic: &str,
    part: i32,
    batch: &[u8],
) -> (i16, i64) {
    let mut b = Vec::new();
    put_i16(&mut b, acks);
    put_i32(&mut b, 5_000);
    put_array_len(&mut b, 1);
    put_string(&mut b, topic);
    put_array_len(&mut b, 1);
    put_i32(&mut b, part);
    put_bytes(&mut b, batch);
    let resp = call_classic(sock, API_KEY_PRODUCE, 2, corr, &b).await;
    let mut r = Reader::new(&resp);
    assert_eq!(r.array_len(), Some(Some(1)));
    let _ = r.string().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(part));
    (r.i16().unwrap(), r.i64().unwrap())
}

pub async fn fetch_v5(
    sock: &mut TcpStream,
    corr: i32,
    topic: &str,
    part: i32,
    offset: i64,
) -> (i16, i64, i64, Vec<u8>) {
    let mut b = Vec::new();
    put_i32(&mut b, -1); // replica_id
    put_i32(&mut b, 0); // max_wait_ms
    put_i32(&mut b, 1); // min_bytes
    put_i32(&mut b, 1_048_576); // max_bytes (v3+)
    put_i8(&mut b, 0); // isolation_level (v4+)
    put_array_len(&mut b, 1);
    put_string(&mut b, topic);
    put_array_len(&mut b, 1);
    put_i32(&mut b, part);
    put_i64(&mut b, offset);
    put_i64(&mut b, -1); // log_start_offset (v5+)
    put_i32(&mut b, 1_048_576);
    let resp = call_classic(sock, API_KEY_FETCH, 5, corr, &b).await;
    let mut r = Reader::new(&resp);
    let _throttle = r.i32().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    let _ = r.string().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(part));
    let err = r.i16().unwrap();
    let hwm = r.i64().unwrap();
    let _lso = r.i64().unwrap();
    let log_start = r.i64().unwrap();
    let _aborted = r.array_len().unwrap();
    let raw = r.bytes().unwrap().unwrap_or(&[]).to_vec();
    (err, hwm, log_start, raw)
}

pub async fn list_offset_v1(
    sock: &mut TcpStream,
    corr: i32,
    topic: &str,
    part: i32,
    ts: i64,
) -> (i16, i64) {
    let mut b = Vec::new();
    put_i32(&mut b, -1);
    put_array_len(&mut b, 1);
    put_string(&mut b, topic);
    put_array_len(&mut b, 1);
    put_i32(&mut b, part);
    put_i64(&mut b, ts);
    let resp = call_classic(sock, API_KEY_LIST_OFFSETS, 1, corr, &b).await;
    let mut r = Reader::new(&resp);
    assert_eq!(r.array_len(), Some(Some(1)));
    let _ = r.string().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(part));
    let err = r.i16().unwrap();
    let _ts = r.i64().unwrap();
    (err, r.i64().unwrap())
}

pub async fn delete_records(
    sock: &mut TcpStream,
    corr: i32,
    topic: &str,
    part: i32,
    offset: i64,
) -> (i64, i16) {
    let mut b = Vec::new();
    put_array_len(&mut b, 1);
    put_string(&mut b, topic);
    put_array_len(&mut b, 1);
    put_i32(&mut b, part);
    put_i64(&mut b, offset);
    put_i32(&mut b, 5_000);
    let resp = call_classic(sock, API_KEY_DELETE_RECORDS, 1, corr, &b).await;
    let mut r = Reader::new(&resp);
    let _throttle = r.i32().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    let _ = r.string().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    assert_eq!(r.i32(), Some(part));
    (r.i64().unwrap(), r.i16().unwrap())
}

pub async fn init_producer_id(
    sock: &mut TcpStream,
    corr: i32,
    tx_id: Option<&str>,
    timeout_ms: i32,
) -> (i16, i64, i16) {
    let mut b = Vec::new();
    put_nullable_string(&mut b, tx_id);
    put_i32(&mut b, timeout_ms);
    let resp = call_classic(sock, API_KEY_INIT_PRODUCER_ID, 1, corr, &b).await;
    let mut r = Reader::new(&resp);
    let _throttle = r.i32().unwrap();
    (r.i16().unwrap(), r.i64().unwrap(), r.i16().unwrap())
}

pub async fn create_topic_with_compression(
    sock: &mut TcpStream,
    corr: i32,
    name: &str,
    comp: &str,
) -> i16 {
    let mut b = Vec::new();
    put_array_len(&mut b, 1);
    put_string(&mut b, name);
    put_i32(&mut b, 1);
    put_i16(&mut b, 1);
    put_array_len(&mut b, 0); // assignments
    put_array_len(&mut b, 1); // configs
    put_string(&mut b, "compression.type");
    put_nullable_string(&mut b, Some(comp));
    put_i32(&mut b, 5_000);
    put_bool(&mut b, false);
    let resp = call_classic(sock, API_KEY_CREATE_TOPICS, 2, corr, &b).await;
    let mut r = Reader::new(&resp);
    let _throttle = r.i32().unwrap();
    assert_eq!(r.array_len(), Some(Some(1)));
    let _ = r.string().unwrap();
    r.i16().unwrap()
}
