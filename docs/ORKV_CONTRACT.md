# `rdb <-> ORkv` Long-Term Multi-Model & Native Cluster Contract (`v1.0`)

> **Scope & Ownership Boundary**
> - **`rdb`** (`/root/rdb`) owns **protocol frontends & query semantics**: MySQL Wire + SQLite/Turso/libSQL SQL dialect, Redis (RESP2/RESP3), Elasticsearch HTTP, Kafka Wire, RabbitMQ (AMQP 0-9-1), Turso/libSQL Hrana HTTP v2/v3, PostgreSQL v3 Wire (`PGWire`), and embedder/client SDKs (`rdb-sql-client`, `rdb-migrate-sqlite`).
> - **`ORkv`** (`/root/orkv`, OpenCoder Goal `pg-01MA88NXZQPCVPCPXSGSMTQ4WV`) owns **storage engine performance, durability, Multi-CF LSM/WAL/Log/JSONB/HTAP/Hybrid-Index primitives, and native Key-Range Region cluster HA (`orkv-cluster`)**.
> - **Hard Invariant (Zero Redis Slot Coupling)**: No `rdb` protocol frontend may import `topology::SLOT_NUMBER`, `router::RouteDecision::Moved`, or emit `<0..16383>/` physical key prefixes under `KeyspaceLayout::OrderedNative`. Legacy Redis 16,384-slot routing is quarantined behind `src/cluster_port/legacy_guard.rs` and Cargo feature `legacy-slot-cluster`, scheduled for retirement in Stage 2 (`06-2`).

---

## 1. Column Family Mapping (`orkv_core::types` <-> `rdb::storage_port::keyspace`)

All six CF IDs are frozen numeric constants identical across both repositories:

| CF Constant | Numeric ID (`CfId = u8`) | Primary Owners in `rdb` | Physical Access Pattern |
| --- | :---: | --- | --- |
| `CF_KV` | `0` | Redis RESP KV/DS, Streams, ES/Search, JSONB | Point Get/Put/MGet, Prefix Scan, DeleteRange |
| `CF_SQL_ROW` | `1` | SQL MVCC row versions (`0x1F`) | Contiguous PK-ordered 1-seek scans, MVCC GC |
| `CF_SQL_IDX` | `2` | SQL secondary/unique/composite/partial indexes (`0x1E`) | Prefix/range seek + covering scan |
| `CF_JSON_IDX` | `3` | JSONB inverted/path index & Vector/FT postings | Point/range lookup, hybrid search |
| `CF_MQ_META` | `4` | Kafka consumer offsets/groups, AMQP exchanges/queues/bindings (`0x06`) | Small transactional metadata scans |
| `CF_SYS` | `5` | SQL Catalog, TX Floor, Log watermarks, Columnar segment meta (`0x00`/`0x08`) | Low-volume durable control state |

---

## 2. Slot-Free Ordered Keyspace Encoding (`KeyspaceLayout::OrderedNative`)

Physical keys are strictly **contiguous and lexicographically ordered** without CRC16 16,384-slot scatter, enabling single-seek range scans and Key-Range Region splits (`orkv_cluster::split_region_by_key`):

| Namespace | Leading Byte(s) | Exact Binary Layout | Ordering Guarantee |
| --- | --- | --- | --- |
| KV / Redis DS | `b"kv/"` (`0x6B 0x76 0x2F`) | `b"kv/" ++ <ds_kind_payload>` | Lexicographic by user key; zero `CROSSSLOT` |
| SQL Row MVCC | `0x1F` | `0x1F ++ table_id(4B BE) ++ pk_bytes ++ 0x00 ++ !ts(8B BE)` | Grouped by `table_id`, then `pk`, newest `ts` first |
| SQL Index | `0x1E` | `0x1E ++ kind(1B) ++ table_id(4B BE) ++ col_pos(4B BE) ++ encoded_val ++ pk` | Contiguous index prefix/range scans |
| Append-Only Log | `0x04` | `0x04 ++ topic_len(2B BE) ++ topic ++ partition(4B BE) ++ offset(8B BE)` | Strict monotonic physical `offset` (never renumbered) |
| JSONB Document | `0x05` | `0x05 ++ coll_len(2B BE) ++ coll ++ doc_id` | Collection-scoped scans & path extraction |
| MQ Metadata | `0x06` | `0x06 ++ ns_len(2B BE) ++ ns ++ key` | Namespace-isolated Kafka/AMQP broker state |
| Search Document | `0x07` | `0x07 ++ idx_len(2B BE) ++ idx ++ doc_id` | Index-scoped docs + vector payloads |
| Columnar Meta | `0x08` | `0x08 ++ table_id(4B BE) ++ segment_id(8B BE)` | Per-table ordered segment catalog |
| System / Bounds | `0x00` | `0x00 ++ sub_tag ++ payload` | Catalog, `floor`, log `[earliest, next)` bounds |

- **Legacy Isolation Rule**: `cluster_port::legacy_guard::assert_no_slot_key_prefix` rejects any `"<0..16383>/"` key on slot-free native paths.

---

## 3. Eight-Port Symbol-to-Symbol Mapping (`rdb` <-> `/root/orkv/crates/*`)

Verified verbatim against `/root/orkv/crates/{orkv,orkv-core,orkv-tx,orkv-cluster}/src/lib.rs`:

| `rdb` Port & Entry Points (`src/storage_port/`, `src/cluster_port/`) | Exact `ORkv` Symbols (Stage 2 `06-1` / `06-2` Wiring) |
| --- | --- |
| **KV Port**: `kv_get`, `kv_put`, `kv_delete`, `kv_mget`, `kv_scan_prefix`, `kv_scan_range`, `kv_scan_reverse`, `kv_delete_range`, `kv_write_batch` | `orkv::{OrkvDb, open_orkv, open_orkv_with_mode, orkv_get, orkv_put, orkv_delete, orkv_mget, orkv_scan, orkv_delete_range, orkv_write_batch, orkv_flush, orkv_compact, orkv_close}`, `orkv_lsm::{new_write_batch, batch_put, batch_delete, batch_delete_range}` |
| **Ordered SQL Port**: `sql_put_row_version`, `sql_latest_row_version`, `sql_scan_table_versions`, `sql_put_index_entry`, `sql_scan_index_prefix` | `orkv::{orkv_put, orkv_scan, orkv_write_batch}` targeting `CF_SQL_ROW` (`0x1F`) & `CF_SQL_IDX` (`0x1E`) |
| **Tx Port**: `tx_begin`, `tx_put`, `tx_delete`, `tx_delete_range`, `tx_get`, `tx_savepoint`, `tx_rollback_to`, `tx_commit` | `orkv::{orkv_begin_tx, orkv_commit_tx}`, `orkv_tx::{TxManager, TxnSession, open_tx_manager, tx_begin, tx_get, tx_put, tx_delete, tx_delete_range, tx_scan, tx_savepoint, tx_rollback_to, tx_release_savepoint, tx_commit, tx_commit_with_epoch, tx_rollback, tx_watch, tx_prepare_2pc, tx_commit_2pc, tx_rollback_2pc}` |
| **Log & MQ Meta Port**: `log_bounds`, `log_append`, `log_fetch`, `log_truncate_before`, `mq_meta_{put,get,delete,scan}` | `orkv::{orkv_log_append, orkv_log_fetch}`, `orkv_log::AppendPayload`, `orkv::{orkv_put, orkv_get, orkv_delete, orkv_scan}` on `CF_MQ_META` |
| **JSONB Port**: `json_put`, `json_get`, `json_delete`, `json_extract_path` | `orkv::{orkv_json_put, orkv_json_get, orkv_json_query_eq}` (`CF_JSON_IDX`) |
| **Search & Hybrid Port**: `search_put_doc`, `search_get_doc`, `search_delete_doc`, `search_scan_docs` | `orkv::{orkv_open_hybrid_index, orkv_hybrid_search}` |
| **Columnar / HTAP Port**: `columnar_put_meta`, `columnar_list_metas`, `columnar_delete_meta` | `orkv::{orkv_open_htap_table, orkv_htap_aggregate}`, `orkv_cluster::{AnalyticalLearner, start_analytical_learner, learner_ingest_columnar_segment, learner_query_aggregate}` |
| **Backup & Scrub Port**: `create_checkpoint` (`BackupSummary`) | `orkv::{orkv_checkpoint, orkv_scrub}` (`orkv_lsm::{CheckpointMeta, ScrubReport}`) |
| **Cluster Runtime Port**: `ClusterRuntimePort::{Standalone, NativeCluster}`, `mode`, `is_writable_leader`, `check_write_fence`, `route_read`, `current_epoch`, `advance_region_epoch`, `split_region_route`, `cluster_topology_snapshot`, `health_and_readiness` | `orkv_cluster::{EngineMode, RegionRouter, RegionMeta, RegionEpoch, EpochFence, ControlPlane, LocalControlPlane, LeaderReplicator, FollowerServer, LeaderLease, FailoverCoordinator, open_epoch_fence, fence_check_write, fence_advance_epoch, fence_write_guard, router_route_key, split_region_by_key, migrate_region_physical, transfer_leader}`, `orkv::{orkv_is_standalone, orkv_healthz, orkv_readyz, orkv_prometheus_metrics}` |

---

## 4. Canonical Error Code Mapping (`OrkvError -> PortError -> Protocols`)

Verified against `/root/orkv/crates/orkv-core/src/error.rs` (all 10 variants):

| `orkv_core::OrkvError` | `rdb::storage_port::PortError` | MySQL / PGWire / Hrana | Redis RESP | ES HTTP | Kafka / AMQP |
| --- | --- | --- | --- | --- | --- |
| `NotFound(msg)` | `PortError::NotFound` | Empty set / `404` | `$-1` (nil) | `404 index/doc_not_found` | `UNKNOWN_TOPIC_OR_PARTITION` / `404 NOT_FOUND` |
| `Conflict(msg)` | `PortError::Conflict(msg)` | `1213` / `40001` (`SQLITE_BUSY` / serialization) | `*-1` (WATCH abort) | `409 version_conflict` | `CONCURRENT_TRANSACTIONS` / `405` |
| `StaleEpoch { region_id, expected, actual, leader_hint }` | `PortError::EpochStale { current_epoch: expected, leader_hint }` | `1290` / `40001` retryable | `-TRYAGAIN` (internal forward in `06-2`, zero `MOVED`) | `503 unavailable_shards` | `NOT_LEADER_OR_FOLLOWER (6)` / channel close `504` |
| `AlreadyExists(msg)` | `PortError::Conflict(msg)` | `1062` / `23505` Duplicate key | `:0` (`SET NX`) / `-ERR exists` | `409 resource_already_exists` | `TOPIC_ALREADY_EXISTS (36)` / `406 PRECONDITION_FAILED` |
| `InvalidArgument(msg)` | `PortError::InvalidArgument(msg)` | `1064` / `22023` | `-ERR ...` | `400 parsing/illegal_argument` | `INVALID_REQUEST (42)` / `503 COMMAND_INVALID` |
| `ResourceExhausted(msg)` | `PortError::Capacity(msg)` | `1114` / `53100` | `-OOM` / `-ERR capacity` | `429 es_rejected_execution` | `MESSAGE_TOO_LARGE (10)` / `320 CONNECTION_FORCED` |
| `Corruption(msg)` | `PortError::Corruption(msg)` | `1034` / `XX001` | `-ERR corruption` | `500 corrupt_index` | `CORRUPT_MESSAGE (2)` / `541 INTERNAL_ERROR` |
| `Io(err)` | `PortError::Io(msg)` | `1030` / `58030` | `-ERR io` | `500 io_exception` | `KAFKA_STORAGE_ERROR (56)` / `541 INTERNAL_ERROR` |
| `Unsupported(msg)` | `PortError::InvalidArgument(msg)` | `1235` / `0A000` | `-ERR unsupported` | `501 not_implemented` | `UNSUPPORTED_VERSION (35)` / `540 NOT_IMPLEMENTED` |
| `Internal(msg)` | `PortError::Io(msg)` | `1105` / `XX000` | `-ERR internal` | `500 internal_server_error` | `UNKNOWN_SERVER_ERROR (-1)` / `541 INTERNAL_ERROR` |

---

## 5. Epoch Fencing, Standalone Bypass & Cluster Lifecycle Invariants

1. **Standalone LocalBypass Zero-Overhead Guarantee**:
   - When `ClusterMode::Standalone` (`orkv_cluster::EngineMode::Standalone`), `route_read`, `is_writable_leader`, `check_write_fence`, and `health_and_readiness` execute with **0 network RPCs, 0 RwLock acquisitions, and 0 background cluster probes**.
2. **Epoch Fencing (Split-Brain Prevention)**:
   - Every region carries `RegionEpoch { conf_ver, term }`.
   - Any write whose `expected_epoch.term < route.epoch.term` or `expected_epoch.conf_ver < route.epoch.conf_ver` MUST be rejected with `WriteFenceResult::StaleEpoch` (`PortError::EpochStale`) carrying `leader_hint`.
   - `advance_region_epoch` MUST be strictly monotonic (`next >= route.epoch`).
3. **Key-Range Region Split & Physical Migration**:
   - `split_region_route` splits `[start, end)` into `[start, split_key)` + `[split_key, end)` and increments `conf_ver` on both regions without changing any physical key bytes.
   - Cross-node rebalancing uses `orkv_cluster::migrate_region_physical` + `transfer_leader`, never Redis `DUMP`/`RESTORE` per-key migration.

---

## 6. Checkpoint, Scrub, Metrics & Health Probes

- **Hot Backup**: `create_checkpoint(port, dest_dir)` maps directly to `orkv::orkv_checkpoint(&db, dest_dir)` returning `BackupSummary { dest_dir, last_seq, file_count, total_bytes }`. A checkpoint directory MUST be self-contained and re-openable as an independent `StoragePort` with identical data.
- **Integrity Scrub**: Stage 2 wires `/admin/scrub` directly to `orkv::orkv_scrub(&db)` (`ScrubReport`).
- **Observability**: `/metrics` merges `rdb` protocol metrics (`monitor_sql.rs`, `monitor.rs`) with `orkv::orkv_prometheus_metrics(&db)` (`orkv_wal_writes_total`, `orkv_op_latency_us_*`).
- **Health Endpoints**: `/healthz` and `/readyz` combine `cluster_port::health_and_readiness` with `orkv::{orkv_healthz, orkv_readyz}` (`ProbeStatus::Ok` -> HTTP `200`, `Degraded`/`Unhealthy` -> HTTP `503`).

---

## 7. Upgrade & Compatibility Gate Policy

1. **Contract Test Suite (`tests/store/storage_port_contract.rs`)** is the immutable acceptance gate across both Stage 1 (`StoragePort::LegacyRocks`) and Stage 2 (`StoragePort::Orkv`).
2. **Stage 2 Switchover Rule (`06-1` / `06-2`)**:
   - Do NOT start `06-1` until sister project `ORkv` (`pg-01MA88NXZQPCVPCPXSGSMTQ4WV`) reaches 100% completion and passes `board_sync.py audit`.
   - In `06-1`, only the backend factory in `storage_port_contract.rs` switches to `StoragePort::Orkv`; **all contract assertions MUST pass unchanged**.
   - In `06-2`, `LEGACY_SLOT_ALLOWLIST_STAGE1` shrinks to `[]` and `legacy-slot-cluster` is removed from `default`/`full` features.
