//! Regression tests for `09-1`: HTTPS/TLS enforcement (no plaintext downgrade),
//! HTTP/1.1 chunked + gzip response decoding, and remote `RdbConnection` Drop
//! baton cleanup.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use flate2::write::GzEncoder;
use flate2::Compression;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde_json::{json, Value as Json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;

use crate::endpoint::{RdbEndpoint, ReadPreference};
use crate::hrana_http_codec::{
    decode_chunked, decode_gzip_bounded, decode_hrana_http_json, parse_http_response,
};
use crate::hrana_wire::{parse_http_endpoint, post_over_tcp, post_over_tcp_with_tls};
use crate::{RdbDatabase, RdbError};

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).expect("gzip write");
    enc.finish().expect("gzip finish")
}

fn chunk_encode(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for (idx, p) in parts.iter().enumerate() {
        let ext = if idx == 0 { ";ext=1" } else { "" };
        out.extend_from_slice(format!("{:x}{ext}\r\n", p.len()).as_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\nX-Trailer: ok\r\n\r\n");
    out
}

#[tokio::test]
async fn https_uses_tls_never_plaintext() {
    // 1. Endpoint scheme/port parsing: https:// and rdbs:// default to TLS :443.
    let ep_https = parse_http_endpoint("https://db.example.com/v2").expect("https ep");
    assert!(ep_https.is_tls);
    assert_eq!(ep_https.host, "db.example.com");
    assert_eq!(ep_https.port, 443);

    let ep_rdbs = parse_http_endpoint("rdbs://127.0.0.1:8443").expect("rdbs ep");
    assert!(ep_rdbs.is_tls);
    assert_eq!(ep_rdbs.port, 8443);

    let ep_http = parse_http_endpoint("http://127.0.0.1").expect("http ep");
    assert!(!ep_http.is_tls);
    assert_eq!(ep_http.port, 80);

    // 2. Connecting `https://` to a plaintext TCP listener MUST start TLS handshake
    // and NEVER send plaintext HTTP or Bearer token.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = oneshot::channel::<Vec<u8>>();

    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 512];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let _ = tx.send(buf[..n].to_vec());
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        }
    });

    let secret = "super-secret-bearer-token-091";
    let err = post_over_tcp(&format!("https://{addr}"), secret, b"{}")
        .await
        .expect_err("https against plaintext server must fail TLS handshake");
    assert!(
        matches!(err, RdbError::Io(ref m) if m.contains("tls handshake")),
        "expected TLS handshake error, got: {err:?}"
    );

    let seen = rx.await.expect("captured client hello");
    assert!(
        seen.len() >= 2 && seen[0] == 0x16 && seen[1] == 0x03,
        "expected TLS ClientHello record header 0x16 0x03, got: {:?}",
        &seen[..seen.len().min(8)]
    );
    let as_text = String::from_utf8_lossy(&seen);
    assert!(!as_text.contains("POST /v2/pipeline"));
    assert!(!as_text.contains(secret));

    // 3. Real TLS server with self-signed cert:
    //    (a) Default strict cert verifier MUST reject untrusted self-signed cert.
    //    (b) Client trusting that CA completes real TLS handshake and parses JSON.
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("rcgen");
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::try_from(cert.key_pair.serialize_der()).expect("key der");

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let server_cfg = Arc::new(
        ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server cert"),
    );
    let acceptor = TlsAcceptor::from(server_cfg);
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls");
    let tls_port = tls_listener.local_addr().expect("tls addr").port();

    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((tcp, _)) = tls_listener.accept().await else {
                break;
            };
            let acc = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acc.accept(tcp).await {
                    let mut req_buf = vec![0u8; 4096];
                    let _ = tls.read(&mut req_buf).await;
                    let body = br#"{"baton":null,"results":[{"type":"ok"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.write_all(body).await;
                    let _ = tls.shutdown().await;
                }
            });
        }
    });

    let tls_url = format!("https://localhost:{tls_port}");
    let untrusted_err = post_over_tcp(&tls_url, "tok", b"{}")
        .await
        .expect_err("untrusted self-signed cert must be rejected");
    assert!(matches!(untrusted_err, RdbError::Io(_)));

    let mut roots = RootCertStore::empty();
    roots.add(cert_der).expect("add root");
    let trusted_cfg = Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("client versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let ok = post_over_tcp_with_tls(&tls_url, "tok", b"{}", Some(trusted_cfg))
        .await
        .expect("trusted TLS handshake must succeed");
    assert_eq!(ok["results"][0]["type"], "ok");
}

#[tokio::test]
async fn chunked_and_gzip_hrana_response_decode() {
    let payload = br#"{"baton":"b-gz","results":[{"type":"ok","response":{"type":"execute","result":{"cols":[{"name":"v"}],"rows":[[{"type":"text","value":"hello-chunked-gzip"}]],"affected_row_count":0}}}]}"#;
    let gz = gzip_bytes(payload);
    let split = gz.len() / 2;
    let chunked_gz = chunk_encode(&[&gz[..split], &gz[split..]]);

    // Mixed-case headers + combined Transfer-Encoding: chunked + Content-Encoding: gzip.
    let mut raw = Vec::new();
    raw.extend_from_slice(
        b"HTTP/1.1 200 OK\r\ntRaNsFeR-eNcOdInG: Chunked\r\ncOnTeNt-EnCoDiNg: GZIP\r\nContent-Type: application/json\r\n\r\n",
    );
    raw.extend_from_slice(&chunked_gz);

    let decoded = decode_hrana_http_json(&raw).expect("decode chunked+gzip json");
    assert_eq!(decoded["baton"], "b-gz");
    assert_eq!(
        decoded["results"][0]["response"]["result"]["rows"][0][0]["value"],
        "hello-chunked-gzip"
    );

    // Live loopback HTTP test exercising full `post_over_tcp` path.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let wire_resp = raw.clone();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req = [0u8; 2048];
            let _ = sock.read(&mut req).await;
            let _ = sock.write_all(&wire_resp).await;
            let _ = sock.shutdown().await;
        }
    });
    let live = post_over_tcp(&format!("http://{addr}"), "", b"{}")
        .await
        .expect("live chunked+gzip response");
    assert_eq!(live["baton"], "b-gz");

    // 401 -> RdbError::Auth; non-200 -> RdbError::Protocol.
    let unauth = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 12\r\n\r\naccessdenied";
    assert!(matches!(
        decode_hrana_http_json(unauth),
        Err(RdbError::Auth(ref m)) if m == "accessdenied"
    ));

    // Truncated Content-Length body rejected.
    let trunc = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{}";
    assert!(matches!(
        parse_http_response(trunc),
        Err(RdbError::Protocol(_))
    ));

    // Gzip bomb cap rejected cleanly.
    let zeros = vec![0u8; 4096];
    let gz_bomb = gzip_bytes(&zeros);
    assert!(matches!(
        decode_gzip_bounded(&gz_bomb, 512),
        Err(RdbError::Protocol(ref m)) if m.contains("exceeds 512 byte limit")
    ));

    // Chunked cap rejected cleanly.
    let big_chunk = chunk_encode(&[b"0123456789abcdef"]);
    assert!(matches!(
        decode_chunked(&big_chunk, 8),
        Err(RdbError::Protocol(ref m)) if m.contains("exceeds 8 byte limit")
    ));
}

#[tokio::test]
async fn drop_remote_connection_closes_baton() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (closed_tx, closed_rx) = oneshot::channel::<Json>();
    let closed_tx = Arc::new(tokio::sync::Mutex::new(Some(closed_tx)));

    tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let tx_holder = Arc::clone(&closed_tx);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let body_start;
                let content_len;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..sep]);
                        content_len = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        body_start = sep + 4;
                        break;
                    }
                }
                while buf.len() < body_start + content_len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req_json: Json =
                    serde_json::from_slice(&buf[body_start..body_start + content_len])
                        .unwrap_or_else(|_| json!({}));
                let is_close = req_json["requests"]
                    .as_array()
                    .is_some_and(|r| r.len() == 1 && r[0]["type"] == "close");
                let resp_json = if is_close {
                    if let Some(tx) = tx_holder.lock().await.take() {
                        let _ = tx.send(req_json);
                    }
                    json!({ "baton": null, "results": [{ "type": "ok", "response": { "type": "close" } }] })
                } else {
                    json!({
                        "baton": "b-drop-cleanup-091",
                        "results": [{
                            "type": "ok",
                            "response": {
                                "type": "execute",
                                "result": { "cols": [], "rows": [], "affected_row_count": 0 }
                            }
                        }]
                    })
                };
                let body = serde_json::to_vec(&resp_json).expect("resp json");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let db = RdbDatabase::open(RdbEndpoint::Cluster {
        urls: vec![format!("http://{addr}")],
        token: String::new(),
        read_preference: ReadPreference::Primary,
    })
    .expect("open cluster");
    let conn = db.connect().expect("connect");

    // Start a raw BEGIN directly on RdbConnection (bypassing RdbTransaction),
    // then drop RdbConnection without COMMIT/ROLLBACK.
    conn.execute("BEGIN", ()).await.expect("begin");
    drop(conn);

    let close_req = tokio::time::timeout(Duration::from_secs(3), closed_rx)
        .await
        .expect("timed out waiting for Drop baton close")
        .expect("channel closed");
    assert_eq!(close_req["baton"], "b-drop-cleanup-091");
    assert_eq!(close_req["requests"][0]["type"], "close");
}
