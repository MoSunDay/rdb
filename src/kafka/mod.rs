//! Kafka wire-protocol front (P0 skeleton): a protocol-only adapter in
//! the `sql::front` mold -- the Lite engine keeps serving Redis Streams
//! verbs; this front translates the Kafka handshakes onto it.
//!
//! Mapping (see `features/kafka-front.md`): topic = Lite parent,
//! partition = Lite child queue, offset = entry ordinal. The front now
//! spans the bootstrap pair (ApiVersions 18 + Metadata 3), the data
//! plane (Produce/Fetch/ListOffsets/OffsetCommit/OffsetFetch), group
//! coordination, and the P3 backfill admin set (CreateTopics/
//! DeleteTopics/CreatePartitions/DescribeConfigs/OffsetForLeaderEpoch)
//! -- the advertised surface grew 15 -> 20 apis (22 with SASL).
//!
//! Lifecycle mirrors `resp::serve`/`sql::front::serve`: [`bind`] the
//! configured `kafka_bind`, [`serve`] accepts and spawns one task per
//! connection (`conn::handle_conn` owns the frame loop). Empty
//! `kafka_bind` disables the front; the backup listener never wires it.

pub mod admin;
pub mod admin_configs;
#[cfg(test)]
#[path = "admin_configs_tests.rs"]
mod admin_configs_tests;
pub mod admin_topics;
#[cfg(test)]
#[path = "admin_topics_tests.rs"]
mod admin_topics_tests;
pub mod batch_codec;
pub mod catalog;
#[cfg(feature = "kafka-codecs")]
pub mod codec;
#[cfg(all(test, feature = "kafka-codecs"))]
#[path = "codec_tests.rs"]
mod codec_tests;
pub mod conn;
pub mod coordinator;
pub mod elr_coalescer;
pub mod errors;
pub mod extent_log;
pub mod fast_path;
pub mod fetch;
pub mod fetch_records;
#[cfg(test)]
#[path = "fetch_tests.rs"]
mod fetch_tests;
pub mod frame;
pub mod handshake;
pub mod idempotent;
pub mod kblk_log;
pub mod ledger;
pub mod log_adapter;
pub mod mapping;
pub mod offsets_commit;
#[cfg(test)]
#[path = "offsets_commit_tests.rs"]
mod offsets_commit_tests;
pub mod offsets_query;
pub mod produce;
#[cfg(test)]
#[path = "produce_tests.rs"]
mod produce_tests;
pub mod record;
pub mod sasl;
pub mod topic_store;

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

use crate::state;

// ---- api registry ---------------------------------------------------------

pub const API_KEY_PRODUCE: i16 = 0; // P1
pub const API_KEY_FETCH: i16 = 1; // P2
pub const API_KEY_LIST_OFFSETS: i16 = 2; // P1
pub const API_KEY_METADATA: i16 = 3; // P0
pub const API_KEY_OFFSET_COMMIT: i16 = 8; // P2
pub const API_KEY_OFFSET_FETCH: i16 = 9; // P2
pub const API_KEY_FIND_COORDINATOR: i16 = 10; // P3
pub const API_KEY_JOIN_GROUP: i16 = 11; // P3
pub const API_KEY_HEARTBEAT: i16 = 12; // P3
pub const API_KEY_LEAVE_GROUP: i16 = 13; // P3
pub const API_KEY_SYNC_GROUP: i16 = 14; // P3
pub const API_KEY_DESCRIBE_GROUPS: i16 = 15; // P3
pub const API_KEY_LIST_GROUPS: i16 = 16; // admin (Batch 2)
pub const API_KEY_SASL_HANDSHAKE: i16 = 17; // SASL PLAIN (Batch 2)
pub const API_KEY_API_VERSIONS: i16 = 18; // P0
pub const API_KEY_CREATE_TOPICS: i16 = 19; // topic admin (P3 backfill)
pub const API_KEY_DELETE_TOPICS: i16 = 20;
pub const API_KEY_DELETE_RECORDS: i16 = 21;
pub const API_KEY_INIT_PRODUCER_ID: i16 = 22; // topic admin (P3 backfill)
pub const API_KEY_OFFSET_FOR_LEADER_EPOCH: i16 = 23; // constant answer (P3)
pub const API_KEY_DESCRIBE_CONFIGS: i16 = 32; // stub (P3 backfill)
pub const API_KEY_SASL_AUTHENTICATE: i16 = 36; // SASL PLAIN (Batch 2)
pub const API_KEY_CREATE_PARTITIONS: i16 = 37; // topic admin (P3 backfill)
pub const API_KEY_DELETE_GROUPS: i16 = 42; // admin (Batch 2)

/// Implemented api keys with their supported version ranges, sorted by
/// key (the ApiVersions body order). The SASL pair (17/36) is NOT in
/// this table: it is advertised and dispatched only when `kafka_token`
/// is configured (see [`advertised_apis`]) -- with an empty token the
/// wire surface is byte-identical to the pre-SASL broker.
pub fn implemented_apis() -> Vec<(i16, i16, i16)> {
    vec![
        (API_KEY_PRODUCE, 0, 3),
        (API_KEY_FETCH, 0, 10),
        (API_KEY_LIST_OFFSETS, 0, 5),
        (API_KEY_METADATA, 0, 8),
        (API_KEY_OFFSET_COMMIT, 0, 2),
        (API_KEY_OFFSET_FETCH, 0, 7),
        (API_KEY_FIND_COORDINATOR, 0, 1),
        (API_KEY_JOIN_GROUP, 0, 4),
        (API_KEY_HEARTBEAT, 0, 4),
        (API_KEY_LEAVE_GROUP, 0, 2),
        (API_KEY_SYNC_GROUP, 0, 4),
        (API_KEY_DESCRIBE_GROUPS, 0, 3),
        (API_KEY_LIST_GROUPS, 0, 1),
        (API_KEY_API_VERSIONS, 0, 3),
        (API_KEY_CREATE_TOPICS, 0, 4),
        (API_KEY_DELETE_TOPICS, 0, 3),
        (API_KEY_DELETE_RECORDS, 0, 1),
        (API_KEY_INIT_PRODUCER_ID, 0, 1),
        (API_KEY_OFFSET_FOR_LEADER_EPOCH, 0, 3),
        (API_KEY_DESCRIBE_CONFIGS, 0, 3),
        (API_KEY_CREATE_PARTITIONS, 0, 1),
        (API_KEY_DELETE_GROUPS, 0, 1),
    ]
}

/// The ApiVersions answer for a broker whose SASL face is on
/// (`kafka_token` non-empty): the implemented table plus SaslHandshake
/// and SaslAuthenticate, key-sorted like the rest of the body.
pub fn advertised_apis(sasl_enabled: bool) -> Vec<(i16, i16, i16)> {
    let mut apis = implemented_apis();
    if sasl_enabled {
        apis.push((API_KEY_SASL_HANDSHAKE, 0, 1));
        apis.push((API_KEY_SASL_AUTHENTICATE, 0, 1));
        apis.sort_by_key(|(k, _, _)| *k);
    }
    apis
}

/// Version range of an implemented api; `None` = unknown api key.
pub fn api_range(key: i16) -> Option<(i16, i16)> {
    implemented_apis()
        .into_iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, lo, hi)| (lo, hi))
}

/// `true` when `version` of `key` is dispatchable.
pub fn api_supported(key: i16, version: i16) -> bool {
    api_range(key)
        .map(|(lo, hi)| version >= lo && version <= hi)
        .unwrap_or(false)
}

/// Whether key+version uses flexible (tagged/compact) framing. Only
/// the implemented flexible apis matter today: ApiVersions v3+
/// (Metadata caps below its flexible v9), SyncGroup v4+ and Heartbeat
/// v4+ (canonical gates from the Kafka message schemas; JoinGroup
/// turns flexible at v6, LeaveGroup v4, FindCoordinator v3,
/// DescribeGroups v5 -- all above our caps). The P3 admin set is
/// deliberately all-classic: ListOffsets v6+, CreateTopics v5+,
/// DeleteTopics v4+, OffsetForLeaderEpoch v4+, DescribeConfigs v4+,
/// CreatePartitions v2+ are the flexible gates, every cap sits below
/// its gate (librdkafka negotiates 5 / 4 / 3 / 2 / 1 / 1 here). Note
/// ApiVersions v3 still answers with the CLASSIC v0 response header
/// (KIP-511), see conn.rs.
pub fn api_flexible(key: i16, version: i16) -> bool {
    (key == API_KEY_API_VERSIONS && version >= 3)
        || (key == API_KEY_SYNC_GROUP && version >= 4)
        || (key == API_KEY_HEARTBEAT && version >= 4)
        || (key == API_KEY_OFFSET_FETCH && version >= 6)
}

/// Log/metric label for an api key (P1+ keys pre-named).
pub fn api_name(key: i16) -> &'static str {
    match key {
        API_KEY_PRODUCE => "Produce",
        API_KEY_FETCH => "Fetch",
        API_KEY_METADATA => "Metadata",
        API_KEY_OFFSET_COMMIT => "OffsetCommit",
        API_KEY_OFFSET_FETCH => "OffsetFetch",
        API_KEY_FIND_COORDINATOR => "FindCoordinator",
        API_KEY_JOIN_GROUP => "JoinGroup",
        API_KEY_HEARTBEAT => "Heartbeat",
        API_KEY_LEAVE_GROUP => "LeaveGroup",
        API_KEY_SYNC_GROUP => "SyncGroup",
        API_KEY_DESCRIBE_GROUPS => "DescribeGroups",
        API_KEY_LIST_GROUPS => "ListGroups",
        API_KEY_CREATE_TOPICS => "CreateTopics",
        API_KEY_DELETE_TOPICS => "DeleteTopics",
        API_KEY_DELETE_RECORDS => "DeleteRecords",
        API_KEY_INIT_PRODUCER_ID => "InitProducerId",
        API_KEY_SASL_HANDSHAKE => "SaslHandshake",
        API_KEY_API_VERSIONS => "ApiVersions",
        API_KEY_SASL_AUTHENTICATE => "SaslAuthenticate",
        API_KEY_OFFSET_FOR_LEADER_EPOCH => "OffsetForLeaderEpoch",
        API_KEY_DESCRIBE_CONFIGS => "DescribeConfigs",
        API_KEY_CREATE_PARTITIONS => "CreatePartitions",
        API_KEY_DELETE_GROUPS => "DeleteGroups",
        _ => "UnknownApi",
    }
}

// ---- listener -------------------------------------------------------------

/// Bind the kafka listener; same contract/error text as `resp::bind`.
pub fn bind(addr: &str) -> Result<TcpListener, String> {
    let std_listener =
        std::net::TcpListener::bind(addr).map_err(|e| format!("listen {addr} failed: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("listen {addr} failed: {e}"))?;
    TcpListener::from_std(std_listener).map_err(|e| format!("listen {addr} failed: {e}"))
}

/// Accept loop: one task per connection, 10ms backoff on accept errors
/// (same policy as `resp::serve`). One coordinator runtime per process
/// (P3): membership lives in it, the background sweep expires members,
/// and every connection task shares it by Arc.
pub async fn serve(listener: TcpListener, shared: Arc<state::Shared>) -> ! {
    let coord = Arc::new(coordinator::CoordRuntime::new());
    coordinator::persist::restore_into_runtime(&state::storage_port(&shared), &coord);
    // Publish the runtime BEFORE the first accept so RESP-side wipes
    // (FLUSHDB evicts stale membership through the weak slot) can see
    // it from the very first connection onward.
    coordinator::publish(&coord);
    tokio::spawn(coordinator::session::run_sweep(Arc::clone(&coord)));
    loop {
        match listener.accept().await {
            Ok((sock, peer)) => {
                if !crate::utils::ip_allowed(&shared.conf.ip_list, peer) {
                    continue;
                }
                let _ = sock.set_nodelay(true);
                let shared = shared.clone();
                let coord = Arc::clone(&coord);
                tokio::spawn(conn::handle_conn(sock, shared, coord));
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_ranges() {
        assert_eq!(api_range(API_KEY_API_VERSIONS), Some((0, 3)));
        assert_eq!(api_range(API_KEY_METADATA), Some((0, 8)));
        assert_eq!(api_range(API_KEY_PRODUCE), Some((0, 3)));
        assert_eq!(api_range(API_KEY_LIST_OFFSETS), Some((0, 5)));
        assert_eq!(api_range(API_KEY_FETCH), Some((0, 10)), "v11 is flexible");
        assert_eq!(api_range(API_KEY_OFFSET_COMMIT), Some((0, 2)));
        assert_eq!(api_range(API_KEY_OFFSET_FETCH), Some((0, 7)));
        assert_eq!(api_range(999), None);
        assert!(api_supported(API_KEY_METADATA, 8));
        assert!(!api_supported(API_KEY_METADATA, 9), "v9 is flexible/UUID");
        assert!(!api_supported(API_KEY_API_VERSIONS, 4));
        assert!(api_supported(API_KEY_PRODUCE, 3), "v3 unlocks MSGVER2");
        assert!(!api_supported(API_KEY_PRODUCE, 4));
        assert!(api_supported(API_KEY_LIST_OFFSETS, 1));
        assert!(
            api_supported(API_KEY_LIST_OFFSETS, 5),
            "v5 = librdkafka pick"
        );
        assert!(!api_supported(API_KEY_LIST_OFFSETS, 6), "v6 is flexible");
        assert!(api_flexible(API_KEY_API_VERSIONS, 3));
        assert!(!api_flexible(API_KEY_METADATA, 8));
        assert!(!api_flexible(API_KEY_PRODUCE, 2), "produce stays classic");
        assert!(
            !api_flexible(API_KEY_LIST_OFFSETS, 5),
            "listoffsets stays classic"
        );
        assert!(api_supported(API_KEY_FETCH, 0));
        assert!(api_supported(API_KEY_FETCH, 10), "v10 = kmsg-era max");
        assert!(!api_supported(API_KEY_FETCH, 11), "v11 is flexible");
        assert!(!api_flexible(API_KEY_FETCH, 10), "fetch stays classic");
        assert!(api_supported(API_KEY_OFFSET_COMMIT, 2));
        assert!(api_supported(API_KEY_OFFSET_FETCH, 7));
        assert!(!api_supported(API_KEY_OFFSET_FETCH, 8), "v8 is flexible");
        // P3 coordinator ladder: classic up to the caps; SyncGroup and
        // Heartbeat turn flexible at v3 (JoinGroup only at v5).
        assert_eq!(api_range(API_KEY_FIND_COORDINATOR), Some((0, 1)));
        assert_eq!(api_range(API_KEY_JOIN_GROUP), Some((0, 4)));
        assert_eq!(api_range(API_KEY_HEARTBEAT), Some((0, 4)));
        assert_eq!(api_range(API_KEY_LEAVE_GROUP), Some((0, 2)));
        assert_eq!(api_range(API_KEY_SYNC_GROUP), Some((0, 4)));
        assert_eq!(api_range(API_KEY_DESCRIBE_GROUPS), Some((0, 3)));
        assert!(!api_flexible(API_KEY_JOIN_GROUP, 4), "v6 is flexible");
        assert!(!api_flexible(API_KEY_SYNC_GROUP, 3), "v4 is flexible");
        assert!(api_flexible(API_KEY_SYNC_GROUP, 4));
        assert!(api_flexible(API_KEY_HEARTBEAT, 4));
        assert!(!api_flexible(API_KEY_HEARTBEAT, 2));
        assert!(!api_flexible(API_KEY_HEARTBEAT, 3), "v4 is flexible");
        assert!(!api_flexible(API_KEY_LEAVE_GROUP, 2));
        assert!(!api_flexible(API_KEY_DESCRIBE_GROUPS, 3));
        // Admin (Batch 2): ListGroups 16 / DeleteGroups 42, v0-v1 both
        // (v2+ of either is flexible/tagged -- above the caps).
        assert_eq!(api_range(API_KEY_LIST_GROUPS), Some((0, 1)));
        assert_eq!(api_range(API_KEY_DELETE_GROUPS), Some((0, 1)));
        assert!(!api_flexible(API_KEY_LIST_GROUPS, 1));
        assert!(!api_flexible(API_KEY_DELETE_GROUPS, 1));
        // Topic-admin set (P3 backfill): all-classic caps chosen against
        // the canonical flexible gates (CreateTopics v5+, DeleteTopics
        // v4+, OffsetForLeaderEpoch v4+, DescribeConfigs v4+,
        // CreatePartitions v2+).
        assert_eq!(api_range(API_KEY_CREATE_TOPICS), Some((0, 4)));
        assert_eq!(api_range(API_KEY_DELETE_TOPICS), Some((0, 3)));
        assert_eq!(api_range(API_KEY_OFFSET_FOR_LEADER_EPOCH), Some((0, 3)));
        assert_eq!(api_range(API_KEY_DESCRIBE_CONFIGS), Some((0, 3)));
        assert_eq!(api_range(API_KEY_CREATE_PARTITIONS), Some((0, 1)));
        assert!(!api_flexible(API_KEY_CREATE_TOPICS, 4));
        assert!(!api_flexible(API_KEY_DELETE_TOPICS, 3));
        assert!(!api_flexible(API_KEY_DESCRIBE_CONFIGS, 3));
        // SASL pair: dispatched/advertised only with kafka_token set,
        // so it never enters the base registry/api_range.
        assert_eq!(api_range(API_KEY_SASL_HANDSHAKE), None);
        assert_eq!(api_range(API_KEY_SASL_AUTHENTICATE), None);
        assert_eq!(advertised_apis(false).len(), 22);
        let with_sasl = advertised_apis(true);
        assert_eq!(with_sasl.len(), 24);
        assert!(
            with_sasl.contains(&(API_KEY_SASL_HANDSHAKE, 0, 1))
                && with_sasl.contains(&(API_KEY_SASL_AUTHENTICATE, 0, 1)),
            "sasl rows advertised when the token is set"
        );
        assert!(with_sasl.windows(2).all(|w| w[0].0 < w[1].0));
        // Body order is sorted by key.
        let apis = implemented_apis();
        assert!(apis.windows(2).all(|w| w[0].0 < w[1].0));
    }
}
