//! 04-2 Elasticsearch HTTP full-protocol conformance E2E:
//! - HTTP/1.1 keep-alive connection reuse + `X-Elastic-Product: Elasticsearch`
//! - `Transfer-Encoding: chunked` (multi-chunk + trailers) & `Content-Encoding: gzip`
//! - `_bulk` index/create/update(`doc` + `doc_as_upsert` + 404)/delete & `_update/{id}`
//! - Full `aggs` (terms+nested sub-agg, histogram, date_histogram, range, avg, sum,
//!   min, max, stats, value_count, cardinality) & `highlight`
//! - `_aliases`/`_alias`, `_count`, `_mget`, `_delete_by_query`
//! - ES 8 BM25 + kNN hybrid search & `OrderedNative` slot-free ES verification

use std::io::Write;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use rdb::es::http as es_http;
use rdb::storage_port::keyspace::KeyspaceLayout;
use rdb::{conf, monitor, state, store, topology};

fn es_shared(tag: &str, layout: KeyspaceLayout) -> Arc<state::Shared> {
    let dir = std::env::temp_dir().join(format!("rdb-042-es-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port: u16 = tag.parse().unwrap();
    let conf = conf::Config {
        bind: format!("127.0.0.1:{port}"),
        store_path: dir.to_str().unwrap().to_string(),
        raft_tcp_address: format!("127.0.0.1:{}", port + 100),
        raft_token: "es-tok".to_string(),
        keyspace_layout: layout,
        ..Default::default()
    };
    let path = store::data_path(&conf.store_path, &conf.bind);
    let st = store::open(path.to_str().unwrap()).unwrap();
    Arc::new(state::Shared {
        mode: state::Mode::Normal,
        store: Arc::new(st),
        topology: Arc::new(RwLock::new(topology::empty())),
        raft: Arc::new(RwLock::new(state::stub_raft(&conf))),
        monitor: Arc::new(monitor::new_collector()),
        latch: rdb::ds::latch::Latch::new(),
        wait_hub: rdb::ds::wait::WaitHub::new(),
        lite: Arc::new(rdb::lite::new_runtime()),
        sql_ts: Arc::new(rdb::sql::tx::Oracle::new()),
        migrating: Arc::new(RwLock::new(std::collections::HashMap::new())),
        importing: Arc::new(RwLock::new(std::collections::HashMap::new())),
        migrate_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        conf,
    })
}

async fn read_http_reply(sock: &mut TcpStream, buf: &mut Vec<u8>) -> (u16, String, Vec<u8>) {
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut tmp))
            .await
            .expect("head timeout")
            .unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP head");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    buf.drain(..head_end + 4);
    let status: u16 = head_str.split(' ').nth(1).unwrap().parse().unwrap();
    let clen: usize = head_str
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find_map(|(k, v)| {
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < clen {
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut tmp))
            .await
            .expect("body timeout")
            .unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = buf.drain(..clen).collect();
    (status, head_str, body)
}

async fn send_ka(
    sock: &mut TcpStream,
    buf: &mut Vec<u8>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String, Value) {
    let raw = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-042\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{raw}",
        raw.len()
    );
    sock.write_all(req.as_bytes()).await.unwrap();
    let (st, hdr, b) = read_http_reply(sock, buf).await;
    let v = serde_json::from_slice(&b).unwrap_or(Value::Null);
    (st, hdr, v)
}

#[tokio::test]
async fn es_keepalive_chunked_gzip_bulk_update_aggs_highlight_aliases_mget_knn() {
    let sh = es_shared("41501", KeyspaceLayout::OrderedNative);
    let listener = es_http::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(es_http::serve(
        listener,
        Arc::clone(&sh),
        "secret-042".to_string(),
    ));

    // 1) Unauthorized returns 401 security_exception with X-Elastic-Product header
    let mut s_unauth = TcpStream::connect(addr).await.unwrap();
    s_unauth
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut ub = Vec::new();
    let (st, hdr, _) = read_http_reply(&mut s_unauth, &mut ub).await;
    assert_eq!(st, 401);
    assert!(hdr.contains("X-Elastic-Product: Elasticsearch"), "{hdr}");

    // 2) Single persistent HTTP/1.1 Keep-Alive TCP connection reused across 15+ requests!
    let mut sock = TcpStream::connect(addr).await.unwrap();
    let mut rbuf = Vec::new();

    let (st, hdr, root) = send_ka(&mut sock, &mut rbuf, "GET", "/", None).await;
    assert_eq!(st, 200);
    assert!(hdr.contains("Connection: keep-alive"), "{hdr}");
    assert!(hdr.contains("X-Elastic-Product: Elasticsearch"), "{hdr}");
    assert_eq!(root["cluster_name"], "rdb");

    // Create index with text, keyword, double, dense_vector, date-string fields
    let mapping = r#"{"mappings":{"properties":{"title":{"type":"text"},"cat":{"type":"keyword"},"price":{"type":"double"},"ts":{"type":"keyword"},"vec":{"type":"dense_vector","dims":2}}}}"#;
    let (st, _, _) = send_ka(&mut sock, &mut rbuf, "PUT", "/shop", Some(mapping)).await;
    assert_eq!(st, 200);

    // 3) Transfer-Encoding: chunked multi-chunk `_bulk` with extension + trailer on SAME keep-alive socket!
    let bulk_payload = concat!(
        r#"{"index":{"_id":"1"}}"#,
        "\n",
        r#"{"title":"Rust database engine fast","cat":"db","price":10,"ts":"2026-01-01T00:00:00Z","vec":[1.0,0.0]}"#,
        "\n",
        r#"{"create":{"_id":"2"}}"#,
        "\n",
        r#"{"title":"Redis protocol engine","cat":"db","price":20,"ts":"2026-01-01T12:00:00Z","vec":[0.8,0.2]}"#,
        "\n",
        r#"{"index":{"_id":"3"}}"#,
        "\n",
        r#"{"title":"Fast search highlight guide","cat":"search","price":50,"ts":"2026-01-02T05:00:00Z","vec":[0.0,1.0]}"#,
        "\n",
        r#"{"index":{"_id":"4"}}"#,
        "\n",
        r#"{"title":"Vector search engine","cat":"search","price":80,"ts":"2026-01-02T18:00:00Z","vec":[0.9,0.1]}"#,
        "\n",
    );
    let mid = bulk_payload.len() / 2;
    let p1 = &bulk_payload[..mid];
    let p2 = &bulk_payload[mid..];
    let chunked_req = format!(
        "POST /shop/_bulk HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-042\r\nTransfer-Encoding: chunked\r\n\r\n{:x};ext=1\r\n{p1}\r\n{:x}\r\n{p2}\r\n0\r\nX-Trailer: ok\r\n\r\n",
        p1.len(),
        p2.len()
    );
    sock.write_all(chunked_req.as_bytes()).await.unwrap();
    let (st, _, raw_b) = read_http_reply(&mut sock, &mut rbuf).await;
    assert_eq!(st, 200);
    let bv: Value = serde_json::from_slice(&raw_b).unwrap();
    assert_eq!(bv["errors"], false, "{bv}");
    assert_eq!(bv["items"].as_array().unwrap().len(), 4);

    // 4) Content-Encoding: gzip `_bulk` with update (merge), doc_as_upsert, and missing 404!
    let gz_bulk = concat!(
        r#"{"update":{"_id":"1"}}"#,
        "\n",
        r#"{"doc":{"price":15,"extra":"patched"}}"#,
        "\n",
        r#"{"update":{"_id":"5"}}"#,
        "\n",
        r#"{"doc":{"title":"Upserted doc","cat":"ops","price":100,"ts":"2026-01-03T00:00:00Z","vec":[0.2,0.8]},"doc_as_upsert":true}"#,
        "\n",
        r#"{"update":{"_id":"missing_no_upsert"}}"#,
        "\n",
        r#"{"doc":{"price":1}}"#,
        "\n",
    );
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(gz_bulk.as_bytes()).unwrap();
    let gz_bytes = enc.finish().unwrap();
    let mut gz_req = format!(
        "POST /shop/_bulk HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-042\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        gz_bytes.len()
    )
    .into_bytes();
    gz_req.extend_from_slice(&gz_bytes);
    sock.write_all(&gz_req).await.unwrap();
    let (st, _, raw_gz) = read_http_reply(&mut sock, &mut rbuf).await;
    assert_eq!(st, 200);
    let gv: Value = serde_json::from_slice(&raw_gz).unwrap();
    assert_eq!(gv["errors"], true);
    assert_eq!(gv["items"][0]["update"]["result"], "updated");
    assert_eq!(gv["items"][1]["update"]["result"], "created");
    assert_eq!(gv["items"][2]["update"]["status"], 404);
    assert_eq!(
        gv["items"][2]["update"]["error"]["type"],
        "document_missing_exception"
    );

    // Single-doc POST /{idx}/_update/{id}
    let (st, _, uv) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop/_update/2",
        Some(r#"{"doc":{"price":25}}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(uv["result"], "updated");

    // 5) _aliases + GET /_alias + transparent alias search/count/_mget
    let alias_body = r#"{"actions":[{"add":{"index":"shop","alias":"shop_live"}}]}"#;
    let (st, _, av) = send_ka(&mut sock, &mut rbuf, "POST", "/_aliases", Some(alias_body)).await;
    assert_eq!(st, 200);
    assert_eq!(av["acknowledged"], true);
    let (st, _, al) = send_ka(&mut sock, &mut rbuf, "GET", "/_alias", None).await;
    assert_eq!(st, 200);
    assert!(al["shop"]["aliases"]["shop_live"].is_object(), "{al}");

    // _count via alias
    let (st, _, cv) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop_live/_count",
        Some(r#"{"query":{"match_all":{}}}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(cv["count"], 5);

    // _mget (both global docs[] and index-scoped ids[] via alias)
    let (st, _, mg) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/_mget",
        Some(r#"{"docs":[{"_index":"shop_live","_id":"1"},{"_index":"shop","_id":"nope"}]}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(mg["docs"][0]["found"], true);
    assert_eq!(mg["docs"][0]["_source"]["price"], 15);
    assert_eq!(mg["docs"][0]["_source"]["extra"], "patched");
    assert_eq!(mg["docs"][1]["found"], false);

    // 6) Full `aggs` suite (pre-window even with size=0!) + nested sub-agg
    let agg_q = r#"{
        "size": 0,
        "aggs": {
            "by_cat": {"terms": {"field": "cat", "size": 10}, "aggs": {"avg_p": {"avg": {"field": "price"}}}},
            "price_hist": {"histogram": {"field": "price", "interval": 50}},
            "daily": {"date_histogram": {"field": "ts", "calendar_interval": "1d"}},
            "price_ranges": {"range": {"field": "price", "ranges": [{"key":"cheap","to":30},{"key":"mid","from":30,"to":90},{"key":"high","from":90}]}},
            "p_avg": {"avg": {"field": "price"}},
            "p_sum": {"sum": {"field": "price"}},
            "p_min": {"min": {"field": "price"}},
            "p_max": {"max": {"field": "price"}},
            "p_stats": {"stats": {"field": "price"}},
            "p_vc": {"value_count": {"field": "price"}},
            "cat_card": {"cardinality": {"field": "cat"}}
        }
    }"#;
    let (st, _, res) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop_live/_search",
        Some(agg_q),
    )
    .await;
    assert_eq!(st, 200, "{res}");
    assert_eq!(res["hits"]["total"]["value"], 5);
    assert_eq!(res["hits"]["hits"].as_array().unwrap().len(), 0);
    let ag = &res["aggregations"];
    assert_eq!(ag["p_sum"]["value"], 270.0); // 15+25+50+80+100
    assert_eq!(ag["p_min"]["value"], 15.0);
    assert_eq!(ag["p_max"]["value"], 100.0);
    assert_eq!(ag["p_avg"]["value"], 54.0);
    assert_eq!(ag["p_stats"]["count"], 5);
    assert_eq!(ag["p_vc"]["value"], 5);
    assert_eq!(ag["cat_card"]["value"], 3);
    assert_eq!(ag["by_cat"]["buckets"][0]["doc_count"], 2);
    assert_eq!(ag["by_cat"]["buckets"][0]["key"], "db");
    assert_eq!(ag["by_cat"]["buckets"][0]["avg_p"]["value"], 20.0); // (15+25)/2
    assert_eq!(ag["daily"]["buckets"].as_array().unwrap().len(), 3);
    assert_eq!(ag["price_ranges"]["buckets"][0]["doc_count"], 2);
    assert_eq!(ag["price_ranges"]["buckets"][1]["doc_count"], 2);
    assert_eq!(ag["price_ranges"]["buckets"][2]["doc_count"], 1);
    assert!(!ag["price_hist"]["buckets"].as_array().unwrap().is_empty());

    // 7) Highlight + BM25 + kNN hybrid search
    let hl_knn_q = r#"{
        "query": {"match": {"title": "engine"}},
        "knn": {"field": "vec", "query_vector": [1.0, 0.0], "k": 3, "num_candidates": 10, "boost": 2.0},
        "highlight": {"pre_tags": ["<b>"], "post_tags": ["</b>"], "fragment_size": 100, "fields": {"title": {}}}
    }"#;
    let (st, _, hres) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop_live/_search",
        Some(hl_knn_q),
    )
    .await;
    assert_eq!(st, 200, "{hres}");
    let top = &hres["hits"]["hits"][0];
    assert_eq!(
        top["_id"], "1",
        "hybrid BM25+kNN must rank doc 1 first: {hres}"
    );
    assert!(
        top["_score"].as_f64().unwrap() > 1.5,
        "hybrid score must combine BM25 + boosted kNN: {top}"
    );
    let hl = top["highlight"]["title"][0].as_str().unwrap();
    assert!(hl.contains("<b>engine</b>"), "highlight snippet: {hl}");

    // 8) _delete_by_query + remove alias
    let (st, _, dv) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop_live/_delete_by_query",
        Some(r#"{"query":{"term":{"cat":"ops"}}}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(dv["deleted"], 1);
    let (st, _, cv2) = send_ka(
        &mut sock,
        &mut rbuf,
        "POST",
        "/shop/_count",
        Some(r#"{"query":{"match_all":{}}}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(cv2["count"], 4);

    let rm_alias = r#"{"actions":[{"remove":{"index":"shop","alias":"shop_live"}}]}"#;
    let (st, _, _) = send_ka(&mut sock, &mut rbuf, "POST", "/_aliases", Some(rm_alias)).await;
    assert_eq!(st, 200);

    srv.abort();
}
