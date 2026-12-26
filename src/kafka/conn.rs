//! Kafka per-connection loop: read one int32-length-prefixed frame,
//! parse the request header, dispatch by api key, write the framed
//! response back (correlation id echoed; flexible versions get the
//! tagged-field header tail).
//!
//! Error policy: malformed frames / oversized lengths / unsupported
//! versions of non-ApiVersions APIs end the connection (the broker
//! behavior -- there is no version-independent error body for those);
//! ApiVersions itself always answers, so every client bootstrap works.

use std::sync::atomic::{AtomicI64, Ordering};
use bytes::BytesMut;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use crate::kafka::batch_codec::{self, KafkaReply, ReplySeg};
use crate::kafka::coordinator::{self, CoordRuntime};
use crate::kafka::errors;
use crate::kafka::fetch;
use crate::kafka::frame::{parse_req_header, put_resp_header, Reader};
use crate::kafka::handshake;
use crate::kafka::{admin, sasl};
use crate::kafka::{admin_configs, admin_topics};
use crate::kafka::{
    api_flexible, api_name, api_supported, API_KEY_API_VERSIONS, API_KEY_CREATE_PARTITIONS,
    API_KEY_CREATE_TOPICS, API_KEY_DELETE_GROUPS, API_KEY_DELETE_RECORDS, API_KEY_DELETE_TOPICS,
    API_KEY_DESCRIBE_CONFIGS, API_KEY_DESCRIBE_GROUPS, API_KEY_FETCH, API_KEY_FIND_COORDINATOR,
    API_KEY_HEARTBEAT, API_KEY_INIT_PRODUCER_ID, API_KEY_JOIN_GROUP, API_KEY_LEAVE_GROUP,
    API_KEY_LIST_GROUPS, API_KEY_LIST_OFFSETS, API_KEY_METADATA, API_KEY_OFFSET_COMMIT,
    API_KEY_OFFSET_FETCH, API_KEY_OFFSET_FOR_LEADER_EPOCH, API_KEY_PRODUCE,
    API_KEY_SASL_AUTHENTICATE, API_KEY_SASL_HANDSHAKE, API_KEY_SYNC_GROUP,
};
use crate::kafka::{idempotent, log_adapter};
use crate::kafka::{offsets_commit, offsets_query, produce};
use crate::monitor;
use crate::state::Shared;

/// Largest request frame accepted (16 MiB: broker-side headroom over
/// the ~1 MiB librdkafka default batches, 6x tighter than Kafka's
/// 100 MiB socket cap so one connection cannot pin 100 MiB).
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const PREAUTH_MAX_FRAME_BYTES: usize = 64 * 1024;
const PREAUTH_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SHRINK_THRESHOLD: usize = 256 * 1024;
/// Idle-read cutoff (Kafka's connections.max.idle.ms default 10min).
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Built-in connection cap when `kafka_max_connections` is 0.
const DEFAULT_MAX_CONNS: i64 = 4096;

/// Live kafka connections (process-wide; the front has one listener).
static LIVE_CONNS: AtomicI64 = AtomicI64::new(0);

/// Admission guard: counts one connection from accept to close, so
/// every early return (peer close, malformed frame, cap eviction)
/// releases its slot.
struct ConnGuard;

impl ConnGuard {
    /// `None` = at/over the cap (the socket is dropped = closed).
    fn enter(cap: i64) -> Option<ConnGuard> {
        if LIVE_CONNS.fetch_add(1, Ordering::AcqRel) >= cap {
            LIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(ConnGuard)
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        LIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Drive one connection until it errors or the peer closes. Frame
/// buffers are REUSED across the loop (grown on demand, never freed
/// per frame) and the idle-read cutoff closes silent connections
/// (Kafka's connections.max.idle.ms behavior).
pub async fn handle_conn(sock: TcpStream, shared: Arc<Shared>, coord: Arc<CoordRuntime>) {
    let cap = if shared.conf.kafka_max_connections > 0 {
        shared.conf.kafka_max_connections
    } else {
        DEFAULT_MAX_CONNS
    };
    let Some(_guard) = ConnGuard::enter(cap) else {
        eprintln!("[kafka] connection refused: at cap {cap}");
        return;
    };
    let ad = handshake::advertise(
        &shared.conf.kafka_bind,
        &shared.conf.kafka_advertised_host,
        shared.conf.kafka_advertised_port,
    );
    let peer_host = sock
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let (rd_raw, mut wr) = sock.into_split();
    let mut rd = tokio::io::BufReader::with_capacity(64 * 1024, rd_raw);
    let mut payload = BytesMut::with_capacity(16 * 1024);
    // SASL PLAIN gate (per connection): a non-empty `kafka_token`
    // holds every non-handshake api behind one successful
    // SaslAuthenticate; an empty token starts authenticated (zero
    // behavior change, all existing e2e run without a token).
    let mut auth = sasl::new_conn_auth(shared.conf.kafka_token.clone());
    let preauth_deadline = tokio::time::Instant::now() + PREAUTH_TIMEOUT;

    loop {
        let mut len_buf = [0u8; 4];
        let hdr_res = if auth.authed {
            tokio::time::timeout(IDLE_TIMEOUT, rd.read_exact(&mut len_buf)).await
        } else {
            tokio::time::timeout_at(preauth_deadline, rd.read_exact(&mut len_buf)).await
        };
        match hdr_res {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    eprintln!("[kafka] read frame length failed: {e}");
                }
                return;
            }
            Err(_) => return, // idle / pre-auth cutoff
        }
        let len = i32::from_be_bytes(len_buf);
        let max_frame = if auth.authed {
            MAX_FRAME_BYTES
        } else {
            PREAUTH_MAX_FRAME_BYTES
        };
        if len < 0 || len as usize > max_frame {
            eprintln!("[kafka] dropping connection: frame length {len}");
            return;
        }
        let target = len as usize;
        payload.clear();
        let body_deadline = if auth.authed {
            tokio::time::Instant::now() + IDLE_TIMEOUT
        } else {
            preauth_deadline
        };
        if target <= 128 * 1024 {
            payload.resize(target, 0);
            match tokio::time::timeout_at(body_deadline, rd.read_exact(&mut payload)).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    if e.kind() != std::io::ErrorKind::UnexpectedEof {
                        eprintln!("[kafka] read frame body failed: {e}");
                    }
                    return;
                }
                Err(_) => return,
            }
        } else {
            let mut chunk = [0u8; 64 * 1024];
            while payload.len() < target {
                let want = (target - payload.len()).min(chunk.len());
                match tokio::time::timeout_at(body_deadline, rd.read(&mut chunk[..want])).await {
                    Ok(Ok(0)) => return,
                    Ok(Ok(n)) => payload.extend_from_slice(&chunk[..n]),
                    Ok(Err(e)) => {
                        eprintln!("[kafka] read frame body failed: {e}");
                        return;
                    }
                    Err(_) => return,
                }
            }
        }
        let reply = match process(&payload, &shared, &ad, &coord, &peer_host, &mut auth).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[kafka] closing connection: {e}");
                return;
            }
        };
        if payload.capacity() > SHRINK_THRESHOLD {
            payload = BytesMut::with_capacity(16 * 1024);
        }
        let Some(reply) = reply else {
            continue;
        };
        if i32::try_from(reply.len()).is_err() {
            eprintln!("[kafka] reply exceeds i32::MAX bytes; closing connection");
            return;
        }
        let wr_res = tokio::time::timeout(
            WRITE_TIMEOUT,
            batch_codec::write_kafka_reply(&mut wr, &reply),
        )
        .await;
        match wr_res
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("[kafka] write reply failed: {e}");
                return;
            }
            Err(_) => {
                eprintln!("[kafka] write reply timed out");
                return;
            }
        }
        // A SASL failure answered its error frame and is done: close
        // after the flush (the broker behavior for a broken handshake).
        if auth.close_after {
            return;
        }
    }
}

/// One request frame -> one response frame (header + body); `Ok(None)`
/// = no response frame at all (Produce with acks=0, the spec behavior).
///
/// `auth` is the connection's SASL state: with a configured
/// `kafka_token` every api outside the pre-auth whitelist (ApiVersions
/// and the SASL pair) closes the connection until SaslAuthenticate
/// succeeds and flips `auth.authed`.
async fn process(
    payload: &[u8],
    shared: &Arc<Shared>,
    ad: &(String, i32),
    coord: &Arc<CoordRuntime>,
    peer_host: &str,
    auth: &mut sasl::ConnAuth,
) -> Result<Option<KafkaReply>, String> {
    let started = Instant::now();
    // The header's own shape depends on the requested api version, so
    // peek key/version before choosing the flexible tail.
    let mut probe = Reader::new(payload);
    let api_key = probe.i16().ok_or("missing api_key")?;
    let api_version = probe.i16().ok_or("missing api_version")?;
    let flexible = api_flexible(api_key, api_version);
    let (header, mut body) =
        parse_req_header(payload, flexible).ok_or("malformed request header")?;
    let api_label = api_name(api_key);
    // Pre-auth gate (only ever engaged with a configured token):
    // drop unauthenticated traffic outside the whitelist without a
    // reply, so nothing about the API surface leaks pre-auth.
    if !sasl::allowed(auth, api_key) {
        return Err(format!("{api_label} before authentication: closing"));
    }
    // Long-poll time the FETCH handler spent parked (0 for every
    // other api): subtracted from the latency observation so the
    // histogram measures handler work, not the client's max_wait.
    let mut parked_ms: u64 = 0;
    let body_opt = match api_key {
        API_KEY_API_VERSIONS => {
            if api_supported(api_key, api_version) {
                Some(handshake::api_versions_body(
                    api_version,
                    errors::NONE,
                    sasl::enabled(&auth.token),
                ))
            } else {
                // Spec fallback: v0 body + the full supported list, so
                // the client can renegotiate from the error reply.
                Some(handshake::api_versions_body(
                    0,
                    errors::UNSUPPORTED_VERSION,
                    sasl::enabled(&auth.token),
                ))
            }
        }
        API_KEY_SASL_HANDSHAKE if sasl::enabled(&auth.token) => {
            if !sasl::api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            let out = sasl::handle_handshake(&mut body, api_version)?;
            auth.close_after |= out.close;
            Some(out.body)
        }
        API_KEY_SASL_AUTHENTICATE if sasl::enabled(&auth.token) => {
            if !sasl::api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            let out = sasl::handle_authenticate(&mut body, api_version, &auth.token)?;
            auth.close_after |= out.close;
            auth.authed |= out.authed;
            Some(out.body)
        }
        API_KEY_METADATA => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(handshake::handle_metadata(
                &mut body,
                api_version,
                shared,
                ad,
            )?)
        }
        API_KEY_PRODUCE => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            // None = acks=0: the broker sends NO response frame.
            produce::handle_produce_arc(&mut body, api_version, shared).await?
        }
        API_KEY_LIST_OFFSETS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(offsets_query::handle_list_offsets(
                &mut body,
                api_version,
                shared,
            )?)
        }
        API_KEY_FETCH => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            let (mut body_segs, parked) =
                fetch::handle_fetch_vectored(&mut body, api_version, shared).await?;
            parked_ms = parked;
            let mut resp_hdr = Vec::with_capacity(8);
            put_resp_header(
                &mut resp_hdr,
                header.correlation_id,
                flexible && api_supported(api_key, api_version),
            );
            let mut segs = Vec::with_capacity(body_segs.len() + 1);
            segs.push(ReplySeg::Owned(resp_hdr));
            segs.append(&mut body_segs);
            let total_len: usize = segs.iter().map(ReplySeg::len).sum();
            monitor::observe_kafka_latency(
                &shared.monitor,
                api_label,
                (started.elapsed().as_secs_f64() * 1000.0) - parked_ms as f64,
            );
            return Ok(Some(KafkaReply::Vectored { total_len, segs }));
        }
        API_KEY_OFFSET_COMMIT => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(offsets_commit::handle_offset_commit(&mut body, api_version, shared, coord).await?)
        }
        API_KEY_OFFSET_FETCH => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(offsets_commit::handle_offset_fetch(
                &mut body,
                api_version,
                shared,
            )?)
        }
        API_KEY_FIND_COORDINATOR => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(coordinator::api::handle_find_coordinator_in(
                &mut body,
                api_version,
                shared,
                ad,
            )?)
        }
        API_KEY_JOIN_GROUP => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(
                coordinator::group_api::handle_join_group(
                    &mut body,
                    api_version,
                    coord,
                    shared,
                    header.client_id.as_deref(),
                    peer_host,
                )
                .await?,
            )
        }
        API_KEY_HEARTBEAT => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(coordinator::api::handle_heartbeat(&mut body, api_version, coord).await?)
        }
        API_KEY_LEAVE_GROUP => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(coordinator::api::handle_leave_group_in(
                &mut body,
                api_version,
                coord,
                shared,
            )?)
        }
        API_KEY_SYNC_GROUP => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(
                coordinator::group_api::handle_sync_group_in(&mut body, api_version, coord, shared)
                    .await?,
            )
        }
        API_KEY_DESCRIBE_GROUPS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(coordinator::api::handle_describe_groups(
                &mut body,
                api_version,
                coord,
            )?)
        }
        API_KEY_LIST_GROUPS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin::handle_list_groups(&mut body, api_version, shared, coord).await?)
        }
        API_KEY_CREATE_TOPICS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin_topics::handle_create_topics(&mut body, api_version, shared).await?)
        }
        API_KEY_DELETE_TOPICS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin_topics::handle_delete_topics(&mut body, api_version, shared).await?)
        }
        API_KEY_DELETE_RECORDS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(log_adapter::handle_delete_records(&mut body, api_version, shared).await?)
        }
        API_KEY_INIT_PRODUCER_ID => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(idempotent::handle_init_producer_id(
                &mut body,
                api_version,
                shared,
            )?)
        }
        API_KEY_CREATE_PARTITIONS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin_topics::handle_create_partitions(&mut body, api_version, shared).await?)
        }
        API_KEY_DESCRIBE_CONFIGS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin_configs::handle_describe_configs(
                &mut body,
                api_version,
                shared,
            )?)
        }
        API_KEY_OFFSET_FOR_LEADER_EPOCH => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin_configs::handle_offset_for_leader_epoch(
                &mut body,
                api_version,
                shared,
            )?)
        }
        API_KEY_DELETE_GROUPS => {
            if !api_supported(api_key, api_version) {
                return Err(format!("{} v{} unsupported", api_label, api_version));
            }
            Some(admin::handle_delete_groups(&mut body, api_version, shared, coord).await?)
        }
        _ => Some(handshake::api_versions_body(
            0,
            errors::UNSUPPORTED_VERSION,
            sasl::enabled(&auth.token),
        )),
    };
    let Some(body_bytes) = body_opt else {
        // acks=0 Produce promised NO response frame -- still observed
        // (fire-and-forget traffic counts toward the histogram too).
        monitor::observe_kafka_latency(
            &shared.monitor,
            api_label,
            started.elapsed().as_secs_f64() * 1000.0,
        );
        return Ok(None);
    };
    // A flexible response header only exists for flexible AND supported
    // versions (the v0 error fallback is a v0 response) -- EXCEPT
    // ApiVersions, which per KIP-511 always answers with the classic
    // v0 header (correlation id only) so pre-negotiation clients can
    // parse the error code; librdkafka hardcodes the same exception.
    let mut out = Vec::with_capacity(body_bytes.len() + 8);
    put_resp_header(
        &mut out,
        header.correlation_id,
        flexible && api_supported(api_key, api_version) && api_key != API_KEY_API_VERSIONS,
    );
    out.extend_from_slice(&body_bytes);
    monitor::observe_kafka_latency(
        &shared.monitor,
        api_label,
        (started.elapsed().as_secs_f64() * 1000.0) - parked_ms as f64,
    );
    Ok(Some(KafkaReply::Owned(out)))
}
