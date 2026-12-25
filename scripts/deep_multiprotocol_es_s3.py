"""Pure-functional (0 class) Elasticsearch (BM25/KNN/Hybrid/Aggs/Highlight)
and S3 (16KB/4MB/Range/Multipart/Content-MD5) benchmark suite (12-2)."""

import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import time
import xml.etree.ElementTree as ET
import requests


def rss_mib(pid):
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith("VmRSS:"):
                return round(int(line.split()[1]) / 1024.0, 1)
    except Exception:
        return 0.0
    return 0.0


def bench_es_suite(es_port, token, rdb_pid, pct_stats):
    base = f"http://127.0.0.1:{es_port}"
    sess = requests.Session()
    hdrs = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    nd_hdrs = {"Authorization": f"Bearer {token}", "Content-Type": "application/x-ndjson"}

    # Create index with text + keyword + 8-dim dense_vector
    mapping = {
        "mappings": {
            "properties": {
                "title": {"type": "text"},
                "cat": {"type": "keyword"},
                "score": {"type": "double"},
                "vec": {"type": "dense_vector", "dims": 8},
            }
        }
    }
    r = sess.put(f"{base}/docs_bench", headers=hdrs, data=json.dumps(mapping), timeout=10)
    assert r.status_code in (200, 201), f"es create index failed: {r.status_code} {r.text}"

    # Bulk index 5,000 docs (20 chunks x 250 docs; each doc includes 8-dim dense_vector)
    total_docs = 5_000
    chunk = 250
    words = ["distributed", "storage", "orkv", "vector", "search", "transaction", "cluster", "columnar"]
    bulk_lats = []
    t_bulk0 = time.perf_counter()
    for start in range(0, total_docs, chunk):
        lines = []
        for i in range(start, start + chunk):
            w1, w2 = words[i % len(words)], words[(i * 3) % len(words)]
            ang = (i % 360) * math.pi / 180.0
            vec = [round(math.cos(ang + k * 0.3), 4) for k in range(8)]
            lines.append(json.dumps({"index": {"_index": "docs_bench", "_id": f"d{i}"}}))
            lines.append(json.dumps({
                "title": f"{w1} engine {w2} benchmark doc {i}",
                "cat": f"c{i % 10}",
                "score": float((i % 100) + 1),
                "vec": vec,
            }))
        payload = ("\n".join(lines) + "\n").encode()
        s0 = time.perf_counter()
        br = sess.post(f"{base}/_bulk", headers=nd_hdrs, data=payload, timeout=90)
        assert br.status_code == 200 and not br.json().get("errors"), f"bulk failed: {br.text[:200]}"
        bulk_lats.append((time.perf_counter() - s0) * 1000.0)
    bulk_elapsed = time.perf_counter() - t_bulk0
    es_rss = rss_mib(rdb_pid)

    def run_search(body, runs=30):
        lats, t0 = [], time.perf_counter()
        last_hits = 0
        for _ in range(runs):
            s0 = time.perf_counter()
            sr = sess.post(f"{base}/docs_bench/_search", headers=hdrs, data=json.dumps(body), timeout=15)
            assert sr.status_code == 200, f"search failed: {sr.status_code} {sr.text[:200]}"
            j = sr.json()
            last_hits = len(j.get("hits", {}).get("hits", []))
            lats.append((time.perf_counter() - s0) * 1000.0)
        st = pct_stats(lats, time.perf_counter() - t0, runs)
        st["hits_returned"] = last_hits
        return st

    qvec = [round(math.cos(0.5 + k * 0.3), 4) for k in range(8)]
    bm25 = run_search({"query": {"match": {"title": "orkv storage"}}, "size": 10}, 30)
    knn = run_search({"knn": {"field": "vec", "query_vector": qvec, "k": 10, "num_candidates": 50}, "size": 10}, 20)
    hybrid = run_search({
        "query": {"match": {"title": "orkv vector"}},
        "knn": {"field": "vec", "query_vector": qvec, "k": 10, "num_candidates": 50, "boost": 0.5},
        "size": 10,
    }, 20)
    aggs_hl = run_search({
        "query": {"match": {"title": "orkv"}},
        "highlight": {"fields": {"title": {}}},
        "aggs": {"by_cat": {"terms": {"field": "cat", "size": 5}}, "avg_score": {"avg": {"field": "score"}}},
        "size": 5,
    }, 20)
    sess.close()

    return {
        "docs_indexed": total_docs,
        "bulk_docs_per_s": round(total_docs / bulk_elapsed, 1),
        "bulk_chunk_1k_stats": pct_stats(bulk_lats, bulk_elapsed, len(bulk_lats)),
        "bm25_search": bm25,
        "vector_knn_search": knn,
        "hybrid_bm25_vector": hybrid,
        "aggs_and_highlight": aggs_hl,
        "rdb_rss_mib_after_es": es_rss,
    }


def bench_s3_suite(s3_port, token, pct_stats):
    base = f"http://127.0.0.1:{s3_port}/rdb"
    auth = {"Authorization": f"Bearer {token}"}

    # 1. 16KB small objects concurrent PUT + Content-MD5 + GET (64 objects x 8 workers)
    small_body = b"S" * (16 * 1024)
    small_md5 = base64.b64encode(hashlib.md5(small_body).digest()).decode()
    def put_small(i):
        s0 = time.perf_counter()
        r = requests.put(f"{base}/small/obj_{i:04d}", headers={**auth, "Content-MD5": small_md5}, data=small_body, timeout=15)
        assert r.status_code in (200, 201), f"s3 put small failed: {r.status_code} {r.text}"
        return (time.perf_counter() - s0) * 1000.0
    def get_small(i):
        s0 = time.perf_counter()
        r = requests.get(f"{base}/small/obj_{i:04d}", headers=auth, timeout=15)
        assert r.status_code == 200 and len(r.content) == len(small_body)
        return (time.perf_counter() - s0) * 1000.0

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=8) as pool:
        put_s_lats = list(pool.map(put_small, range(64)))
    put_s_el = time.perf_counter() - t0
    t1 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=8) as pool:
        get_s_lats = list(pool.map(get_small, range(64)))
    get_s_el = time.perf_counter() - t1

    # 2. 4MB large objects concurrent PUT/GET (8 objects x 4 workers)
    big_body = bytes(range(256)) * (16 * 1024)  # 4 MiB
    big_md5 = base64.b64encode(hashlib.md5(big_body).digest()).decode()
    def put_big(i):
        s0 = time.perf_counter()
        r = requests.put(f"{base}/big/blob_{i:02d}", headers={**auth, "Content-MD5": big_md5}, data=big_body, timeout=30)
        assert r.status_code in (200, 201)
        return (time.perf_counter() - s0) * 1000.0
    def get_big(i):
        s0 = time.perf_counter()
        r = requests.get(f"{base}/big/blob_{i:02d}", headers=auth, timeout=30)
        assert r.status_code == 200 and len(r.content) == len(big_body)
        return (time.perf_counter() - s0) * 1000.0

    t2 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=4) as pool:
        put_b_lats = list(pool.map(put_big, range(8)))
    put_b_el = time.perf_counter() - t2
    t3 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=4) as pool:
        get_b_lats = list(pool.map(get_big, range(8)))
    get_b_el = time.perf_counter() - t3

    # 3. HTTP Range GET (bytes=0-65535 -> 206 Partial Content)
    rlats, t4 = [], time.perf_counter()
    for _ in range(30):
        s0 = time.perf_counter()
        r = requests.get(f"{base}/big/blob_00", headers={**auth, "Range": "bytes=0-65535"}, timeout=15)
        assert r.status_code == 206 and len(r.content) == 65536
        rlats.append((time.perf_counter() - s0) * 1000.0)

    # 4. ListObjectsV2 + HEAD metadata latency + honest Multipart Upload probe
    list_lats, t5 = [], time.perf_counter()
    list_count = 0
    for _ in range(30):
        s0 = time.perf_counter()
        lr = requests.get(f"{base}?list-type=2&prefix=small/&max-keys=100", headers=auth, timeout=15)
        assert lr.status_code == 200
        list_count = lr.text.count("<Key>")
        list_lats.append((time.perf_counter() - s0) * 1000.0)
    list_st = pct_stats(list_lats, time.perf_counter() - t5, 30)
    list_st["keys_listed"] = list_count

    head_lats, t6 = [], time.perf_counter()
    for _ in range(30):
        s0 = time.perf_counter()
        hr = requests.head(f"{base}/big/blob_00", headers=auth, timeout=15)
        assert hr.status_code == 200 and hr.headers.get("Content-Length") == str(4 * 1024 * 1024)
        head_lats.append((time.perf_counter() - s0) * 1000.0)
    head_st = pct_stats(head_lats, time.perf_counter() - t6, 30)

    mp_t0 = time.perf_counter()
    init_r = requests.post(f"{base}/mp/assembled.bin?uploads", headers=auth, timeout=15)
    if init_r.status_code == 200:
        root_xml = ET.fromstring(init_r.text)
        upload_id = next(el.text for el in root_xml.iter() if el.tag.endswith("UploadId"))
        p1_data, p2_data = b"A" * (1024 * 1024), b"B" * (1024 * 1024)
        r1 = requests.put(f"{base}/mp/assembled.bin?partNumber=1&uploadId={upload_id}", headers=auth, data=p1_data, timeout=20)
        r2 = requests.put(f"{base}/mp/assembled.bin?partNumber=2&uploadId={upload_id}", headers=auth, data=p2_data, timeout=20)
        assert r1.status_code == 200 and r2.status_code == 200
        e1, e2 = r1.headers.get("ETag", ""), r2.headers.get("ETag", "")
        comp_xml = f"<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{e1}</ETag></Part><Part><PartNumber>2</PartNumber><ETag>{e2}</ETag></Part></CompleteMultipartUpload>"
        cr = requests.post(f"{base}/mp/assembled.bin?uploadId={upload_id}", headers=auth, data=comp_xml.encode(), timeout=20)
        assert cr.status_code == 200
        vr = requests.get(f"{base}/mp/assembled.bin", headers=auth, timeout=20)
        assert vr.status_code == 200 and len(vr.content) == 2 * 1024 * 1024
        mp_info = {"supported": True, "ok": True, "elapsed_ms": round((time.perf_counter() - mp_t0) * 1000.0, 2), "bytes": 2 * 1024 * 1024}
    else:
        mp_info = {
            "supported": False,
            "http_status": init_r.status_code,
            "note": "rdb S3 supports single-PUT (up to 1GiB) + Content-MD5 + Range 206 + ListObjectsV2 + HEAD; Multipart Upload API returns 405 MethodNotAllowed",
        }

    put_s_st = pct_stats(put_s_lats, put_s_el, 64)
    put_s_st["mb_per_s"] = round((64 * 16 / 1024.0) / put_s_el, 1)
    get_s_st = pct_stats(get_s_lats, get_s_el, 64)
    get_s_st["mb_per_s"] = round((64 * 16 / 1024.0) / get_s_el, 1)
    put_b_st = pct_stats(put_b_lats, put_b_el, 8)
    put_b_st["mb_per_s"] = round((8 * 4.0) / put_b_el, 1)
    get_b_st = pct_stats(get_b_lats, get_b_el, 8)
    get_b_st["mb_per_s"] = round((8 * 4.0) / get_b_el, 1)

    return {
        "small_16kb_put_md5": put_s_st,
        "small_16kb_get": get_s_st,
        "large_4mb_put_md5": put_b_st,
        "large_4mb_get": get_b_st,
        "range_get_64kb_206": pct_stats(rlats, time.perf_counter() - t4, 30),
        "list_objects_v2": list_st,
        "head_4mb_object": head_st,
        "multipart_upload_probe": mp_info,
    }
