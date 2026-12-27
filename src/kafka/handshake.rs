//! The two P0 handshake APIs: ApiVersions (18) and Metadata (3).
//!
//! Version policy (the registry lives in [`super`]):
//! - ApiVersions v0-v3; v3 is flexible. An out-of-range version gets a
//!   v0-body UNSUPPORTED_VERSION reply carrying the full supported list
//!   (the documented client fallback parse).
//! - Metadata v0-v8; v8 is the advertised max so the flexible v9+ (UUID
//!   topic ids) never appears. v8 adds the authorized-ops bitmasks; both
//!   are emitted as the "unset" sentinel (this front has no ACL model).

use crate::cluster_port::{self, ReadPreference};
use crate::kafka::catalog;
use crate::kafka::errors;
use crate::kafka::frame::{
    put_array_len, put_bool, put_i16, put_i32, put_nullable_string, put_string, Reader,
};
use crate::state::{self, Shared};
use crate::storage_port::keyspace::log_partition_prefix;

/// Single-broker identity (advertised in Metadata; also the leader /
/// only replica of every partition).
pub const NODE_ID: i32 = 1;
/// "Authorized operations unknown" per the protocol default.
const AUTHORIZED_OPS_UNSET: i32 = i32::MIN;

/// Broker advertisement derived from the `kafka_bind` address: the bind
/// host/port, wildcard hosts rewritten to `localhost`. The explicit
/// `kafka_advertised_host`/`kafka_advertised_port` overrides (empty/0
/// = unset) win over the derived values -- binding 0.0.0.0 while
/// advertising a reachable address is the production pattern.
pub fn advertise(bind: &str, host_override: &str, port_override: i32) -> (String, i32) {
    let (host, port) = match bind.rsplit_once(':') {
        Some((h, p)) => (h, p),
        None => ("localhost", "9092"),
    };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let host = if !host_override.is_empty() {
        host_override
    } else if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "localhost"
    } else {
        host
    };
    let port = if port_override != 0 {
        port_override
    } else {
        port.parse().unwrap_or(9092)
    };
    (host.to_string(), port)
}

/// ApiVersions response body (0..=3). Entries come from the registry
/// so the advertised set can never drift from dispatch; the SASL pair
/// (17/36) joins the table only when the broker runs with a configured
/// `kafka_token` (empty token = the pre-SASL advertised surface).
pub fn api_versions_body(version: i16, error: i16, sasl_enabled: bool) -> Vec<u8> {
    let mut out = Vec::new();
    put_i16(&mut out, error);
    let ranges = super::advertised_apis(sasl_enabled);
    if version >= 3 {
        // v3 layout (Kafka protocol page): error_code, [api_versions]
        // compact array, throttle_time_ms, body TAG_BUFFER -- the
        // throttle lands AFTER the array in every ApiVersions version
        // (mis-ordering aborts librdkafka's ApiVersion parser).
        crate::kafka::frame::put_compact_array_len(&mut out, ranges.len());
        for (key, lo, hi) in ranges {
            put_i16(&mut out, key);
            put_i16(&mut out, lo);
            put_i16(&mut out, hi);
            crate::kafka::frame::put_empty_tagged_fields(&mut out);
        }
        put_i32(&mut out, 0); // throttle_time_ms
        crate::kafka::frame::put_empty_tagged_fields(&mut out);
    } else {
        put_array_len(&mut out, ranges.len());
        for (key, lo, hi) in ranges {
            put_i16(&mut out, key);
            put_i16(&mut out, lo);
            put_i16(&mut out, hi);
        }
        if version >= 1 {
            put_i32(&mut out, 0); // throttle_time_ms (after the array on v1/v2)
        }
    }
    out
}

/// Metadata request topic list: null array = all topics.
#[derive(Debug)]
pub enum TopicRequest {
    All,
    Names(Vec<Option<String>>),
}

/// Parse a Metadata request body for v0-v8 (classic framing).
pub fn parse_metadata_req(body: &mut Reader<'_>, version: i16) -> Option<TopicRequest> {
    let topics = match body.array_len()? {
        None => TopicRequest::All,
        Some(n) => {
            let mut names = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                names.push(body.nullable_string()?);
            }
            TopicRequest::Names(names)
        }
    };
    if version >= 4 {
        body.boolean()?; // allow_auto_topic_creation
    }
    if version >= 8 {
        body.boolean()?; // include_cluster_authorized_operations (v8-10)
        body.boolean()?; // include_topic_authorized_operations (v8+)
    }
    Some(topics)
}

/// One topic entry of the Metadata response.
pub struct TopicMeta {
    pub name: String,
    pub error: i16,
    pub partitions: Vec<i32>,
}

/// Handle a Metadata request: resolve topics against the Lite catalog,
/// encode the v0-v8 body.
pub fn handle_metadata(
    body: &mut Reader<'_>,
    version: i16,
    shared: &Shared,
    ad: &(String, i32),
) -> Result<Vec<u8>, String> {
    let req = parse_metadata_req(body, version).ok_or("malformed metadata request")?;
    let names: Vec<Option<String>> = match req {
        TopicRequest::All => catalog::list_topics(&shared.store)?
            .into_iter()
            .map(|t| Some(String::from_utf8_lossy(&t).into_owned()))
            .collect(),
        TopicRequest::Names(n) => n,
    };
    let mut topics = Vec::with_capacity(names.len());
    for name in names {
        let (name, ok) = match name {
            Some(n) if !n.is_empty() => (n, true),
            _ => (String::new(), false), // null/empty name: unknown topic
        };
        let partitions = if ok {
            catalog::partitions_of_layout(
                &shared.store,
                shared.conf.keyspace_layout,
                name.as_bytes(),
            )?
        } else {
            Vec::new()
        };
        let error = if partitions.is_empty() {
            errors::UNKNOWN_TOPIC_OR_PARTITION
        } else {
            errors::NONE
        };
        topics.push(TopicMeta {
            name,
            error,
            partitions,
        });
    }
    let (controller_id, brokers) = cluster_brokers(shared, ad);
    let mut leaders = Vec::with_capacity(topics.len());
    for t in &topics {
        let mut p_leaders = Vec::with_capacity(t.partitions.len());
        for &p in &t.partitions {
            p_leaders.push(partition_leader_and_epoch(shared, ad, &t.name, p));
        }
        leaders.push(p_leaders);
    }
    Ok(metadata_body_cluster(
        version,
        &topics,
        controller_id,
        &brokers,
        &leaders,
    ))
}

/// Cluster broker endpoint advertised in Kafka `Metadata` / `FindCoordinator`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerEndpoint {
    pub node_id: i32,
    pub host: String,
    pub port: i32,
}

/// Resolve advertised broker topology from `ClusterRuntimePort` + cluster peers.
/// Single-node / standalone returns exact `(NODE_ID, [(NODE_ID, ad.0, ad.1)])`.
pub fn cluster_brokers(shared: &Shared, ad: &(String, i32)) -> (i32, Vec<BrokerEndpoint>) {
    let cp = state::cluster_runtime(shared);
    let snap = cluster_port::cluster_topology_snapshot(&cp);
    let mut peers = snap.peer_addrs;
    if let Ok(topo) = shared.topology.read() {
        for addr in &topo.stable_addrs {
            if !addr.is_empty() && !peers.contains(addr) {
                peers.push(addr.clone());
            }
        }
    }
    peers.retain(|p| !p.is_empty());
    peers.sort();
    peers.dedup();
    if peers.len() <= 1 {
        return (
            NODE_ID,
            vec![BrokerEndpoint {
                node_id: NODE_ID,
                host: ad.0.clone(),
                port: ad.1,
            }],
        );
    }
    let mut local_id = NODE_ID;
    let mut out = Vec::with_capacity(peers.len());
    for (idx, addr) in peers.iter().enumerate() {
        let id = (idx + 1) as i32;
        if addr == &shared.conf.bind || addr == &snap.local_addr {
            local_id = id;
            out.push(BrokerEndpoint {
                node_id: id,
                host: ad.0.clone(),
                port: ad.1,
            });
        } else {
            let (host, port) = parse_host_port(addr, ad.1);
            out.push(BrokerEndpoint {
                node_id: id,
                host,
                port,
            });
        }
    }
    (local_id, out)
}

/// Partition leader broker id + leader_epoch (`-1` on standalone for wire compat).
pub fn partition_leader_and_epoch(
    shared: &Shared,
    ad: &(String, i32),
    topic: &str,
    partition: i32,
) -> (i32, i32) {
    let cp = state::cluster_runtime(shared);
    let (local_id, brokers) = cluster_brokers(shared, ad);
    if cluster_port::is_standalone(&cp) && brokers.len() <= 1 {
        return (NODE_ID, -1);
    }
    let key = log_partition_prefix(topic, partition.max(0) as u32);
    if let Ok(route) = cluster_port::route_read(&cp, &key, ReadPreference::Leader) {
        let leader = brokers
            .iter()
            .find(|b| format!("{}:{}", b.host, b.port) == route.leader_addr)
            .map(|b| b.node_id)
            .unwrap_or(local_id);
        let epoch = if cluster_port::is_standalone(&cp) {
            -1
        } else {
            route.epoch.term as i32
        };
        return (leader, epoch);
    }
    (local_id, -1)
}

/// Deterministic coordinator broker for `group_key` across cluster peers.
pub fn coordinator_broker(shared: &Shared, ad: &(String, i32), group_key: &str) -> BrokerEndpoint {
    let (_, brokers) = cluster_brokers(shared, ad);
    if brokers.len() <= 1 {
        return brokers.into_iter().next().unwrap_or(BrokerEndpoint {
            node_id: NODE_ID,
            host: ad.0.clone(),
            port: ad.1,
        });
    }
    let h = group_key
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(131).wrapping_add(b as u64));
    brokers[(h as usize) % brokers.len()].clone()
}

fn parse_host_port(addr: &str, default_port: i32) -> (String, i32) {
    match addr.rsplit_once(':') {
        Some((h, p)) => (
            h.trim_matches(|c| c == '[' || c == ']').to_string(),
            p.parse().unwrap_or(default_port),
        ),
        None => (addr.to_string(), default_port),
    }
}

/// Metadata response body, v0-v8 (single-broker convenience wrapper).
pub fn metadata_body(version: i16, topics: Vec<TopicMeta>, ad: &(String, i32)) -> Vec<u8> {
    let brokers = [BrokerEndpoint {
        node_id: NODE_ID,
        host: ad.0.clone(),
        port: ad.1,
    }];
    let leaders: Vec<Vec<(i32, i32)>> = topics
        .iter()
        .map(|t| vec![(NODE_ID, -1); t.partitions.len()])
        .collect();
    metadata_body_cluster(version, &topics, NODE_ID, &brokers, &leaders)
}

/// Metadata response body, v0-v8, with cluster broker topology & partition leaders.
pub fn metadata_body_cluster(
    version: i16,
    topics: &[TopicMeta],
    controller_id: i32,
    brokers: &[BrokerEndpoint],
    leaders: &[Vec<(i32, i32)>],
) -> Vec<u8> {
    let mut out = Vec::new();
    if version >= 1 {
        put_i32(&mut out, 0); // throttle_time_ms
    }
    put_array_len(&mut out, brokers.len());
    for b in brokers {
        put_i32(&mut out, b.node_id);
        put_string(&mut out, &b.host);
        put_i32(&mut out, b.port);
        if version >= 1 {
            put_nullable_string(&mut out, None); // rack
        }
    }
    if version >= 3 {
        put_nullable_string(&mut out, Some("rdb-lite")); // cluster_id
    }
    put_i32(&mut out, controller_id);
    let replica_ids: Vec<i32> = brokers.iter().map(|b| b.node_id).collect();
    put_array_len(&mut out, topics.len());
    for (ti, t) in topics.iter().enumerate() {
        put_i16(&mut out, t.error);
        put_string(&mut out, &t.name);
        if version >= 1 {
            put_bool(&mut out, false); // is_internal
        }
        put_array_len(&mut out, t.partitions.len());
        for (pi, &p) in t.partitions.iter().enumerate() {
            let (leader, leader_epoch) = leaders
                .get(ti)
                .and_then(|row| row.get(pi))
                .copied()
                .unwrap_or((controller_id, -1));
            put_i16(&mut out, errors::NONE);
            put_i32(&mut out, p);
            put_i32(&mut out, leader);
            if version >= 7 {
                put_i32(&mut out, leader_epoch);
            }
            put_array_len(&mut out, replica_ids.len());
            for &rid in &replica_ids {
                put_i32(&mut out, rid);
            }
            put_array_len(&mut out, replica_ids.len());
            for &rid in &replica_ids {
                put_i32(&mut out, rid);
            }
            if version >= 5 {
                put_array_len(&mut out, 0); // offline_replicas (v5+)
            }
        }
        if version >= 8 {
            put_i32(&mut out, AUTHORIZED_OPS_UNSET);
        }
    }
    if version >= 8 {
        put_i32(&mut out, AUTHORIZED_OPS_UNSET);
    }
    out
}

#[cfg(test)]
#[path = "handshake_tests.rs"]
mod tests;
