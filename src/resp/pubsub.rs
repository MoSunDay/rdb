//! Lock-free RESP2 & RESP3 Pub/Sub broker (`13-3`):
//! `PUBLISH`, `SUBSCRIBE`, `UNSUBSCRIBE`, `PSUBSCRIBE`, `PUNSUBSCRIBE`,
//! and `PUBSUB CHANNELS | NUMSUB | NUMPAT` backed by sharded `DashMap`s.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::mpsc;

use crate::resp::codec::{
    append_array, append_bulk, append_error, append_int, append_string,
};
use crate::resp::resp3;

/// Pre-encoded zero-copy outbound Pub/Sub frame (`19-3`: RESP2 `*3`/`*4` bytes;
/// RESP3 swaps only the leading `*` byte to `>` on write).
#[derive(Debug, Clone)]
pub struct PubSubPush(pub Bytes);

/// Pre-encode a `message` frame ONCE into a shared [`Bytes`] for zero-copy fan-out.
pub fn encode_message_frame(channel: &[u8], payload: &[u8]) -> PubSubPush {
    let mut buf = Vec::with_capacity(32 + channel.len() + payload.len());
    buf.extend_from_slice(b"*3\r\n$7\r\nmessage\r\n");
    append_bulk(&mut buf, channel);
    append_bulk(&mut buf, payload);
    PubSubPush(Bytes::from(buf))
}

/// Pre-encode a `pmessage` frame ONCE into a shared [`Bytes`] for zero-copy fan-out.
pub fn encode_pmessage_frame(pattern: &[u8], channel: &[u8], payload: &[u8]) -> PubSubPush {
    let mut buf = Vec::with_capacity(40 + pattern.len() + channel.len() + payload.len());
    buf.extend_from_slice(b"*4\r\n$8\r\npmessage\r\n");
    append_bulk(&mut buf, pattern);
    append_bulk(&mut buf, channel);
    append_bulk(&mut buf, payload);
    PubSubPush(Bytes::from(buf))
}

pub(crate) struct SubEntry {
    pub(crate) client_id: u64,
    pub(crate) tx: mpsc::UnboundedSender<PubSubPush>,
}

/// Shared broker hub attached to `WaitHub` (zero global lock).
#[derive(Default)]
pub struct PubSubHub {
    pub(crate) channels: DashMap<Vec<u8>, Vec<SubEntry>>,
    pub(crate) patterns: DashMap<Vec<u8>, Vec<SubEntry>>,
    pub(crate) pattern_subs: AtomicUsize,
}

/// Construct a fresh [`PubSubHub`].
pub fn new_hub() -> PubSubHub {
    PubSubHub::default()
}

/// Per-connection subscription state; `Drop` removes all entries from `hub`.
pub struct PubSubSession {
    pub(crate) client_id: u64,
    hub: Arc<PubSubHub>,
    channels: HashSet<Vec<u8>>,
    patterns: HashSet<Vec<u8>>,
    pub(crate) tx: mpsc::UnboundedSender<PubSubPush>,
    rx: mpsc::UnboundedReceiver<PubSubPush>,
}

impl Drop for PubSubSession {
    fn drop(&mut self) {
        clear_all_subs(self);
    }
}

/// Create a new per-connection [`PubSubSession`].
pub fn new_session(client_id: u64, hub: Arc<PubSubHub>) -> PubSubSession {
    let (tx, rx) = mpsc::unbounded_channel();
    PubSubSession {
        client_id,
        hub,
        channels: HashSet::new(),
        patterns: HashSet::new(),
        tx,
        rx,
    }
}

/// True while this connection holds at least one channel or pattern subscription.
pub fn is_active(s: &PubSubSession) -> bool {
    !s.channels.is_empty() || !s.patterns.is_empty()
}

pub fn sub_count(s: &PubSubSession) -> usize {
    s.channels.len() + s.patterns.len()
}

/// Await the next pushed Pub/Sub message for this connection.
pub async fn recv_push(s: &mut PubSubSession) -> Option<PubSubPush> {
    s.rx.recv().await
}

/// Non-blocking drain of any already-queued pushes.
pub fn try_recv_push(s: &mut PubSubSession) -> Option<PubSubPush> {
    s.rx.try_recv().ok()
}

fn clear_all_subs(s: &mut PubSubSession) {
    let cid = s.client_id;
    for ch in s.channels.drain() {
        remove_entry(&s.hub.channels, &ch, cid);
    }
    for pat in s.patterns.drain() {
        remove_entry(&s.hub.patterns, &pat, cid);
        s.hub.pattern_subs.fetch_sub(1, Ordering::AcqRel);
    }
}

fn remove_entry(map: &DashMap<Vec<u8>, Vec<SubEntry>>, key: &[u8], client_id: u64) {
    let mut empty = false;
    if let Some(mut list) = map.get_mut(key) {
        list.retain(|e| e.client_id != client_id);
        empty = list.is_empty();
    }
    if empty {
        map.remove_if(key, |_, v| v.is_empty());
    }
}

fn add_entry(
    map: &DashMap<Vec<u8>, Vec<SubEntry>>,
    key: Vec<u8>,
    client_id: u64,
    tx: &mpsc::UnboundedSender<PubSubPush>,
) {
    let mut list = map.entry(key).or_default();
    if !list.iter().any(|e| e.client_id == client_id) {
        list.push(SubEntry {
            client_id,
            tx: tx.clone(),
        });
    }
}

/// Append a pre-encoded push frame in RESP2 (`*`) or RESP3 (`>`) via single memcpy (`19-3`).
#[inline]
pub fn append_push_msg(out: &mut Vec<u8>, msg: &PubSubPush, proto: u8) {
    let raw = msg.0.as_ref();
    if proto >= 3 && !raw.is_empty() {
        out.push(b'>');
        out.extend_from_slice(&raw[1..]);
    } else {
        out.extend_from_slice(raw);
    }
}

fn append_sub_ack(out: &mut Vec<u8>, kind: &[u8], name: Option<&[u8]>, count: usize, proto: u8) {
    resp3::append_push_header(out, 3, proto);
    append_bulk(out, kind);
    match name {
        Some(n) => append_bulk(out, n),
        None => resp3::append_null(out, proto),
    }
    append_int(out, count as i64);
}

/// Handle connection-scoped Pub/Sub commands (`SUBSCRIBE`, `UNSUBSCRIBE`, `PSUBSCRIBE`,
/// `PUNSUBSCRIBE`) and enforce Redis subscribed-mode restrictions (`PING`/`QUIT`/`RESET`).
/// Returns `true` if handled here (caller must not forward to `process_command`).
pub fn try_handle_conn_cmd(
    s: &mut PubSubSession,
    args: &[Vec<u8>],
    proto: u8,
    out: &mut Vec<u8>,
    close: &mut bool,
) -> bool {
    let Some(first_b) = args.first() else {
        return false;
    };
    let cmd = String::from_utf8_lossy(first_b).to_ascii_lowercase();
    match cmd.as_str() {
        "subscribe" => {
            if args.len() < 2 {
                append_error(out, "ERR wrong number of arguments for 'subscribe' command");
                return true;
            }
            for ch in &args[1..] {
                if s.channels.insert(ch.clone()) {
                    add_entry(&s.hub.channels, ch.clone(), s.client_id, &s.tx);
                }
                append_sub_ack(out, b"subscribe", Some(ch), sub_count(s), proto);
            }
            true
        }
        "unsubscribe" => {
            let targets: Vec<Vec<u8>> = if args.len() == 1 {
                s.channels.iter().cloned().collect()
            } else {
                args[1..].to_vec()
            };
            if targets.is_empty() {
                append_sub_ack(out, b"unsubscribe", None, sub_count(s), proto);
            } else {
                for ch in targets {
                    if s.channels.remove(&ch) {
                        remove_entry(&s.hub.channels, &ch, s.client_id);
                    }
                    append_sub_ack(out, b"unsubscribe", Some(&ch), sub_count(s), proto);
                }
            }
            true
        }
        "psubscribe" => {
            if args.len() < 2 {
                append_error(out, "ERR wrong number of arguments for 'psubscribe' command");
                return true;
            }
            for pat in &args[1..] {
                if s.patterns.insert(pat.clone()) {
                    add_entry(&s.hub.patterns, pat.clone(), s.client_id, &s.tx);
                    s.hub.pattern_subs.fetch_add(1, Ordering::AcqRel);
                }
                append_sub_ack(out, b"psubscribe", Some(pat), sub_count(s), proto);
            }
            true
        }
        "punsubscribe" => {
            let targets: Vec<Vec<u8>> = if args.len() == 1 {
                s.patterns.iter().cloned().collect()
            } else {
                args[1..].to_vec()
            };
            if targets.is_empty() {
                append_sub_ack(out, b"punsubscribe", None, sub_count(s), proto);
            } else {
                for pat in targets {
                    if s.patterns.remove(&pat) {
                        remove_entry(&s.hub.patterns, &pat, s.client_id);
                        s.hub.pattern_subs.fetch_sub(1, Ordering::AcqRel);
                    }
                    append_sub_ack(out, b"punsubscribe", Some(&pat), sub_count(s), proto);
                }
            }
            true
        }
        _ if is_active(s) => {
            match cmd.as_str() {
                "ping" => {
                    if proto >= 3 {
                        if let Some(msg) = args.get(1) {
                            append_bulk(out, msg);
                        } else {
                            append_string(out, "PONG");
                        }
                    } else {
                        append_array(out, 2);
                        append_bulk(out, b"pong");
                        append_bulk(out, args.get(1).map(Vec::as_slice).unwrap_or(b""));
                    }
                }
                "quit" => {
                    append_string(out, "OK");
                    *close = true;
                }
                "reset" => {
                    clear_all_subs(s);
                    append_string(out, "RESET");
                }
                _ => {
                    append_error(
                        out,
                        &format!(
                            "ERR Can't execute '{cmd}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context"
                        ),
                    );
                }
            }
            true
        }
        _ => false,
    }
}
