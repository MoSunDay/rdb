//! Unit tests for `resp::conn` limits, timing-safe auth, and blocking guards.

use super::*;

#[test]
fn exceeds_conn_cap_boundary() {
    assert!(!exceeds_conn_cap(0));
    assert!(!exceeds_conn_cap(MAX_CONN_BUF));
    assert!(exceeds_conn_cap(MAX_CONN_BUF + 1));
}

#[test]
fn exceeds_preauth_cap_boundary() {
    assert!(!exceeds_preauth_cap(0));
    // 64KB of pre-auth junk is still tolerable; one byte past it is
    // not -- the unauthenticated cap is 1024x tighter than the 1GB
    // authenticated one.
    assert!(!exceeds_preauth_cap(64 * 1024));
    assert!(exceeds_preauth_cap(64 * 1024 + 1));
    // Cross-check: far below the authenticated cap.
    assert!(!exceeds_conn_cap(PREAUTH_MAX_BUF + 1));
}

#[test]
fn preauth_expired_only_for_stalled_unauthenticated_reads() {
    // Authenticated connections NEVER expire, however long the read.
    assert!(!preauth_expired(true, Duration::from_secs(1000)));
    assert!(!preauth_expired(true, Duration::from_secs(3600)));
    assert!(!preauth_expired(false, Duration::from_secs(29)));
    assert!(preauth_expired(false, Duration::from_secs(30)));
    assert!(preauth_expired(false, Duration::from_secs(31)));
}

#[test]
fn ct_eq_is_exact_and_length_aware() {
    assert!(ct_eq(b"", b""));
    assert!(ct_eq(b"tok", b"tok"));
    assert!(!ct_eq(b"tok", b"toK"));
    assert!(!ct_eq(b"tok", b"to"));
    assert!(!ct_eq(b"to", b"tok"));
    assert!(!ct_eq(b"", b"t"));
    assert!(!ct_eq(b"t", b""));
}

#[test]
fn may_block_covers_exactly_the_parking_commands() {
    for cmd in [
        "blpop",
        "brpop",
        "blmove",
        "brpoplpush",
        "bzpopmin",
        "bzpopmax",
        "xread",
        "xreadgroup",
    ] {
        assert!(may_block(cmd), "{cmd} parks");
    }
    for cmd in ["lpop", "zadd", "get", "xadd", "auth", ""] {
        assert!(!may_block(cmd), "{cmd} never parks");
    }
}
