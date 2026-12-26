//! Consuming side: XREAD / XREADGROUP (+ XLEN). Both read commands take
//! a multi-stream STREAMS list (first half stream names, second half
//! ids); blocking reads park ONE waiter registered under every distinct
//! stream meta key via the dedicated park pool (see [`park_wait`]); XADD notifies both the
//! stream's and its parent topic's meta keys after its batch commits.
//! XREADGROUP `>` delivery hands entries to the NAMED consumer and
//! registers their PEL rows (see [`pel`]); explicit ids serve that
//! consumer's PEL history. XACK lives in [`ack`].

use std::time::{Duration, Instant};

use crate::command::Ctx;
use crate::resp::codec as resp;
use crate::store::ops;

use super::dlq;
use super::entries::{self, Entry};
use super::model::{self, EntryId, MetaRead};
use super::offset;
use super::ordered;
use super::park_wait::{park_target, remaining_ms, wait_targets, ParkTarget};
use super::pel;
use crate::monitor;
use crate::state;

pub(crate) struct ReadOpts {
    pub(crate) count: usize,
    pub(crate) block_ms: Option<u64>,
}

/// Parse `[COUNT n] [BLOCK ms]` starting at `i`; returns opts + next index.
pub(crate) fn parse_opts(args: &[Vec<u8>], mut i: usize) -> Option<(ReadOpts, usize)> {
    let mut opts = ReadOpts {
        count: 1000,
        block_ms: None,
    };
    while i < args.len() {
        if args[i].eq_ignore_ascii_case(b"COUNT") {
            let n = super::claim::parse_u64(args.get(i + 1)?)? as usize;
            if n == 0 {
                return None;
            }
            opts.count = n;
            i += 2;
        } else if args[i].eq_ignore_ascii_case(b"BLOCK") {
            opts.block_ms = Some(super::claim::parse_u64(args.get(i + 1)?)?);
            i += 2;
        } else {
            break;
        }
    }
    Some((opts, i))
}

pub(crate) fn nil_array(out: &mut Vec<u8>) {
    resp::append_raw(out, b"*-1\r\n");
}

/// One stream's contribution to a read reply: name plus entries
/// (always >= 1 -- streams with nothing are left out, and no stream
/// producing anything at all collapses to a nil array).
pub(crate) type StreamEntries = (Vec<u8>, Vec<Entry>);

// ---- STREAMS list ------------------------------------------------------

/// Per-stream read point of one STREAMS-list element.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ReadId {
    /// `>`: deliver entries past the group's delivered watermark.
    New,
    /// A fixed exclusive start: XREAD's read position (a resolved `$`
    /// too) or XREADGROUP's PEL-history start.
    After(EntryId),
}

/// One parsed STREAMS-list element.
#[derive(Clone)]
pub(crate) struct StreamSpec {
    pub(crate) stream: Vec<u8>,
    pub(crate) prefix: Vec<u8>,
    pub(crate) id: ReadId,
}

/// The fixed read position of a spec (XREAD specs and history specs are
/// always `After`; a stray `New` reads from the beginning).
pub(crate) fn spec_after(s: &StreamSpec) -> EntryId {
    match s.id {
        ReadId::After(a) => a,
        ReadId::New => model::MIN_ID,
    }
}

/// Split the tail after STREAMS into `(first-id index, stream count)`:
/// the first half of the remaining args names streams, the second half
/// holds one id per stream; an odd or empty tail is "Unbalanced" (the
/// parser cannot tell which stream lost its id).
pub(crate) fn split_streams_tail(args: &[Vec<u8>], i: usize) -> Option<(usize, usize)> {
    let n = args.len().checked_sub(i)?;
    if n == 0 || n % 2 != 0 {
        return None;
    }
    Some((i + n / 2, n / 2))
}

pub(crate) fn append_streams_reply(out: &mut Vec<u8>, results: &[StreamEntries]) {
    resp::append_array(out, results.len());
    for (name, entries) in results {
        resp::append_array(out, 2);
        resp::append_bulk(out, name);
        resp::append_array(out, entries.len());
        for e in entries {
            entries::append_entry_frame(out, e);
        }
    }
}

/// `XLEN <stream>`: retained entry count (0 for unknown streams).
pub async fn xlen(ctx: &mut Ctx<'_>) {
    if ctx.args.len() != 1 {
        return resp::append_error(ctx.out, "ERR wrong number of arguments for 'xlen' command");
    }
    let Some((stream, prefix)) = entries::stream_of(ctx, 0) else {
        return;
    };
    let len = match model::read_meta(
        &ctx.shared.store,
        &prefix,
        &stream,
        Some(ctx.shared.lite.as_ref()),
    ) {
        Ok(MetaRead::Live(m)) => m.len,
        Ok(MetaRead::Purged) => {
            entries::count_reap(ctx);
            0
        }
        _ => 0,
    };
    resp::append_int(ctx.out, len as i64);
}

// ---- XREADGROUP --------------------------------------------------------

const NOGROUP_PREFIX: &str = "NOGROUP No such key";

fn nogroup(out: &mut Vec<u8>, stream: &[u8], group: &[u8]) {
    resp::append_error(
        out,
        &format!(
            "{} '{}' or consumer group '{}'",
            NOGROUP_PREFIX,
            String::from_utf8_lossy(stream),
            String::from_utf8_lossy(group)
        ),
    );
}

/// Cached group state of one (stream, group); `None` when the group
/// does not exist (a store error degrades to a miss -- NOGROUP is the
/// safest visible outcome, same as the pre-split code).
fn group_state(ctx: &Ctx<'_>, s: &StreamSpec, group: &[u8]) -> Option<offset::GroupState> {
    let cache = &ctx.shared.lite.offsets;
    offset::load(cache, &ctx.shared.store, &s.prefix, &s.stream, group)
        .ok()
        .flatten()
}

/// Read-side gate for ORDERED `>` streams: could this consumer deliver
/// right now? Mirrors deliver_new's door -- in-flight window > 0 AND
/// ownership acquirable -- WITHOUT any of its side effects (no latch,
/// no acquire, no delivery), so a blocked reader can PARK on the closed
/// gate instead of spinning against it. `true` = gate closed: the
/// window is full or another consumer holds a fresh ownership lease.
fn ordered_gate_closed(
    shared: &state::Shared,
    s: &StreamSpec,
    group: &[u8],
    consumer: &[u8],
    st: &offset::GroupState,
) -> bool {
    if !st.ordered {
        return false;
    }
    // Same window arithmetic as deliver_new: pending counts live PEL
    // rows, acks free slots.
    if st.inflight_max.saturating_sub(st.pending) == 0 {
        return true;
    }
    !ordered::ownership_open(
        &shared.lite.owners,
        &s.stream,
        group,
        consumer,
        crate::ds::expire::now_ms(),
        shared.lite.lease_ms(),
    )
}

/// Cheap gate re-check for parked readers (runs after every waiter
/// registration): cached offset state and the owner map ONLY -- no
/// store IO, no latches -- so it never stalls the park loop. A missing
/// cache entry (the group was evicted by a reap/DESTROY) reads OPEN:
/// the loop head then re-validates the group authoritatively instead
/// of parking on a group that may be gone.
fn gate_open_cached(shared: &state::Shared, s: &StreamSpec, group: &[u8], consumer: &[u8]) -> bool {
    match offset::peek_cached(&shared.lite.offsets, &s.stream, group) {
        None => true,
        Some(st) => !ordered_gate_closed(shared, s, group, consumer, &st),
    }
}

/// Plain XREAD's park re-check: no group, no window, no owner -- its
/// targets are never gated, so the probe can never open.
pub(crate) fn never_gated(_: &StreamSpec) -> bool {
    false
}

/// Per-stream id of an XREADGROUP STREAMS list: `>` (new deliveries)
/// or an explicit id (PEL history start). `$` is meaningless here and
/// bad ids get Redis's wording.
fn parse_group_id(id_arg: &[u8]) -> Result<ReadId, &'static str> {
    if id_arg == b">" {
        Ok(ReadId::New)
    } else if id_arg == b"$" {
        Err("ERR The $ ID is meaningless in the context of this command")
    } else {
        model::parse_id_lenient(id_arg)
            .map(ReadId::After)
            .ok_or("ERR Invalid stream ID specified as stream command argument")
    }
}

/// Why a delivery attempt bailed: a store/commit error (generic ERR
/// reply) or a group that vanished while parked (NOGROUP, per stream).
enum DeliverErr {
    Store(String),
    NoGroup(Vec<u8>),
}

/// Smallest id strictly greater than `id`; `None` at the id ceiling
/// (`<u64::MAX, u64::MAX>` -- nothing can ever follow it).
pub(crate) fn succ_id(id: EntryId) -> Option<EntryId> {
    match (id.seq < u64::MAX, id.ms < u64::MAX) {
        // Intra-millisecond: seq bumps; an exhausted seq rolls the ms.
        (true, _) => Some(EntryId {
            seq: id.seq + 1,
            ..id
        }),
        (false, true) => Some(EntryId {
            ms: id.ms + 1,
            seq: 0,
        }),
        // The id ceiling: nothing can ever follow.
        (false, false) => None,
    }
}

#[path = "read_range.rs"]
mod read_range;
use self::read_range::{deliver_new, merge_results, read_history};


/// `XREADGROUP GROUP <g> <consumer> [COUNT n] [BLOCK ms] STREAMS
/// s1 s2... id1 id2...` -- each id is `>` (deliver new entries to
/// `<consumer>` + register their PEL rows) or explicit (serve this
/// consumer's PEL history; `$` is meaningless here and rejected).
pub async fn xreadgroup(ctx: &mut Ctx<'_>) {
    if ctx.args.len() < 6 || !ctx.args[0].eq_ignore_ascii_case(b"GROUP") {
        return resp::append_error(ctx.out, "ERR syntax error");
    }
    let (group, consumer) = (ctx.args[1].clone(), ctx.args[2].clone());
    let Some((opts, mut i)) = parse_opts(&ctx.args, 3) else {
        return resp::append_error(ctx.out, "ERR syntax error");
    };
    if i >= ctx.args.len() || !ctx.args[i].eq_ignore_ascii_case(b"STREAMS") {
        return resp::append_error(ctx.out, "ERR syntax error");
    }
    i += 1;
    let Some((id_start, n)) = split_streams_tail(&ctx.args, i) else {
        return resp::append_error(
            ctx.out,
            "ERR Unbalanced XREADGROUP list of streams: for each stream key an ID or '$' must be specified.",
        );
    };
    let mut specs = Vec::with_capacity(n);
    for j in 0..n {
        let Some((stream, prefix)) = entries::stream_of(ctx, i + j) else {
            return;
        };
        let id_arg = &ctx.args[id_start + j];
        let id = match parse_group_id(id_arg) {
            Ok(id) => id,
            Err(msg) => return resp::append_error(ctx.out, msg),
        };
        specs.push(StreamSpec { stream, prefix, id });
    }
    // Up-front validation BEFORE any latch or scan: every named group
    // must exist (first miss wins), so a typo'd stream fails fast
    // instead of half-delivering the others first.
    for s in &specs {
        if group_state(ctx, s, &group).is_none() {
            return nogroup(ctx.out, &s.stream, &group);
        }
    }
    // `>` streams deliver under their latches; explicit ids read this
    // consumer's history. Blocking parks only on the `>` streams --
    // history is fully served by the loop head.
    let fresh: Vec<StreamSpec> = specs
        .iter()
        .filter(|s| s.id == ReadId::New)
        .cloned()
        .collect();
    // Absolute expiry for a bounded BLOCK; None when no bound is
    // computable -- no BLOCK at all, BLOCK 0 (forever), or a value too
    // large for Instant (wait_targets re-parks in slices itself).
    let end = opts
        .block_ms
        .filter(|ms| *ms > 0)
        .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    // Wake probes track each `>` stream's last-seen watermark so the
    // pre-park data check can tell a real append from a spurious or
    // group-op signal (refreshed after each delivery round).
    let mut snapshots: Vec<EntryId> = fresh
        .iter()
        .map(|s| group_state(ctx, s, &group).map_or(model::MIN_ID, |st| st.delivered))
        .collect();
    loop {
        // History first: never blocks, never mutates, and any hit
        // alone already completes the reply.
        let mut history = Vec::new();
        for s in specs.iter().filter(|s| s.id != ReadId::New) {
            match read_history(ctx, s, &group, &consumer, spec_after(s), opts.count) {
                Err(e) => {
                    return resp::append_error(ctx.out, &format!("ERR: xreadgroup failed: {e}"))
                }
                Ok(v) if !v.is_empty() => history.push((s.stream.clone(), v)),
                Ok(_) => {}
            }
        }
        match deliver_new(ctx, &fresh, &group, &consumer, opts.count).await {
            Err(DeliverErr::NoGroup(stream)) => return nogroup(ctx.out, &stream, &group),
            Err(DeliverErr::Store(e)) => {
                return resp::append_error(ctx.out, &format!("ERR: xreadgroup failed: {e}"))
            }
            Ok(delivered) => {
                // Refresh each delivered stream's wake probe: the last
                // delivered id IS the advanced watermark.
                for (idx, s) in fresh.iter().enumerate() {
                    if let Some(last) = delivered
                        .iter()
                        .find(|(n, _)| n == &s.stream)
                        .and_then(|(_, v)| v.last())
                    {
                        snapshots[idx] = last.id;
                    }
                }
                let results = merge_results(&specs, delivered, history);
                if !results.is_empty() {
                    return append_streams_reply(ctx.out, &results);
                }
            }
        }
        let Some(block_ms) = opts.block_ms else {
            return nil_array(ctx.out);
        };
        // Budget still left to hand to wait_targets; 0 reaches it only
        // for BLOCK 0 (forever) -- a bounded wait whose expiry passed
        // returns nil here, and remaining_ms clamps a sub-millisecond
        // remainder up to 1ms so it can never become "forever".
        let Some(left) = remaining_ms(end, block_ms) else {
            return nil_array(ctx.out);
        };
        // Explicit-id-only reads never park: history was just served
        // (empty) and waiting on `>` streams cannot grow it.
        let targets: Vec<ParkTarget> = fresh
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                // Gated flags are recomputed EVERY iteration: the ack,
                // takeover or expiry that moves a gate between rounds
                // must not be cached stale across them.
                let gated = group_state(ctx, s, &group)
                    .is_some_and(|st| ordered_gate_closed(ctx.shared, s, &group, &consumer, &st));
                park_target(s, snapshots[idx], opts.count, gated)
            })
            .collect();
        if targets.is_empty() {
            return nil_array(ctx.out);
        }
        // Park-side gate probe: cache + owner-map reads only (see
        // gate_open_cached) -- wait_targets calls it after every waiter
        // registration, so it must never touch the store or latches.
        let shared = ctx.shared;
        let gate_open = |s: &StreamSpec| gate_open_cached(shared, s, &group, &consumer);
        // Parked-reader lease (idle-GC veto #2): while this command is
        // blocked in wait_targets, its consumer counts as an active
        // member of every `>` target and is never collected. Refcounted
        // acquire/release around the await, so every wake path (timeout,
        // error, data, gate) drops the count exactly once.
        struct ParkGuard<'a> {
            lite: &'a super::Runtime,
            streams: Vec<Vec<u8>>,
            group: Vec<u8>,
            consumer: Vec<u8>,
        }
        impl Drop for ParkGuard<'_> {
            fn drop(&mut self) {
                for s in &self.streams {
                    self.lite.park_release(s, &self.group, &self.consumer);
                }
            }
        }
        let park_streams: Vec<Vec<u8>> = fresh.iter().map(|s| s.stream.clone()).collect();
        for s in &park_streams {
            ctx.shared.lite.park_acquire(s, &group, &consumer);
        }
        let _park_guard = ParkGuard {
            lite: &ctx.shared.lite,
            streams: park_streams,
            group: group.clone(),
            consumer: consumer.clone(),
        };
        let woke = wait_targets(ctx, &targets, left, &gate_open).await;
        drop(_park_guard);
        match woke {
            None => return nil_array(ctx.out),
            Some(Err(e)) => {
                return resp::append_error(ctx.out, &format!("ERR: xreadgroup failed: {e}"))
            }
            // Data landed (latched quick path picks it up) OR a group op
            // signalled a meta key (DESTROY -> NOGROUP re-check, SETID
            // rewind -> replay): the loop head re-validates both.
            Some(Ok(_)) => continue,
        }
    }
}
