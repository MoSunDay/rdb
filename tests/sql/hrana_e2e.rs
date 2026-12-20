//! End-to-end conformance tests for the Turso / libSQL Hrana HTTP v2 & v3
//! frontend (`POST /v2/pipeline`, `POST /v3/pipeline`, `GET /health`):
//! auth negative cases, 16 MiB body cap, Keep-Alive, positional/named params,
//! BLOB base64, F32_BLOB vector search, conditional batch, error shapes,
//! rotating baton concurrent MVCC isolation, and close-time rollback cleanup.

use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::common;

async fn http_raw(addr: &str, raw_req: &[u8]) -> (u16, String) {
    let mut sock = TcpStream::connect(addr).await.expect("connect hrana");
    sock.write_all(raw_req).await.expect("write req");
    let _ = sock.flush().await;
    read_one_http(&mut sock).await
}

async fn read_one_http(sock: &mut TcpStream) -> (u16, String) {
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp))
            .await
            .expect("http head timeout")
            .expect("http head read");
        assert!(n > 0, "eof before http head");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).expect("utf8 head");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let cl: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    let body_start = head_end + 4;
    while buf.len() < body_start + cl {
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp))
            .await
            .expect("http body timeout")
            .expect("http body read");
        assert!(n > 0, "eof before http body");
        buf.extend_from_slice(&tmp[..n]);
    }
    (
        status,
        String::from_utf8_lossy(&buf[body_start..body_start + cl]).into_owned(),
    )
}

async fn hrana_post(addr: &str, path: &str, token: Option<&str>, body: &Json) -> (u16, Json) {
    let bytes = serde_json::to_vec(body).unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let mut raw = head.into_bytes();
    raw.extend_from_slice(&bytes);
    let (status, text) = http_raw(addr, &raw).await;
    let json = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("bad json (status {status}): {e}: {text}"));
    (status, json)
}

async fn post_ok(addr: &str, path: &str, body: &Json) -> Json {
    let (st, resp) = hrana_post(addr, path, Some(common::TOKEN), body).await;
    assert_eq!(st, 200, "unexpected status {st}: {resp}");
    resp
}

async fn wait_hrana_ready(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(25);
    let req = b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    while Instant::now() < deadline {
        if let Ok(mut sock) = TcpStream::connect(addr).await {
            if sock.write_all(req).await.is_ok() {
                let (st, body) = read_one_http(&mut sock).await;
                if st == 200 && body.contains("\"ok\"") {
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    panic!("hrana endpoint {addr} did not become ready within 25s");
}

async fn wait_leader_sequence(addr: &str, sql: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let req = json!({ "requests": [{ "type": "sequence", "sql": sql }, { "type": "close" }] });
    loop {
        let resp = post_ok(addr, "/v2/pipeline", &req).await;
        if resp["results"][0]["type"] == "ok" {
            return;
        }
        let msg = resp["results"][0]["error"]["message"]
            .as_str()
            .unwrap_or("");
        assert!(
            Instant::now() < deadline && msg.contains("leader"),
            "sequence failed: {resp}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn vec_f32_b64(vals: &[f32]) -> String {
    let raw: Vec<u8> = vals.iter().flat_map(|f| f.to_le_bytes()).collect();
    rdb::sql::hrana::codec::base64_encode(&raw)
}

#[tokio::test]
async fn hrana_v2_v3_full_conformance_end_to_end() {
    let dir = std::env::temp_dir().join(format!("rdb-hrana-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let hrana_addr = common::free_addr();
    let extra = format!("keyspace_layout: ordered_native\nhrana_bind: {hrana_addr}\n");
    let mut node = common::spawn_node_yaml(&dir, 0, true, None, &extra);
    common::wait_resp_ready(&mut node, 25).await;
    wait_hrana_ready(&hrana_addr).await;

    // 1. Startup log, protocol probes, auth negative cases, and 16 MiB body cap.
    let stderr_log = std::fs::read_to_string(&node.stderr_path).unwrap_or_default();
    assert!(stderr_log.contains(&format!("[hrana] listening on {hrana_addr}")));
    let get_v2 = b"GET /v2 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let get_v3 = b"GET /v3 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(
        (
            http_raw(&hrana_addr, get_v2).await.0,
            http_raw(&hrana_addr, get_v3).await.0
        ),
        (200, 200)
    );

    let ping = json!({ "requests": [{ "type": "execute", "stmt": { "sql": "SELECT 1" } }, { "type": "close" }] });
    assert_eq!(
        hrana_post(&hrana_addr, "/v2/pipeline", None, &ping).await.0,
        401
    );
    assert_eq!(
        hrana_post(&hrana_addr, "/v2/pipeline", Some("wrong-token"), &ping)
            .await
            .0,
        401
    );
    let basic = b"POST /v3/pipeline HTTP/1.1\r\nHost: x\r\nAuthorization: Basic dGVzdDp0ZXN0\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    assert_eq!(http_raw(&hrana_addr, basic).await.0, 401);
    let big_head = format!(
        "POST /v2/pipeline HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Length: 16777217\r\nConnection: close\r\n\r\n",
        common::TOKEN
    );
    assert_eq!(http_raw(&hrana_addr, big_head.as_bytes()).await.0, 413);

    // 2. Sequence DDL, positional + named args, BLOB base64, store_sql/describe.
    wait_leader_sequence(
        &hrana_addr,
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, title TEXT NOT NULL, score DOUBLE, raw BLOB, UNIQUE KEY uq_title (title));
         CREATE TABLE emb (id BIGINT PRIMARY KEY, vec F32_BLOB(3) NOT NULL);",
    )
    .await;
    let raw_b64 = rdb::sql::hrana::codec::base64_encode(&[0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff]);
    let resp = post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({
            "requests": [
                {
                    "type": "execute",
                    "stmt": {
                        "sql": "INSERT INTO docs (id, title, score, raw) VALUES (?, :title, $score, @raw)",
                        "args": [{ "type": "integer", "value": "9007199254740993" }],
                        "named_args": [
                            { "name": "title", "value": { "type": "text", "value": "hrana-doc" } },
                            { "name": "$score", "value": { "type": "float", "value": 9.5 } },
                            { "name": "@raw", "value": { "type": "blob", "base64": raw_b64 } }
                        ]
                    }
                },
                { "type": "store_sql", "sql_id": 7, "sql": "SELECT id, title, score, raw FROM docs WHERE id = ?1" },
                { "type": "describe", "sql_id": 7 },
                { "type": "execute", "stmt": { "sql_id": 7, "args": [{ "type": "integer", "value": "9007199254740993" }] } },
                { "type": "close_sql", "sql_id": 7 },
                { "type": "close" }
            ]
        }),
    )
    .await;
    assert!(resp["baton"].is_null());
    assert_eq!(
        resp["results"][0]["response"]["result"]["affected_row_count"],
        1
    );
    assert_eq!(
        resp["results"][2]["response"]["result"]["is_readonly"],
        true
    );
    let row = &resp["results"][3]["response"]["result"]["rows"][0];
    assert_eq!(
        row[0],
        json!({ "type": "integer", "value": "9007199254740993" })
    );
    assert_eq!(row[1], json!({ "type": "text", "value": "hrana-doc" }));
    assert_eq!(row[2], json!({ "type": "float", "value": 9.5 }));
    assert_eq!(row[3], json!({ "type": "blob", "base64": raw_b64 }));

    // 3. Vector queries via vector32(...) AND direct F32_BLOB base64 parameter.
    let (v1_b64, v2_b64) = (vec_f32_b64(&[1.0, 0.0, 0.0]), vec_f32_b64(&[0.0, 1.0, 0.0]));
    let vresp = post_ok(
        &hrana_addr,
        "/v3/pipeline",
        &json!({
            "requests": [
                { "type": "execute", "stmt": { "sql": "INSERT INTO emb VALUES (1, vector32('[1,0,0]'))" } },
                { "type": "execute", "stmt": { "sql": "INSERT INTO emb VALUES (2, :v)", "named_args": [{ "name": "v", "value": { "type": "blob", "base64": v2_b64 } }] } },
                { "type": "execute", "stmt": { "sql": "SELECT id, vec, vector_extract(vec), vector_distance_cos(vec, vector32('[1,0,0]')) AS d FROM emb ORDER BY d ASC" } },
                { "type": "close" }
            ]
        }),
    )
    .await;
    let vrows = vresp["results"][2]["response"]["result"]["rows"]
        .as_array()
        .unwrap();
    assert_eq!(vrows.len(), 2);
    assert_eq!(
        (
            &vrows[0][0]["value"],
            &vrows[0][1]["base64"],
            &vrows[0][2]["value"]
        ),
        (&json!("1"), &json!(v1_b64), &json!("[1,0,0]"))
    );
    assert!(vrows[0][3]["value"].as_f64().unwrap().abs() < 1e-6);
    assert_eq!(
        (&vrows[1][0]["value"], &vrows[1][1]["base64"]),
        (&json!("2"), &json!(v2_b64))
    );
    assert!((vrows[1][3]["value"].as_f64().unwrap() - 1.0).abs() < 1e-6);

    // 4. Error handling + conditional batch (v3 !is_autocommit rollback on dup PK).
    let bresp = post_ok(
        &hrana_addr,
        "/v3/pipeline",
        &json!({
            "requests": [
                { "type": "execute", "stmt": { "sql": "SELEC BROKEN SYNTAX" } },
                {
                    "type": "batch",
                    "batch": {
                        "steps": [
                            { "stmt": { "sql": "BEGIN" } },
                            { "condition": { "type": "ok", "step": 0 }, "stmt": { "sql": "INSERT INTO docs (id, title) VALUES (50, 'rollback')" } },
                            { "condition": { "type": "ok", "step": 1 }, "stmt": { "sql": "INSERT INTO docs (id, title) VALUES (51, NULL)" } },
                            { "condition": { "type": "ok", "step": 2 }, "stmt": { "sql": "COMMIT" } },
                            { "condition": { "type": "not", "cond": { "type": "is_autocommit" } }, "stmt": { "sql": "ROLLBACK" } }
                        ]
                    }
                },
                { "type": "get_autocommit" },
                { "type": "execute", "stmt": { "sql": "SELECT count(*) FROM docs WHERE id = 50" } },
                { "type": "close" }
            ]
        }),
    )
    .await;
    assert_eq!(bresp["results"][0]["error"]["code"], "SQL_INPUT_ERROR");
    let batch = &bresp["results"][1]["response"]["result"];
    assert_eq!(batch["step_errors"][2]["code"], "SQLITE_CONSTRAINT_NOTNULL");
    assert!(batch["step_results"][3].is_null() && batch["step_results"][4].is_object());
    assert_eq!(bresp["results"][2]["response"]["is_autocommit"], true);
    assert_eq!(
        bresp["results"][3]["response"]["result"]["rows"][0][0]["value"],
        "0"
    );
    let dup = post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({ "requests": [{ "type": "execute", "stmt": { "sql": "INSERT INTO docs (id, title) VALUES (52, 'hrana-doc')" } }, { "type": "close" }] }),
    )
    .await;
    assert_eq!(
        dup["results"][0]["error"]["code"],
        "SQLITE_CONSTRAINT_UNIQUE"
    );

    // 5. Rotating baton MVCC isolation, stale baton rejection, close auto-rollback, Keep-Alive.
    let tx_open = post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({
            "requests": [
                { "type": "execute", "stmt": { "sql": "BEGIN" } },
                { "type": "execute", "stmt": { "sql": "INSERT INTO docs (id, title) VALUES (100, 'isolated')" } },
                { "type": "get_autocommit" }
            ]
        }),
    )
    .await;
    assert_eq!(tx_open["results"][2]["response"]["is_autocommit"], false);
    let b1 = tx_open["baton"].as_str().expect("baton 1").to_string();

    let reader_before = post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({ "requests": [{ "type": "execute", "stmt": { "sql": "SELECT count(*) FROM docs WHERE id = 100" } }, { "type": "close" }] }),
    )
    .await;
    assert_eq!(
        reader_before["results"][0]["response"]["result"]["rows"][0][0]["value"],
        "0"
    );

    let tx_commit = post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({ "baton": b1, "requests": [{ "type": "execute", "stmt": { "sql": "COMMIT" } }, { "type": "close" }] }),
    )
    .await;
    assert!(tx_commit["baton"].is_null());
    let (st_replay, replay_err) = hrana_post(
        &hrana_addr,
        "/v2/pipeline",
        Some(common::TOKEN),
        &json!({ "baton": b1, "requests": [{ "type": "close" }] }),
    )
    .await;
    assert_eq!(
        (st_replay, replay_err["code"].as_str()),
        (400, Some("STREAM_EXPIRED"))
    );

    post_ok(
        &hrana_addr,
        "/v2/pipeline",
        &json!({
            "requests": [
                { "type": "execute", "stmt": { "sql": "BEGIN" } },
                { "type": "execute", "stmt": { "sql": "INSERT INTO docs (id, title) VALUES (200, 'abandoned')" } },
                { "type": "close" }
            ]
        }),
    )
    .await;

    let mut ka = TcpStream::connect(&hrana_addr).await.expect("connect ka");
    for (id, expect) in [(100, "1"), (200, "0")] {
        let body = serde_json::to_vec(&json!({
            "requests": [
                { "type": "execute", "stmt": { "sql": format!("SELECT count(*) FROM docs WHERE id = {id}") } },
                { "type": "close" }
            ]
        }))
        .unwrap();
        let head = format!(
            "POST /v2/pipeline HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            common::TOKEN,
            body.len()
        );
        ka.write_all(head.as_bytes()).await.unwrap();
        ka.write_all(&body).await.unwrap();
        ka.flush().await.unwrap();
        let (code, text) = read_one_http(&mut ka).await;
        assert_eq!(code, 200);
        let v: Json = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["results"][0]["response"]["result"]["rows"][0][0]["value"],
            expect
        );
    }

    node.kill_now();
    let _ = std::fs::remove_dir_all(&dir);
}
