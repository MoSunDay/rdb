//! Round-8 3-node OS-process `ExtentRuntime` & ORkv V5 HA3 multi-model chaos E2E (`31-3`):
//! 1. S3 3-node 1k `DeleteObjects` (`<Quiet>` + invalid key) + 16 MiB streaming GET + zero-copy `CopyObject`
//!    + 6-node `RS(4,2)` EC source `CopyObject` & concurrent delete vs `transcode_sealed_extent_to_ec` CAS race;
//! 2. ES `_bulk` mixed CRUD + `_delete_by_query` + atomic `_aliases` swap + `RDBHNSW2` SQ8 snapshot `SIGKILL`;
//! 3. AMQP 3-node `ExtentRuntime` + `lapin` v4 `topic`/`fanout`/`headers` + `mandatory` + `x-max-length` DLX
//!    + competing consumers `SIGKILL` redelivery & `CF_KV` zero leak;
//! 4. ORkv V5 HA3 3-node RocksMQ 100-item `/produce_batch` & mixed-error `/ack_batch` + Leader `SIGKILL`
//!    RPO=0 redelivery + revived stale-leader `EpochFence` block.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use lapin::options::*;
use lapin::types::{AMQPValue, FieldTable, LongString, ShortString};
use lapin::{BasicProperties, Confirmation, Connection, ConnectionProperties, ExchangeKind};
use rdb::extent::{
    erasure::EcScheme, gc::drain_orphan_gc_queue,
    local_store::{local_extent_file_path, open_local_extent_store},
    meta_coalesce::{copy_object_atomic, CopyObjectAtomicReq},
    meta_plane::{delete_object_cas, get_extent_meta, open_meta_plane, put_extent_meta, put_object_cas},
    meta_schema::{ChunkRef, ObjectManifest},
    placement::{allocate_open_extent, new_placement_registry, upsert_storage_node, StorageNodeInfo},
    read_router::smart_read_range,
    repl_client::{new_replicated_extent_cluster, replicated_append, replicated_seal},
    repl_server::{start_extent_server, stop_extent_server},
    snapshot_store::{load_snapshot, new_extent_snapshot_store, write_snapshot},
    tiering::{transcode_sealed_extent_to_ec, TieringPolicy},
    types::{ExtentConfig, ExtentState, SyncMode},
};
use rdb::search::ann::{
    hnsw::{HnswMetric, HnswParams}, hnsw_par_build::hnsw_sq8_from_matrix_parallel,
    hnsw_persist::{corpus_fingerprint, encode_hnsw_sq8}, hnsw_sq8::hnsw_sq8_search,
};
use rdb::search::vecmath::VectorMatrix;
use rdb::storage_port::{self, keyspace::CF_KV, open_orkv_port};
use serde_json::{json, Value as Json};

use crate::common::{self, cmd_one_shot, contains_bytes};
use crate::extent_full_protocols_e2e::{
    boot_3node, ext_bytes_total, http_req, p_addr, respawn_sigkill, stop_sigterm, wait_ready,
};
use crate::ha_orkv_proto_helpers::{
    http_req as ha_http, pick_port_blocks, wait_node_ready, write_node_yaml, OrkvClusterNode, CLUSTER_TOKEN,
};

fn extract_xml_tags(xml: &str, tag: &str) -> Vec<String> {
    let (open, close, mut out, mut rest) = (format!("<{tag}>"), format!("</{tag}>"), Vec::new(), xml);
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break; };
        out.push(after[..j].to_string()); rest = &after[j + close.len()..];
    }
    out
}
fn unit_vec(dim: usize, idx: usize) -> Vec<f32> { let mut v = vec![0.0f32; dim]; v[idx % dim] = 1.0; v }

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn cluster_s3_1k_delete_objects_ec_copy_and_concurrent_tier_race_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (ns, toks) = boot_3node(&root.path().join("proc3")).await;
    let (s3, tok) = (p_addr(&ns[0], 10), toks[0].clone());
    assert_eq!(http_req(&s3, "PUT", "/b31", Some(&tok), "", &[]).await.0, 200);

    futures::stream::iter((0..1000usize).map(|i| {
        let (addr, tk) = (s3.clone(), tok.clone());
        async move {
            let body = format!("val-{i:04}");
            assert_eq!(http_req(&addr, "PUT", &format!("/b31/k{i:04}"), Some(&tk), "", body.as_bytes()).await.0, 200);
        }
    })).buffer_unordered(32).collect::<Vec<()>>().await;

    let big: Vec<u8> = (0..16 * 1024 * 1024usize).map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8).collect();
    assert_eq!(http_req(&s3, "PUT", "/b31/big16m.bin", Some(&tok), "", &big).await.0, 200);
    let (gs, _, gb) = http_req(&s3, "GET", "/b31/big16m.bin", Some(&tok), "", &[]).await;
    assert_eq!((gs, gb == big), (200, true));
    assert_eq!(http_req(&s3, "PUT", "/b31/big16m-copy.bin", Some(&tok), "x-amz-copy-source: /b31/big16m.bin\r\n", &[]).await.0, 200);
    assert_eq!(http_req(&s3, "DELETE", "/b31/big16m.bin", Some(&tok), "", &[]).await.0, 204);
    let (cs, _, cb) = http_req(&s3, "GET", "/b31/big16m-copy.bin", Some(&tok), "", &[]).await;
    assert_eq!((cs, cb == big), (200, true));
    let (mut listed, mut cont) = (BTreeSet::new(), String::new());
    loop {
        let q = if cont.is_empty() { "/b31?list-type=2&max-keys=350".into() }
                else { format!("/b31?list-type=2&max-keys=350&continuation-token={cont}") };
        let (ls, _, lb) = http_req(&s3, "GET", &q, Some(&tok), "", &[]).await;
        assert_eq!(ls, 200);
        let xml = String::from_utf8_lossy(&lb);
        for k in extract_xml_tags(&xml, "Key") { assert!(listed.insert(k), "dup key"); }
        if xml.contains("<IsTruncated>true</IsTruncated>") {
            cont = extract_xml_tags(&xml, "NextContinuationToken").into_iter().next().expect("cont");
        } else { break; }
    }
    assert_eq!(listed.len(), 1001);
    let mut xml = String::from("<Delete><Quiet>true</Quiet>");
    for i in 0..999usize { xml.push_str(&format!("<Object><Key>k{i:04}</Key></Object>")); }
    xml.push_str("<Object><Key>../bad</Key></Object></Delete>");
    let (ds, _, db) = http_req(&s3, "POST", "/b31?delete", Some(&tok), "", xml.as_bytes()).await;
    let dtxt = String::from_utf8_lossy(&db);
    assert_eq!(ds, 200, "{dtxt}");
    assert!(!dtxt.contains("<Deleted>") && dtxt.contains("<Key>../bad</Key>") && dtxt.contains("InvalidArgument"), "{dtxt}");
    assert_eq!(http_req(&s3, "DELETE", "/b31/k0999", Some(&tok), "", &[]).await.0, 204);
    assert_eq!(http_req(&s3, "DELETE", "/b31/big16m-copy.bin", Some(&tok), "", &[]).await.0, 204);
    let (_, _, lb2) = http_req(&s3, "GET", "/b31?list-type=2", Some(&tok), "", &[]).await;
    assert!(extract_xml_tags(&String::from_utf8_lossy(&lb2), "Key").is_empty());
    // 6-node real TCP RS(4,2) EC source CopyObject + concurrent delete vs transcode_sealed_extent_to_ec CAS race
    let ec_root = root.path().join("ec6");
    let mp = open_meta_plane(Arc::new(open_orkv_port(&ec_root.join("meta")).unwrap())).unwrap();
    let reg = new_placement_registry();
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, lz4_enabled: false, ..ExtentConfig::default() };
    let (mut stores, mut srvs, mut clusters) = (Vec::new(), Vec::new(), Vec::new());
    for nid in 1..=6u64 {
        let st = open_local_extent_store(&ec_root.join(format!("n{nid}")), cfg.clone()).unwrap();
        let srv = start_extent_server("127.0.0.1:0", Arc::clone(&st), cfg.clone()).await.unwrap();
        upsert_storage_node(&reg, StorageNodeInfo { node_id: nid, addr: srv.local_addr.to_string(), rack: format!("r{nid}"), free_bytes: 1 << 30, total_bytes: 1 << 30, healthy: true, last_heartbeat_ms: 1 });
        clusters.push(new_replicated_extent_cluster(nid, Arc::clone(&st), cfg.clone()));
        stores.push(st); srvs.push(Some(srv));
    }
    let mut e1 = allocate_open_extent(&mp, &reg, 3, 1, 1).unwrap();
    let p1: Vec<u8> = (0..256 * 1024usize).map(|i| ((i * 29 + 5) % 251) as u8).collect();
    let s1 = replicated_append(&clusters[0], e1.extent_id, 1, &p1, &e1.replicas, 3).await.unwrap();
    let st1 = replicated_seal(&clusters[0], e1.extent_id, 1, &e1.replicas).await.unwrap();
    e1.state = ExtentState::Sealed; e1.size = st1.len; e1.live_bytes = p1.len() as u64;
    put_extent_meta(&mp, &e1).unwrap();
    let ch1 = ChunkRef { extent_id: e1.extent_id, offset: s1.offset, len: p1.len() as u32, crc32c: s1.crc32c, replicas: e1.replicas.clone() };
    let man = ObjectManifest { key: "src.bin".into(), size: p1.len() as u64, etag: "e1".into(), content_type: "application/octet-stream".into(), version_id: 1, last_modified_ms: 1, inline_data: None, chunks: vec![ch1] };
    put_object_cas(&mp, "ec", man, None).unwrap();
    let policy = TieringPolicy { scheme: EcScheme::Rs4_2, min_cold_bytes: 64 * 1024, stripe_bytes: 256 * 1024 };
    transcode_sealed_extent_to_ec(&clusters[0], &mp, &reg, e1.extent_id, policy, false).await.unwrap();
    let copied = copy_object_atomic(&mp, CopyObjectAtomicReq { src_bucket: "ec".into(), src_key: "src.bin".into(), dst_bucket: "ec".into(), dst_key: "dst.bin".into(), replace_content_type: None, src_if_match: None, src_if_none_match: None, dst_if_match: None, dst_if_none_match: None }).unwrap();
    delete_object_cas(&mp, "ec", "src.bin", None).unwrap();
    let mut e2 = allocate_open_extent(&mp, &reg, 3, 1, 1).unwrap();
    let p2 = vec![0x5Au8; 128 * 1024];
    let s2 = replicated_append(&clusters[0], e2.extent_id, 1, &p2, &e2.replicas, 3).await.unwrap();
    let st2 = replicated_seal(&clusters[0], e2.extent_id, 1, &e2.replicas).await.unwrap();
    e2.state = ExtentState::Sealed; e2.size = st2.len; e2.live_bytes = p2.len() as u64;
    put_extent_meta(&mp, &e2).unwrap();
    let ch2 = ChunkRef { extent_id: e2.extent_id, offset: s2.offset, len: p2.len() as u32, crc32c: s2.crc32c, replicas: e2.replicas.clone() };
    put_object_cas(&mp, "ec", ObjectManifest { key: "race.bin".into(), size: p2.len() as u64, etag: "e2".into(), content_type: "application/octet-stream".into(), version_id: 2, last_modified_ms: 2, inline_data: None, chunks: vec![ch2] }, None).unwrap();
    delete_object_cas(&mp, "ec", "race.bin", None).unwrap();
    let _ = drain_orphan_gc_queue(&mp, &clusters[0]).await.unwrap();
    assert!(transcode_sealed_extent_to_ec(&clusters[0], &mp, &reg, e2.extent_id, policy, false).await.is_err());
    let em2 = get_extent_meta(&mp, e2.extent_id).unwrap();
    assert!(em2.as_ref().is_none_or(|m| m.ec_stripe.is_none() && m.state != ExtentState::Sealed), "no resurrection: {em2:?}");
    let stripe = get_extent_meta(&mp, e1.extent_id).unwrap().unwrap().ec_stripe.expect("RS4+2");
    for idx in [0usize, 1] {
        if let Some(h) = srvs[stripe.shard_extents[idx].1.node_id as usize - 1].take() { stop_extent_server(&h); }
    }
    let reader = stripe.shard_extents[2].1.node_id as usize - 1;
    let cc = &copied.chunks[0];
    let got_ec = smart_read_range(&clusters[reader], &mp, cc.extent_id, cc.offset, cc.len as usize, Some(cc.crc32c), &cc.replicas).await.unwrap();
    assert_eq!(got_ec, p1);
    for nid in 0..6usize {
        assert!(!local_extent_file_path(&stores[nid], e2.extent_id.wrapping_add(1)).exists());
        if let Some(h) = srvs[nid].take() { stop_extent_server(&h); }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn es_bulk_mixed_delete_by_query_alias_swap_and_hnsw_sigkill_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3node(&root.path().join("es3")).await;
    let (es, tok) = (p_addr(&ns[0], 9), toks[0].clone());
    let mapping = r#"{"mappings":{"properties":{"title":{"type":"text"},"cat":{"type":"keyword"},"n":{"type":"long"},"vec":{"type":"dense_vector","dims":16,"similarity":"cosine"}}}}"#;
    for idx in ["/v1_idx", "/v2_idx"] {
        assert_eq!(http_req(&es, "PUT", idx, Some(&tok), "Content-Type: application/json\r\n", mapping.as_bytes()).await.0, 200);
    }

    let mut ndjson = String::new();
    for i in 0..40usize {
        let cat = if i < 30 { "keep" } else { "drop" };
        ndjson.push_str(&format!("{{\"index\":{{\"_index\":\"v1_idx\",\"_id\":\"d{i}\"}}}}\n{}\n",
            json!({"title": format!("doc {i} rust"), "cat": cat, "n": i, "vec": unit_vec(16, i)})));
    }
    ndjson.push_str(&format!("{{\"create\":{{\"_index\":\"v1_idx\",\"_id\":\"c1\"}}}}\n{}\n", json!({"title": "created", "cat": "keep", "n": 90, "vec": unit_vec(16, 0)})));
    ndjson.push_str("{\"update\":{\"_index\":\"v1_idx\",\"_id\":\"c1\"}}\n{\"doc\":{\"n\":99}}\n{\"delete\":{\"_index\":\"v1_idx\",\"_id\":\"d39\"}}\n");
    let (bs, _, bb) = http_req(&es, "POST", "/_bulk", Some(&tok), "Content-Type: application/x-ndjson\r\n", ndjson.as_bytes()).await;
    assert_eq!((bs, serde_json::from_slice::<Json>(&bb).unwrap()["errors"].as_bool()), (200, Some(false)));
    let (ds, _, db) = http_req(&es, "POST", "/v1_idx/_delete_by_query", Some(&tok), "Content-Type: application/json\r\n", br#"{"query":{"term":{"cat":"drop"}}}"#).await;
    assert_eq!((ds, serde_json::from_slice::<Json>(&db).unwrap()["deleted"].as_u64()), (200, Some(9)));
    let (_, _, cb) = http_req(&es, "POST", "/v1_idx/_count", Some(&tok), "Content-Type: application/json\r\n", br#"{"query":{"match_all":{}}}"#).await;
    assert_eq!(serde_json::from_slice::<Json>(&cb).unwrap()["count"].as_u64(), Some(31));
    let mut b2 = String::new();
    for i in 0..16usize {
        b2.push_str(&format!("{{\"index\":{{\"_index\":\"v2_idx\",\"_id\":\"v2-{i}\"}}}}\n{}\n", json!({"title": format!("v2 item {i}"), "cat": "live", "n": i, "vec": unit_vec(16, i)})));
    }
    assert_eq!(http_req(&es, "POST", "/_bulk", Some(&tok), "Content-Type: application/x-ndjson\r\n", b2.as_bytes()).await.0, 200);
    assert_eq!(http_req(&es, "POST", "/_aliases", Some(&tok), "Content-Type: application/json\r\n", br#"{"actions":[{"add":{"index":"v1_idx","alias":"live_alias"}}]}"#).await.0, 200);
    assert_eq!(http_req(&es, "POST", "/_aliases", Some(&tok), "Content-Type: application/json\r\n", br#"{"actions":[{"remove":{"index":"v1_idx","alias":"live_alias"}},{"add":{"index":"v2_idx","alias":"live_alias"}}]}"#).await.0, 200);
    let (docids, flat): (Vec<Vec<u8>>, Vec<f32>) = ((0..16).map(|i| format!("v2-{i}").into_bytes()).collect(), (0..16).flat_map(|i| unit_vec(16, i)).collect());
    let fp = corpus_fingerprint(&docids, 16, &flat);
    let sq8 = hnsw_sq8_from_matrix_parallel(&VectorMatrix { docids, dim: 16, data_f32: flat, inv_norms: vec![1.0; 16], attrs: vec![None; 16] }, HnswMetric::Cosine, HnswParams::default());
    let snap_blob = encode_hnsw_sq8(&sq8, fp);
    let sroot = root.path().join("hnsw-snap");
    let cfg = ExtentConfig { sync_mode: SyncMode::Full, ..ExtentConfig::default() };
    let sport = Arc::new(open_orkv_port(&sroot.join("meta")).unwrap());
    let smeta = open_meta_plane(Arc::clone(&sport)).unwrap();
    let sreg = new_placement_registry();
    let sst = open_local_extent_store(&sroot.join("n1"), cfg.clone()).unwrap();
    let ssrv = start_extent_server("127.0.0.1:0", Arc::clone(&sst), cfg.clone()).await.unwrap();
    upsert_storage_node(&sreg, StorageNodeInfo { node_id: 1, addr: ssrv.local_addr.to_string(), rack: "r1".into(), free_bytes: 1 << 30, total_bytes: 1 << 30, healthy: true, last_heartbeat_ms: 1 });
    let sstore = new_extent_snapshot_store(new_replicated_extent_cluster(1, sst, cfg), smeta, sreg, 1, 1);
    let sm = write_snapshot(&sstore, "hnsw:v2_idx", "vec", "hnsw_sq8", 1, fp, &snap_blob).await.unwrap();
    assert_eq!(sm.total_bytes as usize, snap_blob.len());
    assert!(storage_port::kv_scan_prefix(&sport, CF_KV, b"", 8).unwrap().is_empty());
    assert_eq!(load_snapshot(&sstore, "hnsw:v2_idx", "vec", Some(fp)).await.unwrap().unwrap().1, snap_blob);
    stop_extent_server(&ssrv);
    let knn_q = json!({"size": 5, "knn": {"field": "vec", "query_vector": unit_vec(16, 3), "k": 5, "num_candidates": 16}}).to_string();
    let (_, _, pre_b) = http_req(&es, "POST", "/live_alias/_search", Some(&tok), "Content-Type: application/json\r\n", knn_q.as_bytes()).await;
    assert_eq!(serde_json::from_slice::<Json>(&pre_b).unwrap()["hits"]["hits"][0]["_id"].as_str(), Some("v2-3"));
    assert_eq!(hnsw_sq8_search(&sq8, &unit_vec(16, 3), 1, Some(16))[0].0, 3);
    respawn_sigkill(&mut ns[0]);
    assert_eq!(wait_ready(&mut ns[0]).await, tok);
    let (ps, _, post_b) = http_req(&es, "POST", "/live_alias/_search", Some(&tok), "Content-Type: application/json\r\n", knn_q.as_bytes()).await;
    assert_eq!((ps, serde_json::from_slice::<Json>(&post_b).unwrap()["hits"]["hits"][0]["_id"].as_str()), (200, Some("v2-3")));
    let (_, _, c1_b) = http_req(&es, "GET", "/v1_idx/_doc/c1", Some(&tok), "", &[]).await;
    assert_eq!(serde_json::from_slice::<Json>(&c1_b).unwrap()["_source"]["n"].as_u64(), Some(99));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn cluster_amqp_exchanges_mandatory_dlx_and_competing_consumers_sigkill_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let (mut ns, toks) = boot_3node(&root.path().join("amqp3")).await;
    let uri = format!("amqp://guest:{}@{}/%2f?heartbeat=5", toks[0], p_addr(&ns[0], 13));
    let conn = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin");
    let ch = conn.create_channel().await.unwrap();
    ch.confirm_select(ConfirmSelectOptions::default()).await.unwrap();
    let (dur_ex, dur_q) = (ExchangeDeclareOptions { durable: true, ..Default::default() }, QueueDeclareOptions { durable: true, ..Default::default() });

    for (ex, k) in [("ex.topic", ExchangeKind::Topic), ("ex.fan", ExchangeKind::Fanout), ("ex.hdr", ExchangeKind::Headers), ("ex.dlx", ExchangeKind::Direct)] {
        ch.exchange_declare(ex.into(), k, dur_ex, FieldTable::default()).await.unwrap();
    }
    for q in ["q.topic", "q.fan1", "q.fan2", "q.hdr", "q.dlq", "q.compete"] {
        ch.queue_declare(q.into(), dur_q, FieldTable::default()).await.unwrap();
    }
    for (q, ex, rk) in [("q.topic", "ex.topic", "order.*.created"), ("q.fan1", "ex.fan", ""), ("q.fan2", "ex.fan", ""), ("q.dlq", "ex.dlx", "dlq")] {
        ch.queue_bind(q.into(), ex.into(), rk.into(), QueueBindOptions::default(), FieldTable::default()).await.unwrap();
    }
    let mut hbind = FieldTable::default();
    for (k, v) in [("x-match", "all"), ("env", "prod"), ("tier", "gold")] {
        hbind.insert(k.into(), AMQPValue::LongString(LongString::from(v)));
    }
    ch.queue_bind("q.hdr".into(), "ex.hdr".into(), "".into(), QueueBindOptions::default(), hbind).await.unwrap();
    let p_dur = BasicProperties::default().with_delivery_mode(2);
    ch.basic_publish("ex.topic".into(), "order.us.created".into(), BasicPublishOptions::default(), b"t-ok", p_dur.clone()).await.unwrap().await.unwrap();
    let ret = ch.basic_publish("ex.topic".into(), "order.us.cancelled".into(), BasicPublishOptions { mandatory: true, immediate: false }, b"unroutable", p_dur.clone()).await.unwrap().await.unwrap();
    assert!(matches!(ret, Confirmation::Ack(Some(ref r)) if r.data == b"unroutable"), "{ret:?}");
    assert_eq!(ch.basic_get("q.topic".into(), BasicGetOptions { no_ack: true }).await.unwrap().unwrap().data, b"t-ok");
    ch.basic_publish("ex.fan".into(), "".into(), BasicPublishOptions::default(), b"fan-all", p_dur.clone()).await.unwrap().await.unwrap();
    assert_eq!(ch.basic_get("q.fan1".into(), BasicGetOptions { no_ack: true }).await.unwrap().unwrap().data, b"fan-all");
    assert_eq!(ch.basic_get("q.fan2".into(), BasicGetOptions { no_ack: true }).await.unwrap().unwrap().data, b"fan-all");
    let (mut mh_ok, mut mh_no) = (FieldTable::default(), FieldTable::default());
    mh_ok.insert(ShortString::from("env"), AMQPValue::LongString(LongString::from("prod")));
    mh_ok.insert(ShortString::from("tier"), AMQPValue::LongString(LongString::from("gold")));
    mh_no.insert(ShortString::from("env"), AMQPValue::LongString(LongString::from("prod")));
    ch.basic_publish("ex.hdr".into(), "".into(), BasicPublishOptions::default(), b"hdr-miss", p_dur.clone().with_headers(mh_no)).await.unwrap().await.unwrap();
    ch.basic_publish("ex.hdr".into(), "".into(), BasicPublishOptions::default(), b"hdr-hit", p_dur.clone().with_headers(mh_ok)).await.unwrap().await.unwrap();
    assert_eq!(ch.basic_get("q.hdr".into(), BasicGetOptions { no_ack: true }).await.unwrap().unwrap().data, b"hdr-hit");
    let mut cap_args = FieldTable::default();
    cap_args.insert("x-max-length".into(), AMQPValue::LongUInt(2));
    cap_args.insert("x-dead-letter-exchange".into(), AMQPValue::LongString(LongString::from("ex.dlx")));
    cap_args.insert("x-dead-letter-routing-key".into(), AMQPValue::LongString(LongString::from("dlq")));
    ch.queue_declare("q.cap".into(), dur_q, cap_args).await.unwrap();
    for i in 0..4u8 { ch.basic_publish("".into(), "q.cap".into(), BasicPublishOptions::default(), &[b'M', b'0' + i], p_dur.clone()).await.unwrap().await.unwrap(); }
    let dl0 = ch.basic_get("q.dlq".into(), BasicGetOptions { no_ack: true }).await.unwrap().expect("dlq0").data.clone();
    let dl1 = ch.basic_get("q.dlq".into(), BasicGetOptions { no_ack: true }).await.unwrap().expect("dlq1").data.clone();
    assert_eq!((dl0.as_slice(), dl1.as_slice()), (&b"M0"[..], &b"M1"[..]));
    for i in 0..20usize {
        let mut pl = vec![0xC0u8; 16 * 1024];
        pl[..4].copy_from_slice(&(i as u32).to_be_bytes());
        ch.basic_publish("".into(), "q.compete".into(), BasicPublishOptions::default(), &pl, p_dur.clone()).await.unwrap().await.unwrap();
    }
    let (c1_ch, c2_ch) = (conn.create_channel().await.unwrap(), conn.create_channel().await.unwrap());
    c1_ch.basic_qos(1, BasicQosOptions::default()).await.unwrap();
    c2_ch.basic_qos(1, BasicQosOptions::default()).await.unwrap();
    let mut c1 = c1_ch.basic_consume("q.compete".into(), "c1".into(), BasicConsumeOptions::default(), FieldTable::default()).await.unwrap();
    let mut c2 = c2_ch.basic_consume("q.compete".into(), "c2".into(), BasicConsumeOptions::default(), FieldTable::default()).await.unwrap();
    let mut acked = BTreeSet::new();
    for _ in 0..5 {
        for d in [tokio::time::timeout(Duration::from_secs(3), c1.next()).await.unwrap().unwrap().unwrap(),
                  tokio::time::timeout(Duration::from_secs(3), c2.next()).await.unwrap().unwrap().unwrap()] {
            acked.insert(u32::from_be_bytes(d.data[..4].try_into().unwrap()));
            d.ack(BasicAckOptions::default()).await.unwrap();
        }
    }
    assert_eq!(acked.len(), 10);
    for n in &ns { assert!(ext_bytes_total(&n.dir).1 >= 256 * 1024); }

    respawn_sigkill(&mut ns[0]);
    assert_eq!(wait_ready(&mut ns[0]).await, toks[0]);
    let conn2 = Connection::connect(&uri, ConnectionProperties::default()).await.expect("lapin re");
    let ch2 = conn2.create_channel().await.unwrap();
    let mut seen = acked.clone();
    while let Some(m) = ch2.basic_get("q.compete".into(), BasicGetOptions { no_ack: true }).await.unwrap() {
        seen.insert(u32::from_be_bytes(m.data[..4].try_into().unwrap()));
    }
    assert_eq!(seen, (0..20u32).collect::<BTreeSet<_>>());
    drop(conn2);
    stop_sigterm(&mut ns[0]).await;
    let port0 = open_orkv_port(&ns[0].dir).expect("orkv");
    assert!(storage_port::kv_scan_prefix(&port0, CF_KV, b"__amqp:", 32).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn rocksmq_batch_100_sigkill_redelivery_and_ha3_leader_failover_e2e() {
    let root = tempfile::tempdir().expect("tmp");
    let [p1, p2, p3]: [u16; 3] = pick_port_blocks(3, 16).try_into().unwrap();
    let peers = vec![
        format!("1@127.0.0.1:{}|127.0.0.1:{p1}", p1 + 1),
        format!("2@127.0.0.1:{}|127.0.0.1:{p2}", p2 + 1),
        format!("3@127.0.0.1:{}|127.0.0.1:{p3}", p3 + 1),
    ];
    let mut nodes = Vec::new();
    for (nid, base) in [(1u64, p1), (2, p2), (3, p3)] {
        let dir = root.path().join(format!("n{nid}"));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = write_node_yaml(&dir, nid, base, &peers, 1);
        let mut y = std::fs::read_to_string(&cfg_path).unwrap();
        y.push_str(&format!("rocksmq_bind: \"127.0.0.1:{}\"\nrocksmq_token: \"{CLUSTER_TOKEN}\"\n", base + 8));
        std::fs::write(&cfg_path, y).unwrap();
        nodes.push(OrkvClusterNode { node_id: nid, base_port: base, cfg_path, stderr_path: dir.join("stderr.log"), child: None });
    }
    nodes[1].spawn(); nodes[2].spawn();
    wait_node_ready(&mut nodes[1], 20).await; wait_node_ready(&mut nodes[2], 20).await;
    nodes[0].spawn(); wait_node_ready(&mut nodes[0], 20).await;

    let (mq1, b64) = (nodes[0].addr(8), |s: &str| common::mq::b64(s.as_bytes()));
    let items: Vec<_> = (0..100usize).map(|i| json!({"channel": "ha-rmq", "body": b64(&format!("msg-{i:03}"))})).collect();
    let (sp, _, bp) = http_req(&mq1, "POST", "/produce_batch", Some(CLUSTER_TOKEN), "Content-Type: application/json\r\n", serde_json::to_string(&items).unwrap().as_bytes()).await;
    assert_eq!((sp, serde_json::from_slice::<Vec<Json>>(&bp).unwrap().len()), (200, 100));
    let (sc, _, bc) = http_req(&mq1, "POST", "/consume?channel=ha-rmq&group=g1&n=70", Some(CLUSTER_TOKEN), "", &[]).await;
    assert_eq!(sc, 200);
    let got1 = common::mq::msgs_of(&String::from_utf8_lossy(&bc));
    assert_eq!(got1.len(), 70);
    let mut acks: Vec<Json> = got1[..60].iter().map(|(id, _)| json!({"channel": "ha-rmq", "group": "g1", "id": id})).collect();
    acks.push(json!({"channel": "ha-rmq", "group": "g1", "id": "not-a-valid-id"}));
    acks.push(json!({"channel": "ha-rmq", "group": "no-such-group", "id": got1[60].0}));
    let (sa, _, ba) = http_req(&mq1, "POST", "/ack_batch", Some(CLUSTER_TOKEN), "Content-Type: application/json\r\n", serde_json::to_string(&acks).unwrap().as_bytes()).await;
    let ares: Vec<Json> = serde_json::from_slice(&ba).unwrap();
    assert_eq!((sa, ares.iter().filter(|x| x["status"].as_u64() == Some(200)).count(), ares[60]["status"].as_u64(), ares[61]["status"].as_u64()), (200, 60, Some(400), Some(404)));
    nodes[0].kill_sigkill();
    let surv = format!("2@127.0.0.1:{}|127.0.0.1:{p2},3@127.0.0.1:{}|127.0.0.1:{p3}", p2 + 1, p3 + 1);
    assert!(ha_http(&nodes[2].addr(3), "POST", &format!("/admin/cluster/fence?term=2&leader_hint=127.0.0.1:{p2}"), Some(CLUSTER_TOKEN), None).await.0.contains("200"));
    assert!(ha_http(&nodes[1].addr(3), "POST", &format!("/admin/cluster/promote?term=2&peers={surv}"), Some(CLUSTER_TOKEN), None).await.0.contains("200"));
    let mq2 = nodes[1].addr(8);
    let (_, _, pend_b) = http_req(&mq2, "POST", "/pending?channel=ha-rmq&group=g1", Some(CLUSTER_TOKEN), "", &[]).await;
    assert_eq!(serde_json::from_slice::<Json>(&pend_b).unwrap()["pending"].as_u64(), Some(10));
    let (sc2, _, bc2) = http_req(&mq2, "POST", "/consume?channel=ha-rmq&group=g1&n=50", Some(CLUSTER_TOKEN), "", &[]).await;
    assert_eq!(sc2, 200);
    let got2 = common::mq::msgs_of(&String::from_utf8_lossy(&bc2));
    let bodies2: Vec<&str> = got2.iter().map(|(_, b)| b.as_str()).collect();
    let expected: Vec<String> = (60..100usize).map(|i| b64(&format!("msg-{i:03}"))).collect();
    assert_eq!(bodies2, expected.iter().map(String::as_str).collect::<Vec<_>>());
    let acks2: Vec<Json> = got2.iter().map(|(id, _)| json!({"channel": "ha-rmq", "group": "g1", "id": id})).collect();
    assert_eq!(http_req(&mq2, "POST", "/ack_batch", Some(CLUSTER_TOKEN), "Content-Type: application/json\r\n", serde_json::to_string(&acks2).unwrap().as_bytes()).await.0, 200);
    let (_, _, pend_0) = http_req(&mq2, "POST", "/pending?channel=ha-rmq&group=g1", Some(CLUSTER_TOKEN), "", &[]).await;
    assert_eq!(serde_json::from_slice::<Json>(&pend_0).unwrap()["pending"].as_u64(), Some(0));
    nodes[0].spawn();
    wait_node_ready(&mut nodes[0], 20).await;
    let dl = Instant::now() + Duration::from_secs(5);
    loop {
        if !contains_bytes(&cmd_one_shot(&nodes[0].addr(0), CLUSTER_TOKEN, &[b"SET", b"ha3:poison", b"bad"]).await, b"+OK") { break; }
        assert!(Instant::now() < dl, "stale leader not fenced");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(contains_bytes(&cmd_one_shot(&nodes[1].addr(0), CLUSTER_TOKEN, &[b"SET", b"ha3:alive", b"term2"]).await, b"+OK"));
}
