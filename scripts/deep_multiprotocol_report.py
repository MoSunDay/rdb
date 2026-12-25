"""Pure-functional (0 class) Markdown report renderer for 12-2 multi-protocol benchmarks."""


def c(d):
    if not isinstance(d, dict) or "ops_per_s" not in d:
        return f"不支持 ({d.get('note', '-')})" if isinstance(d, dict) else "-"
    return f"**{d['ops_per_s']:.1f}** ops/s (p50 {d['p50_ms']}ms / p99 {d['p99_ms']}ms)"


def render_mp_report(r):
    rd = r["redis_6_0_16"]
    rr = r["rdb_orkv_resp"]
    lines = [
        "# 12-2 · 多协议真机硬碰硬横评报告（rdb RESP vs Redis 6.0.16 + Kafka / AMQP / ES / S3）",
        "",
        "## 1. rdb RESP (ORkv 强持久) vs 原生 Redis 6.0.16（内存 / AOF everysec / AOF always）",
        "",
        "| 负载 | Redis 6 (纯内存) | Redis 6 (AOF everysec) | Redis 6 (AOF always 强持久) | rdb ORkv (GroupCommitSync 强持久) |",
        "|---|---|---|---|---|",
    ]
    for label, k in (
        ("单命令 SET", "single_set"),
        ("单命令 GET", "single_get"),
        ("Pipeline-16 SET", "pipeline16_set"),
        ("Pipeline-16 GET", "pipeline16_get"),
        ("Pipeline-64 SET", "pipeline64_set"),
        ("Pipeline-64 GET", "pipeline64_get"),
        ("Hash (HSET+HGETALL)", "hash_hset_hgetall"),
        ("ZSet (ZADD+ZRANGEBYSCORE)", "zset_zadd_zrangebyscore"),
        ("Streams (XADD+XREADGROUP)", "streams_xadd_xreadgroup"),
        ("List (LPUSH+RPOP)", "list_lpush_rpop"),
        ("HyperLogLog (PFADD+PFCOUNT)", "hyperloglog_pfadd_pfcount"),
        ("PubSub (PUBLISH->RECV)", "pubsub_publish_recv"),
    ):
        lines.append(f"| {label} | {c(rd['mem_only'][k])} | {c(rd['aof_everysec'][k])} | {c(rd['aof_always'][k])} | {c(rr[k])} |")
    lines.append(
        f"| **服务端常驻内存 (VmRSS)** | {rd['mem_only']['server_rss_mib']} MiB | "
        f"{rd['aof_everysec']['server_rss_mib']} MiB | {rd['aof_always']['server_rss_mib']} MiB | **{rr['server_rss_mib']} MiB** |"
    )

    k = r["rdb_kafka_wire"]
    lines += [
        "",
        "## 2. Kafka Wire 深度压测（Batch 大小 / 4 种压缩 / 幂等多分区 / 消费组）",
        "",
        f"- **Batch 吞吐**：1KB `{k['batch_sizes']['1KB']['ops_per_s']} rec/s` ({k['batch_sizes']['1KB']['mb_per_s']} MB/s) | "
        f"64KB `{k['batch_sizes']['64KB']['ops_per_s']} rec/s` ({k['batch_sizes']['64KB']['mb_per_s']} MB/s) | "
        f"256KB `{k['batch_sizes']['256KB']['ops_per_s']} rec/s` (**{k['batch_sizes']['256KB']['mb_per_s']} MB/s**)",
        "- **64KB 四大压缩算法实测**："
        + " | ".join(
            f"`{n}`: {v['ops_per_s']} rec/s (wire {v['wire_batch_bytes']} B, p50 {v['p50_ms']}ms)"
            for n, v in k["compression_codecs_64kb"].items()
        ),
        f"- **幂等 Producer (`InitProducerId={k['idempotent_producer_id']}`) 多分区扇出**："
        f"p1 `{k['partition_fanout_idempotent']['p1']['ops_per_s']} rec/s` | "
        f"p8 `{k['partition_fanout_idempotent']['p8']['ops_per_s']} rec/s` | "
        f"p32 `{k['partition_fanout_idempotent']['p32']['ops_per_s']} rec/s`",
        f"- **消费组 OffsetCommit+OffsetFetch**：{c(k['consumer_group_offset_commit_fetch'])}",
    ]

    a = r["rdb_amqp_lapin"]
    ex = a["exchanges_and_confirms"]
    sr = a["sigkill_recovery"]
    lines += [
        "",
        "## 3. AMQP 0-9-1 真实官方 `lapin` v4 压测与 `SIGKILL` 零丢恢复",
        "",
        f"- Direct: {c(ex['direct'])} | Topic: {c(ex['topic'])} | Fanout: {c(ex['fanout'])}",
        f"- Persistent + Publisher Confirms (200 条): {c(ex['persistent_confirmed_200'])}",
        f"- **`SIGKILL` 崩溃恢复**：发布 `{sr['published_persistent']}` -> 重启恢复 **`{sr['recovered_after_sigkill']}`**（`zero_loss={sr['zero_loss']}`，重启就绪 `{sr['restart_ready_ms']} ms`，200 条全消费完成 `{sr['full_200_msg_drain_ms']} ms`）",
    ]

    es = r["rdb_elasticsearch_http"]
    lines += [
        "",
        f"## 4. Elasticsearch HTTP 深度压测（{es["docs_indexed"]:,} 文档 Bulk / BM25 / KNN / Hybrid / Aggs+Highlight）",
        "",
        f"- Bulk 写入：**`{es['bulk_docs_per_s']} docs/s`**（{es["docs_indexed"]:,} 文档，RSS `{es['rdb_rss_mib_after_es']} MiB`）",
        f"- BM25 全文检索：{c(es['bm25_search'])} (hits={es['bm25_search']['hits_returned']})",
        f"- Vector KNN 检索：{c(es['vector_knn_search'])} (hits={es['vector_knn_search']['hits_returned']})",
        f"- Hybrid BM25+Vector：{c(es['hybrid_bm25_vector'])} (hits={es['hybrid_bm25_vector']['hits_returned']})",
        f"- Aggregations + Highlight：{c(es['aggs_and_highlight'])} (hits={es['aggs_and_highlight']['hits_returned']})",
    ]

    s3 = r["rdb_s3_http"]
    lines += [
        "",
        "## 5. S3 HTTP 深度压测（16KB / 4MB / Content-MD5 / Range 206 / Multipart）",
        "",
        f"- 16KB 小对象（8 并发 + MD5）：PUT `{s3['small_16kb_put_md5']['ops_per_s']} ops/s` ({s3['small_16kb_put_md5']['mb_per_s']} MB/s, p50 {s3['small_16kb_put_md5']['p50_ms']}ms) | "
        f"GET `{s3['small_16kb_get']['ops_per_s']} ops/s` ({s3['small_16kb_get']['mb_per_s']} MB/s, p50 {s3['small_16kb_get']['p50_ms']}ms)",
        f"- 4MB 大对象（4 并发 + MD5）：PUT **`{s3['large_4mb_put_md5']['mb_per_s']} MB/s`** (p50 {s3['large_4mb_put_md5']['p50_ms']}ms) | "
        f"GET **`{s3['large_4mb_get']['mb_per_s']} MB/s`** (p50 {s3['large_4mb_get']['p50_ms']}ms)",
        f"- Range GET (64KB HTTP 206)：{c(s3['range_get_64kb_206'])}",
        f"- ListObjectsV2 (64 keys)：{c(s3['list_objects_v2'])} | HEAD (4MB)：{c(s3['head_4mb_object'])}",
        f"- Multipart Upload 实测探测：`supported={s3['multipart_upload_probe']['supported']}`"
        + (f"（HTTP `{s3['multipart_upload_probe'].get('http_status')}`，{s3['multipart_upload_probe'].get('note')}）" if not s3["multipart_upload_probe"]["supported"] else f"（{s3['multipart_upload_probe']['elapsed_ms']} ms）"),
        "",
    ]
    return "\n".join(lines)
