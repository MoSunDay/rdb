//! Kafka Wire deep benchmark against live `rdb standalone` (`12-2`):
//! - Batch sizes: 1 KB / 64 KB / 256 KB
//! - Compression codecs: None (0) / Gzip (1) / Snappy (2) / LZ4 (3)
//! - Idempotent Producer (`InitProducerId`, API 22)
//! - 1 / 8 / 32 partition fanout & Consumer Group offset roundtrip

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rdb::kafka::codec::compress_batch;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::pct_stats;

fn put_i16(o: &mut Vec<u8>, v: i16) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn put_i32(o: &mut Vec<u8>, v: i32) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn put_i64(o: &mut Vec<u8>, v: i64) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn put_str(o: &mut Vec<u8>, s: &str) {
    put_i16(o, s.len() as i16);
    o.extend_from_slice(s.as_bytes());
}
fn put_bytes(o: &mut Vec<u8>, b: &[u8]) {
    put_i32(o, b.len() as i32);
    o.extend_from_slice(b);
}

fn put_varint(o: &mut Vec<u8>, v: i64) {
    let mut u = ((v << 1) ^ (v >> 63)) as u64;
    while u >= 0x80 {
        o.push(((u as u8) & 0x7f) | 0x80);
        u >>= 7;
    }
    o.push(u as u8);
}

fn crc32c(data: &[u8]) -> u32 {
    let mut c: u32 = !0;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82f6_3b78
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn build_record_batch(
    codec: u8,
    n_recs: usize,
    val_len: usize,
    producer_id: i64,
    base_seq: i32,
) -> Vec<u8> {
    let payload = vec![b'K'; val_len];
    let mut raw_recs = Vec::with_capacity(n_recs * (val_len + 16));
    for i in 0..n_recs {
        let mut r = Vec::with_capacity(val_len + 12);
        r.push(0); // attributes
        put_varint(&mut r, 0);
        put_varint(&mut r, i as i64);
        put_varint(&mut r, -1); // null key
        put_varint(&mut r, payload.len() as i64);
        r.extend_from_slice(&payload);
        put_varint(&mut r, 0); // 0 headers
        put_varint(&mut raw_recs, r.len() as i64);
        raw_recs.extend_from_slice(&r);
    }
    let recs_wire = compress_batch(codec, &raw_recs).expect("compress kafka batch");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut body = Vec::with_capacity(64 + recs_wire.len());
    put_i16(&mut body, i16::from(codec & 0x7)); // attributes
    put_i32(&mut body, (n_recs.saturating_sub(1)) as i32); // lastOffsetDelta
    put_i64(&mut body, now_ms); // firstTimestamp
    put_i64(&mut body, now_ms); // maxTimestamp
    put_i64(&mut body, producer_id);
    put_i16(&mut body, if producer_id >= 0 { 0 } else { -1 }); // producerEpoch
    put_i32(&mut body, if producer_id >= 0 { base_seq } else { -1 });
    put_i32(&mut body, n_recs as i32);
    body.extend_from_slice(&recs_wire);

    let mut out = Vec::with_capacity(24 + body.len());
    put_i64(&mut out, 0); // baseOffset
    put_i32(&mut out, (4 + 1 + 4 + body.len()) as i32); // batchLength
    put_i32(&mut out, 0); // partitionLeaderEpoch
    out.push(2); // magic v2
    put_i32(&mut out, crc32c(&body) as i32);
    out.extend_from_slice(&body);
    out
}

fn frame_req(api: i16, ver: i16, corr: i32, body: &[u8]) -> Vec<u8> {
    let cid = "rdb-12-2";
    let mut f = Vec::with_capacity(14 + cid.len() + body.len());
    let total = (2 + 2 + 4 + 2 + cid.len() + body.len()) as i32;
    put_i32(&mut f, total);
    put_i16(&mut f, api);
    put_i16(&mut f, ver);
    put_i32(&mut f, corr);
    put_str(&mut f, cid);
    f.extend_from_slice(body);
    f
}

async fn kafka_rpc(s: &mut TcpStream, api: i16, ver: i16, corr: i32, body: &[u8]) -> Vec<u8> {
    let req = frame_req(api, ver, corr, body);
    s.write_all(&req).await.unwrap();
    let mut len_b = [0u8; 4];
    s.read_exact(&mut len_b).await.unwrap();
    let ln = i32::from_be_bytes(len_b) as usize;
    let mut resp = vec![0u8; ln];
    s.read_exact(&mut resp).await.unwrap();
    resp
}

async fn connect_kafka(addr: &str, token: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let _ = s.set_nodelay(true);
    if !token.is_empty() {
        let mut hs = Vec::new();
        put_str(&mut hs, "PLAIN");
        let _ = kafka_rpc(&mut s, 17, 1, 1, &hs).await;
        let mut au = Vec::new();
        let plain = format!("\0guest\0{token}");
        put_bytes(&mut au, plain.as_bytes());
        let resp = kafka_rpc(&mut s, 36, 1, 2, &au).await;
        let err = i16::from_be_bytes([resp[4], resp[5]]);
        assert_eq!(err, 0, "kafka SASL auth failed: err={err}");
    }
    s
}

async fn create_topic(s: &mut TcpStream, corr: &mut i32, name: &str, parts: i32) {
    let mut b = Vec::new();
    put_i32(&mut b, 1); // 1 topic
    put_str(&mut b, name);
    put_i32(&mut b, parts);
    put_i16(&mut b, 1); // replication_factor
    put_i32(&mut b, 0); // assignments
    put_i32(&mut b, 0); // configs
    put_i32(&mut b, 5000); // timeout_ms
    *corr += 1;
    let _ = kafka_rpc(s, 19, 0, *corr, &b).await;
}

async fn init_producer_id(s: &mut TcpStream, corr: &mut i32) -> i64 {
    let mut b = Vec::new();
    put_i16(&mut b, -1); // nullable transactional_id = null
    put_i32(&mut b, 5000);
    *corr += 1;
    let resp = kafka_rpc(s, 22, 0, *corr, &b).await;
    // resp: corr(4) + throttle(4) + err(2) + producer_id(8) + epoch(2)
    let err = i16::from_be_bytes([resp[8], resp[9]]);
    assert_eq!(err, 0, "InitProducerId failed: err={err}");
    i64::from_be_bytes(resp[10..18].try_into().unwrap())
}

async fn send_produce(
    s: &mut TcpStream,
    corr: &mut i32,
    topic: &str,
    part: i32,
    batch: &[u8],
) -> i16 {
    let mut b = Vec::new();
    put_i16(&mut b, 1); // acks=1
    put_i32(&mut b, 5000);
    put_i32(&mut b, 1); // 1 topic
    put_str(&mut b, topic);
    put_i32(&mut b, 1); // 1 partition
    put_i32(&mut b, part);
    put_bytes(&mut b, batch);
    *corr += 1;
    let resp = kafka_rpc(s, 0, 2, *corr, &b).await;
    // Parse error_code for first topic/partition: corr(4)+topics_len(4)+tlen(2)+topic+parts_len(4)+part(4)+err(2)
    let off = 4 + 4 + 2 + topic.len() + 4 + 4;
    i16::from_be_bytes([resp[off], resp[off + 1]])
}

pub async fn run_kafka_suite(addr: &str, token: &str) -> Json {
    let mut s = connect_kafka(addr, token).await;
    let mut corr = 10i32;

    // 1. Batch sizes (1KB / 64KB / 256KB)
    let mut by_batch = serde_json::Map::new();
    for (label, n_recs, val_len, iters) in [
        ("1KB", 8usize, 128usize, 80u64),
        ("64KB", 64, 1024, 40),
        ("256KB", 64, 4096, 20),
    ] {
        let topic = format!("kbench_{label}");
        create_topic(&mut s, &mut corr, &topic, 1).await;
        let batch = build_record_batch(0, n_recs, val_len, -1, -1);
        let (mut lats, t0) = (Vec::with_capacity(iters as usize), Instant::now());
        for _ in 0..iters {
            let s0 = Instant::now();
            assert_eq!(send_produce(&mut s, &mut corr, &topic, 0, &batch).await, 0);
            lats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let total_mb = (iters as usize * n_recs * val_len) as f64 / (1024.0 * 1024.0);
        let mut st = pct_stats(lats, elapsed, iters * n_recs as u64, 0);
        st["mb_per_s"] = json!((total_mb / elapsed * 10.0).round() / 10.0);
        by_batch.insert(label.to_string(), st);
    }

    // 2. Compression codecs (None / Gzip / Snappy / LZ4) on 64KB batches
    let mut by_codec = serde_json::Map::new();
    for (cname, cid) in [("none", 0u8), ("gzip", 1), ("snappy", 2), ("lz4", 3)] {
        let topic = format!("kcomp_{cname}");
        create_topic(&mut s, &mut corr, &topic, 1).await;
        let batch = build_record_batch(cid, 64, 1024, -1, -1);
        let (mut lats, t0) = (Vec::with_capacity(30), Instant::now());
        for _ in 0..30 {
            let s0 = Instant::now();
            assert_eq!(send_produce(&mut s, &mut corr, &topic, 0, &batch).await, 0);
            lats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let mut st = pct_stats(lats, t0.elapsed().as_secs_f64(), 30 * 64, 0);
        st["wire_batch_bytes"] = json!(batch.len());
        by_codec.insert(cname.to_string(), st);
    }

    // 3. Idempotent producer (`InitProducerId` API 22) + 1 / 8 / 32 partition fanout
    let pid = init_producer_id(&mut s, &mut corr).await;
    assert!(pid > 0);
    let mut by_part = serde_json::Map::new();
    for nparts in [1i32, 8, 32] {
        let topic = format!("kpart_{nparts}");
        create_topic(&mut s, &mut corr, &topic, nparts).await;
        let (mut lats, t0) = (Vec::with_capacity(64), Instant::now());
        for i in 0..64i32 {
            let part = i % nparts;
            let seq = i / nparts;
            let batch = build_record_batch(0, 16, 256, pid, seq * 16);
            let s0 = Instant::now();
            assert_eq!(
                send_produce(&mut s, &mut corr, &topic, part, &batch).await,
                0
            );
            lats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        by_part.insert(
            format!("p{nparts}"),
            pct_stats(lats, t0.elapsed().as_secs_f64(), 64 * 16, 0),
        );
    }

    // 4. Consumer group OffsetCommit (API 8) + OffsetFetch (API 9) roundtrip
    let mut cg_lats = Vec::with_capacity(20);
    let cg_t0 = Instant::now();
    for i in 0..20i64 {
        let s0 = Instant::now();
        let mut oc = Vec::new();
        put_str(&mut oc, "grp_12_2");
        put_i32(&mut oc, 1);
        put_str(&mut oc, "kpart_1");
        put_i32(&mut oc, 1);
        put_i32(&mut oc, 0);
        put_i64(&mut oc, i + 1);
        put_str(&mut oc, "");
        corr += 1;
        let _ = kafka_rpc(&mut s, 8, 0, corr, &oc).await;
        let mut of = Vec::new();
        put_str(&mut of, "grp_12_2");
        put_i32(&mut of, 1);
        put_str(&mut of, "kpart_1");
        put_i32(&mut of, 1);
        put_i32(&mut of, 0);
        corr += 1;
        let _ = kafka_rpc(&mut s, 9, 1, corr, &of).await;
        cg_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }

    json!({
        "batch_sizes": by_batch,
        "compression_codecs_64kb": by_codec,
        "idempotent_producer_id": pid,
        "partition_fanout_idempotent": by_part,
        "consumer_group_offset_commit_fetch": pct_stats(cg_lats, cg_t0.elapsed().as_secs_f64(), 20, 0),
    })
}
