//! RESP command dispatch & MULTI/EXEC queueing split from `resp::conn` (`26-4`).

use super::*;

pub(super) fn may_block(first: &str) -> bool {
    keyspec::may_block(first)
}

/// Dispatch one parsed command (Go `server.go` handler closure).
pub(super) async fn process_command(
    shared: &state::Shared,
    argv: Vec<Vec<u8>>,
    authed: &mut bool,
    conn: &mut ConnState,
    out: &mut Vec<u8>,
    close: &mut bool,
) {
    // BREAKING (approved): Go indexed cmd.Args[0] unconditionally, so an
    // empty multibulk (`*0`) surfaced as a fabricated runtime-panic reply;
    // use the Redis-standard arity error instead (no command name exists).
    if argv.is_empty() {
        arity_error(out, "");
        return;
    }

    // AUTH gate: accepts `AUTH <token>`, Redis 6+ `AUTH <user> <token>`, and
    // RESP3 handshake `HELLO [2|3] AUTH [user] <token> [SETNAME name]` pre-auth.
    // All other pre-auth requests preserve the exact `-ERR: NOAUTH` reply.
    if !*authed {
        if argv[0].eq_ignore_ascii_case(b"AUTH") {
            let tok = match argv.len() {
                2 => Some(argv[1].as_slice()),
                3 => Some(argv[2].as_slice()),
                _ => None,
            };
            if tok.is_some_and(|t| ct_eq(t, shared.conf.raft_token.as_bytes())) {
                *authed = true;
                codec::append_string(out, "OK");
            } else {
                codec::append_error(out, "ERR: NOAUTH");
            }
            return;
        }
        if argv[0].eq_ignore_ascii_case(b"HELLO") {
            match crate::command::client_cmd::parse_hello_args(&argv[1..]) {
                Err(msg) => codec::append_error(out, &msg),
                Ok(parsed) => match parsed.auth_token.as_deref() {
                    Some(tok) if ct_eq(tok, shared.conf.raft_token.as_bytes()) => {
                        *authed = true;
                        crate::command::client_cmd::apply_hello(shared, conn, parsed, out);
                    }
                    Some(_) => codec::append_error(
                        out,
                        "WRONGPASS invalid username-password pair or user is disabled.",
                    ),
                    None => codec::append_error(
                        out,
                        "NOAUTH HELLO must be called with the client already authenticated",
                    ),
                },
            }
            return;
        }
        codec::append_error(out, "ERR: NOAUTH");
        return;
    }

    let raw0 = String::from_utf8_lossy(&argv[0]).into_owned();
    let first = raw0.to_lowercase();

    // MULTI queueing: inside an open transaction every command except the
    // transaction controls is validated and QUEUED, never executed here
    // (see queue_command for the queue-time rejection rules).
    if conn.in_multi() && !is_tx_control(&first) {
        // queue_command re-runs lookup/routing OUTSIDE the panic net
        // command::dispatch wraps its handler in, so it gets its own. On a
        // panic, mirror dispatch's contract: the connection closes too,
        // because the queue path may have desynced the framing.
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            queue_command(shared, argv, &first, &raw0, conn, out)
        })) {
            codec::append_error(
                out,
                &format!("fatal error: {}", command::panic_payload(&payload)),
            );
            *close = true;
        }
        return;
    }

    let sub = argv
        .get(1)
        .map(|a| String::from_utf8_lossy(a).to_lowercase());
    let out_start = out.len();
    let wrote = command::dispatch(shared, argv, conn, out, close).await;
    if conn.proto_ver >= 3 && first != "hello" && out.len() > out_start {
        let converted =
            crate::resp::resp3::translate_reply(&out[out_start..], &first, sub.as_deref());
        out.truncate(out_start);
        out.extend_from_slice(&converted);
    }
    // Redis: a write executed on the connection OUTSIDE MULTI implicitly
    // discards its WATCHes. (Writes inside MULTI are only ever the EXEC
    // replay itself, which manages watches explicitly.)
    if wrote && !conn.in_multi() {
        conn.clear_watches();
    }
}

/// Transaction-control commands keep DISPATCHING inside MULTI (never
/// queue): EXEC/DISCARD finish the transaction, nested MULTI and
/// WATCH-inside-MULTI are rejected by their own handlers (marking the
/// transaction dirty, matching Redis).
fn is_tx_control(first: &str) -> bool {
    matches!(first, "multi" | "exec" | "discard" | "watch" | "unwatch")
}

/// Queue one command into the open MULTI (queue-time validation).
///
/// Rejections reply the error immediately AND mark the transaction dirty:
/// later commands still queue, EXEC fails wholesale with EXECABORT
/// (Redis `queueDialogCommand` behavior). Rules:
/// * unknown command                       -> dirty
/// * blocking command (`keyspec::may_block`) -> dirty
/// * MIGRATE / RAFT (cluster admin)        -> dirty
/// * write on a backup listener            -> dirty (-READONLY)
/// * arity / MOVED (same checks as dispatch) -> dirty
/// * keys hashing to another slot          -> dirty (CROSSSLOT)
fn queue_command(
    shared: &state::Shared,
    argv: Vec<Vec<u8>>,
    first: &str,
    raw0: &str,
    conn: &mut ConnState,
    out: &mut Vec<u8>,
) {
    if command::lookup(first).is_none() {
        codec::append_error(out, &format!("ERR unknown command '{raw0}'"));
        conn.mark_dirty();
        return;
    }
    if keyspec::may_block(first) || first == "migrate" || first == "raft" || first == "flushdb" {
        codec::append_error(
            out,
            &format!("ERR command '{first}' is not allowed in transactions"),
        );
        conn.mark_dirty();
        return;
    }
    if conn
        .multi
        .as_ref()
        .is_some_and(|m| m.queued.len() >= crate::tx::session::MAX_MULTI_QUEUE)
    {
        codec::append_error(out, "ERR MULTI queue limit exceeded");
        conn.mark_dirty();
        return;
    }
    // Backup listener: writes are rejected at queue time as well; the
    // transaction goes dirty, so EXEC aborts wholesale (EXECABORT).
    if shared.mode == state::Mode::Backup && !command::readonly::allowed(first) {
        codec::append_error(out, command::readonly::ERROR);
        conn.mark_dirty();
        return;
    }
    // Arity + slot routing, mirroring dispatch: a queue-time MOVED also
    // aborts the transaction (the keys live on another node).
    if !router::is_whitelisted(first) {
        let key_idx = router::routing_key_index(first);
        if argv.len() < key_idx + 1 {
            arity_error(out, first);
            conn.mark_dirty();
            return;
        }
        if !shared.conf.keyspace_layout.is_ordered_native() {
            let tag = hash::hash_tag(&argv[key_idx]);
            let (slot, _) = hash::slot_with_prefix(tag);
            if let Some(line) = command::redirect_line(shared, slot, &argv[key_idx], conn.asking) {
                codec::append_error(out, &line);
                conn.mark_dirty();
                return;
            }
        }
    }
    let args: Vec<Vec<u8>> = argv.iter().skip(1).cloned().collect();
    let keys = keyspec::keys_of(first, &args);
    let ordered_native = shared.conf.keyspace_layout.is_ordered_native();
    let slot_of = |key: &[u8]| {
        if ordered_native {
            0
        } else {
            hash::slot_with_prefix(hash::hash_tag(key)).0
        }
    };
    match conn.queue(argv, &keys, &slot_of) {
        QueueResult::Queued => {
            monitor::tx_event(&shared.monitor, "queued");
            codec::append_string(out, "QUEUED");
        }
        // Session::queue already marked the transaction dirty; only the
        // cluster CROSSSLOT text remains.
        QueueResult::Rejected => {
            codec::append_error(out, crate::ds::setops::CROSSSLOT_ERROR);
        }
    }
}

/// Redis-standard arity error; identical text to the command-module
/// `arity` helpers (e.g. `string::arity` / `hash_cmd::arity`).
fn arity_error(out: &mut Vec<u8>, cmd: &str) {
    codec::append_error(
        out,
        &format!("ERR wrong number of arguments for '{cmd}' command"),
    );
}

// Panic payload -> message text (Go `err.(error).Error()`).
