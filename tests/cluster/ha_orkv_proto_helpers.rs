//! Real multi-protocol wire clients and 3-node `OrkvNativeCluster` process
//! helpers for `ha_orkv_all_protocols_e2e` (`06-2`).

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use lapin::options::{
    BasicGetOptions, BasicPublishOptions, ConfirmSelectOptions, QueueDeclareOptions,
};
use lapin::types::FieldTable;
use lapin::{BasicProperties, Connection, ConnectionProperties};
use mysql_async::prelude::Queryable;
use mysql_async::{OptsBuilder, Pool};
use rdb::kafka::frame::{put_array_len, put_i16, put_i32, put_i64, put_string};
use rdb::kafka::record::{build_batch, BatchRecord};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common::{cmd_one_shot, contains_bytes};

pub const CLUSTER_TOKEN: &str = "orkv-native-ha-token";

pub struct OrkvClusterNode {
    pub node_id: u64,
    pub base_port: u16,
    pub cfg_path: PathBuf,
    pub stderr_path: PathBuf,
    pub child: Option<Child>,
}

impl OrkvClusterNode {
    pub fn addr(&self, off: u16) -> String {
        format!("127.0.0.1:{}", self.base_port + off)
    }
    pub fn hrana_url(&self) -> String {
        format!("http://{}", self.addr(11))
    }
    pub fn kill_sigkill(&mut self) {
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
    pub fn stderr_tail(&self) -> String {
        let raw = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
        raw[raw.len().saturating_sub(3000)..].to_string()
    }
    pub fn spawn(&mut self) {
        let bin = env!("CARGO_BIN_EXE_rdb");
        let stderr_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.stderr_path)
            .expect("open stderr");
        let child = Command::new(bin)
            .arg("-config")
            .arg(&self.cfg_path)
            .env("RDB_WORKER_THREADS", "2")
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn rdb orkv native cluster node");
        self.child = Some(child);
    }
}

impl Drop for OrkvClusterNode {
    fn drop(&mut self) {
        self.kill_sigkill();
    }
}

pub fn pick_port_blocks(count: usize, stride: u16) -> Vec<u16> {
    let mut held = Vec::new();
    let mut bases = Vec::with_capacity(count);
    for base in (21000u16..58000).step_by(stride as usize) {
        let mut block = Vec::with_capacity(stride as usize);
        if (0..stride).all(|off| {
            TcpListener::bind(("127.0.0.1", base + off))
                .map(|l| block.push(l))
                .is_ok()
        }) {
            held.extend(block);
            bases.push(base);
            if bases.len() == count {
                drop(held);
                return bases;
            }
        }
    }
    panic!("no {count} disjoint {stride}-port blocks");
}

pub fn write_node_yaml(
    dir: &Path,
    node_id: u64,
    base_port: u16,
    peers: &[String],
    initial_leader_id: u64,
) -> PathBuf {
    let at = |off: u16| format!("127.0.0.1:{}", base_port + off);
    let peers_yaml: String = peers
        .iter()
        .map(|p| format!("  - \"{p}\""))
        .collect::<Vec<_>>()
        .join("\n");
    let yaml = format!(
        "store_path: \"{}\"\n\
         bind: \"{}\"\n\
         monitor_addr: \"{}\"\n\
         raft_http_bind_address: \"{}\"\n\
         raft_token: \"{CLUSTER_TOKEN}\"\n\
         mysql_bind: \"{}\"\n\
         mysql_user: \"root\"\n\
         mysql_password: \"{CLUSTER_TOKEN}\"\n\
         kafka_bind: \"{}\"\n\
         es_bind: \"{}\"\n\
         es_token: \"{CLUSTER_TOKEN}\"\n\
         hrana_bind: \"{}\"\n\
         hrana_token: \"{CLUSTER_TOKEN}\"\n\
         pg_bind: \"{}\"\n\
         pg_password: \"{CLUSTER_TOKEN}\"\n\
         amqp_bind: \"{}\"\n\
         amqp_token: \"{CLUSTER_TOKEN}\"\n\
         cluster_mode: \"native_cluster\"\n\
         keyspace_layout: \"ordered_native\"\n\
         orkv_node_id: {node_id}\n\
         orkv_repl_bind: \"{}\"\n\
         repl_mode: \"semi_sync_quorum_mem\"\n\
         read_preference: \"leader\"\n\
         io_rate_limit_mbps: 128\n\
         orkv_leader_id: {initial_leader_id}\n\
         orkv_lease_ms: 2000\n\
         region_peers:\n\
         {peers_yaml}\n",
        dir.display(),
        at(0),
        at(2),
        at(3),
        at(5),
        at(7),
        at(9),
        at(11),
        at(12),
        at(13),
        at(1),
    );
    let cfg_path = dir.join(format!("node{node_id}.yml"));
    std::fs::write(&cfg_path, yaml).expect("write yaml");
    cfg_path
}

pub async fn wait_node_ready(n: &mut OrkvClusterNode, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(Ok(Some(st))) = n.child.as_mut().map(Child::try_wait) {
            panic!(
                "node {} exited early ({st}):\n{}",
                n.node_id,
                n.stderr_tail()
            );
        }
        let r = cmd_one_shot(&n.addr(0), CLUSTER_TOKEN, &[b"PING"]).await;
        let (st, rbody) = http_req(&n.addr(3), "GET", "/readyz", None, None).await;
        if contains_bytes(&r, b"PONG") && st.contains("200") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "node {} not ready within {secs}s (resp={:?}, http={st:?} {rbody:?}):\n{}",
            n.node_id,
            String::from_utf8_lossy(&r),
            n.stderr_tail()
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

pub async fn http_req(
    addr: &str,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> (String, String) {
    let Ok(mut sock) = TcpStream::connect(addr).await else {
        return ("<CONN-ERR>".into(), String::new());
    };
    let auth = bearer.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let (payload, ctype) = body.map_or(("", ""), |b| (b, "Content-Type: application/json\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}{ctype}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    if sock.write_all(req.as_bytes()).await.is_err() {
        return ("<WRITE-ERR>".into(), String::new());
    }
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(6), sock.read_to_end(&mut buf)).await;
    let raw = String::from_utf8_lossy(&buf);
    let status = raw.lines().next().unwrap_or("").to_string();
    let body = raw
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_string();
    (status, body)
}

pub async fn mysql_exec(addr: &str, sql: &str) -> Result<Vec<(i64, String)>, String> {
    let (host, port_s) = addr.rsplit_once(':').unwrap();
    let port: u16 = port_s.parse().unwrap();
    let opts = OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(port)
        .user(Some("root"))
        .pass(Some(CLUSTER_TOKEN))
        .db_name(Some("rdb"));
    let pool = Pool::new(opts);
    let mut conn = pool.get_conn().await.map_err(|e| e.to_string())?;
    let rows = if sql.trim_start().to_ascii_uppercase().starts_with("SELECT") {
        conn.query(sql).await.map_err(|e| e.to_string())?
    } else {
        conn.query_drop(sql).await.map_err(|e| e.to_string())?;
        Vec::new()
    };
    drop(conn);
    let _ = pool.disconnect().await;
    Ok(rows)
}

pub async fn pgwire_simple_query(addr: &str, sql: &str) -> Result<Vec<u8>, String> {
    let mut sock = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let params = b"user\0root\0database\0rdb\0\0";
    let mut startup = ((8 + params.len()) as i32).to_be_bytes().to_vec();
    startup.extend_from_slice(&196608i32.to_be_bytes());
    startup.extend_from_slice(params);
    sock.write_all(&startup).await.map_err(|e| e.to_string())?;

    let _ = pg_read_msg(&mut sock).await?;
    pg_write_cstr(&mut sock, b'p', CLUSTER_TOKEN).await?;
    loop {
        let (tag, body) = pg_read_msg(&mut sock).await?;
        if tag == b'E' {
            return Err(String::from_utf8_lossy(&body).into_owned());
        }
        if tag == b'Z' {
            break;
        }
    }
    pg_write_cstr(&mut sock, b'Q', sql).await?;
    let mut out = Vec::new();
    loop {
        let (tag, body) = pg_read_msg(&mut sock).await?;
        out.push(tag);
        out.extend_from_slice(&body);
        if tag == b'Z' {
            break;
        }
    }
    Ok(out)
}

async fn kafka_round(addr: &str, api: i16, ver: i16, corr: i32, body: &[u8]) -> Vec<u8> {
    let mut sock = TcpStream::connect(addr).await.expect("connect kafka");
    let mut req = Vec::new();
    put_i16(&mut req, api);
    put_i16(&mut req, ver);
    put_i32(&mut req, corr);
    put_i16(&mut req, -1);
    req.extend_from_slice(body);
    let mut framed = (req.len() as i32).to_be_bytes().to_vec();
    framed.extend_from_slice(&req);
    sock.write_all(&framed).await.expect("write kafka");
    let mut lb = [0u8; 4];
    sock.read_exact(&mut lb).await.expect("read kafka len");
    let len = i32::from_be_bytes(lb) as usize;
    let mut payload = vec![0u8; len];
    sock.read_exact(&mut payload)
        .await
        .expect("read kafka body");
    payload
}

pub async fn kafka_produce(addr: &str, topic: &str, key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut ct = Vec::new();
    put_array_len(&mut ct, 1);
    put_string(&mut ct, topic);
    put_i32(&mut ct, 1);
    put_i16(&mut ct, 1);
    put_array_len(&mut ct, 0);
    put_array_len(&mut ct, 0);
    put_i32(&mut ct, 5_000);
    let _ = kafka_round(addr, 19, 0, 100, &ct).await;
    let rec = BatchRecord {
        key: Some(key),
        value: Some(val),
        headers: Vec::new(),
        timestamp_delta: 0,
    };
    let batch = build_batch(0, 1_700_000_000_000, &[rec]);
    let mut body = Vec::new();
    put_i16(&mut body, -1); // acks=-1
    put_i32(&mut body, 5_000);
    put_array_len(&mut body, 1);
    put_string(&mut body, topic);
    put_array_len(&mut body, 1);
    put_i32(&mut body, 0);
    put_i32(&mut body, batch.len() as i32);
    body.extend_from_slice(&batch);
    kafka_round(addr, 0, 2, 101, &body).await
}

pub async fn kafka_fetch(addr: &str, topic: &str, offset: i64) -> Vec<u8> {
    let mut body = Vec::new();
    put_i32(&mut body, -1);
    put_i32(&mut body, 200);
    put_i32(&mut body, 1);
    put_array_len(&mut body, 1);
    put_string(&mut body, topic);
    put_array_len(&mut body, 1);
    put_i32(&mut body, 0);
    put_i64(&mut body, offset);
    put_i32(&mut body, 65_536);
    kafka_round(addr, 1, 0, 102, &body).await
}

pub async fn amqp_publish_durable(addr: &str, queue: &str, body: &[u8]) {
    let uri = format!("amqp://guest:{CLUSTER_TOKEN}@{addr}/%2f");
    let conn = Connection::connect(&uri, ConnectionProperties::default())
        .await
        .unwrap();
    let ch = conn.create_channel().await.unwrap();
    ch.confirm_select(ConfirmSelectOptions::default())
        .await
        .unwrap();
    let q_opts = QueueDeclareOptions {
        durable: true,
        ..Default::default()
    };
    ch.queue_declare(queue.into(), q_opts, FieldTable::default())
        .await
        .unwrap();
    ch.basic_publish(
        "".into(),
        queue.into(),
        BasicPublishOptions::default(),
        body,
        BasicProperties::default().with_delivery_mode(2),
    )
    .await
    .expect("basic publish")
    .await
    .expect("publish confirm");
    let _ = conn.close(200, "done".into()).await;
}

pub async fn amqp_get_one(addr: &str, queue: &str) -> Option<Vec<u8>> {
    let uri = format!("amqp://guest:{CLUSTER_TOKEN}@{addr}/%2f");
    let conn = Connection::connect(&uri, ConnectionProperties::default())
        .await
        .expect("amqp connect");
    let ch = conn.create_channel().await.expect("amqp channel");
    let got = ch
        .basic_get(queue.into(), BasicGetOptions { no_ack: true })
        .await
        .expect("basic get")
        .map(|d| d.data.clone());
    let _ = conn.close(200, "done".into()).await;
    got
}

async fn pg_read_msg(sock: &mut TcpStream) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 5];
    sock.read_exact(&mut hdr).await.map_err(|e| e.to_string())?;
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut body = vec![0u8; len.saturating_sub(4)];
    sock.read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    Ok((hdr[0], body))
}

async fn pg_write_cstr(sock: &mut TcpStream, tag: u8, s: &str) -> Result<(), String> {
    let mut msg = Vec::with_capacity(6 + s.len());
    msg.push(tag);
    msg.extend_from_slice(&((5 + s.len()) as i32).to_be_bytes());
    msg.extend_from_slice(s.as_bytes());
    msg.push(0);
    sock.write_all(&msg).await.map_err(|e| e.to_string())
}
