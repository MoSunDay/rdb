//! Unit tests for `rcache::ha` failover decisions and converge rounds.

use super::*;

#[test]
fn failed_replaces_src_with_target() {
    let map = "127.0.0.1:32681,127.0.0.1:32684";
    let got = failover_action(RET_FAILED, map, "127.0.0.1:32681,127.0.0.1:32683");
    assert_eq!(got, Some("127.0.0.1:32684,127.0.0.1:32683".to_string()));
}

#[test]
fn resumed_swaps_target_back_to_src() {
    assert_eq!(
        failover_action(RET_RESUMED, "src,tgt", "tgt,other"),
        Some("src,other".to_string())
    );
}

#[test]
fn resumed_is_noop_when_src_present() {
    assert_eq!(failover_action(RET_RESUMED, "src,tgt", "src,tgt"), None);
    assert_eq!(failover_action(RET_RESUMED, "src,tgt", "src,other"), None);
}

#[test]
fn malformed_backup_map_yields_none() {
    assert_eq!(failover_action(RET_FAILED, "", "a,b"), None);
    assert_eq!(failover_action(RET_FAILED, "only", "a,b"), None);
    assert_eq!(failover_action(RET_FAILED, "a,b,c", "a,b"), None);
}

#[test]
fn unchanged_result_yields_none() {
    // Absent src/target: element-wise replace leaves input unchanged.
    assert_eq!(failover_action(RET_FAILED, "x,y", "a,b"), None);
    assert_eq!(failover_action(RET_RESUMED, "x,y", "a,b"), None);
}

#[test]
fn failed_replaces_only_the_exact_element_not_prefix_overlaps() {
    // src "10.0.0.1" is a strict prefix of "10.0.0.11": only the exact
    // element swaps (Go's substring Replace turned this into
    // "10.0.0.2,10.0.0.21", corrupting the survivor's address).
    let got = failover_action(RET_FAILED, "10.0.0.1,10.0.0.2", "10.0.0.1,10.0.0.11");
    assert_eq!(got, Some("10.0.0.2,10.0.0.11".to_string()));
    // Duplicate elements: every equal element is replaced.
    assert_eq!(
        failover_action(RET_FAILED, "a,b", "a,a,c"),
        Some("b,b,c".to_string())
    );
    // Same for the Resumed direction (target back to src).
    assert_eq!(
        failover_action(RET_RESUMED, "10.0.0.1,10.0.0.2", "10.0.0.2,10.0.0.21"),
        Some("10.0.0.1,10.0.0.21".to_string())
    );
    // Resumed skip check is element-exact too: "ab" contains "a" as a
    // substring but is NOT the src element, so the swap proceeds.
    assert_eq!(
        failover_action(RET_RESUMED, "a,b", "ab,b"),
        Some("ab,a".to_string())
    );
}

#[test]
fn empty_map_halves_are_bad_map() {
    // An empty src or target half can't name an instance: BadMap
    // (never replicated), like any other malformed value.
    assert_eq!(
        decide(RET_FAILED, ",b", "a,b"),
        FailoverDecision::BadMap(vec![String::new(), "b".to_string()])
    );
    assert_eq!(
        decide(RET_FAILED, "a,", "a,b"),
        FailoverDecision::BadMap(vec!["a".to_string(), String::new()])
    );
    assert_eq!(failover_action(RET_FAILED, ",b", "a,b"), None);
    assert_eq!(failover_action(RET_RESUMED, "a,", "a,b"), None);
}

#[test]
fn unknown_ret_type_yields_none() {
    assert_eq!(failover_action("unknown", "a,b", "a,b"), None);
}

#[test]
fn decisions_cover_go_log_branches() {
    assert_eq!(
        decide(RET_FAILED, "a,b", "a,c"),
        FailoverDecision::Replace("b,c".to_string())
    );
    assert_eq!(decide(RET_FAILED, "x,y", "a"), FailoverDecision::Unchanged);
    assert_eq!(
        decide(RET_RESUMED, "a,t", "a"),
        FailoverDecision::SkipResumed
    );
    assert_eq!(
        decide(RET_FAILED, "solo", "a"),
        FailoverDecision::BadMap(vec!["solo".to_string()])
    );
    assert_eq!(decide("other", "a,b", "a"), FailoverDecision::UnknownType);
}

#[test]
fn backup_map_entries_match_go_apply_sequence() {
    let inner = BTreeMap::from([
        ("src".to_string(), "127.0.0.1:32681".to_string()),
        ("target".to_string(), "127.0.0.1:32684".to_string()),
    ]);
    let map = BTreeMap::from([("127.0.0.1:22681".to_string(), inner)]);
    let entries = backup_map_entries(&map);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].key, "backup_target_map_127.0.0.1:22681");
    assert_eq!(entries[0].value, "127.0.0.1:32681,127.0.0.1:32684");
    assert_eq!(entries[1].key, BACKUP_INIT_KEY);
    assert_eq!(entries[1].value, "done");
}

/// D7a: a failed seed retries the WHOLE entry list on the next 1s
/// tick. That is safe only because the retry is a no-op for entries
/// that already landed: entries derive solely from the static config
/// (identical every tick) and the FSM apply is a blind key/value
/// overwrite, so partial progress never corrupts a later pass. The
/// sentinel stays LAST: a partial pass never reads as "init done".
#[test]
fn backup_map_seed_retry_is_idempotent() {
    let inner = BTreeMap::from([
        ("src".to_string(), "a".to_string()),
        ("target".to_string(), "b".to_string()),
    ]);
    let map = BTreeMap::from([("p1".to_string(), inner.clone()), ("p2".to_string(), inner)]);
    let first = backup_map_entries(&map);
    let retry = backup_map_entries(&map);
    // Same list, same order, sentinel last -- on every tick.
    assert_eq!(first, retry);
    assert_eq!(first.len(), 3);
    assert_eq!(
        first[0],
        (rtypes::RaftLogEntryData {
            key: "backup_target_map_p1".to_string(),
            value: "a,b".to_string(),
        })
    );
    assert_eq!(first.last().map(|e| e.key.as_str()), Some(BACKUP_INIT_KEY));
}

/// The convergence loop's round mapping: a lock-free writer that lands
/// between this observer's own apply and the re-check is absorbed —
/// the next round decides on the WRITER's value, folds this observer's
/// effect into it, and only stops once nothing changes anymore.
#[test]
fn converge_rounds_absorb_lock_free_writer() {
    // Round 1 (fresh): fail over a -> a2 over "a,b,c".
    assert_eq!(
        observer_round(false, RET_FAILED, "a,a2", "a,b,c"),
        RoundAction::Apply("a2,b,c".to_string())
    );
    // Round 2: an operator wrote "a,b,c,d" over our "a2,b,c" while we
    // held the lock — decide again on the fresh value (union).
    assert_eq!(
        observer_round(true, RET_FAILED, "a,a2", "a,b,c,d"),
        RoundAction::Apply("a2,b,c,d".to_string())
    );
    // Round 3: own write durable, no further change: stop silently
    // (no second "done", no "don't need update").
    assert_eq!(
        observer_round(true, RET_FAILED, "a,a2", "a2,b,c,d"),
        RoundAction::Converged
    );
}

/// First-round log parity: Unchanged keeps Go's "don't need update"
/// branch, SkipResumed/UnknownType/BadMap map to their Go exits.
#[test]
fn converge_round_keeps_go_first_pass_branches() {
    assert_eq!(
        observer_round(false, RET_FAILED, "a,a2", "a2,b,c"),
        RoundAction::DontNeedUpdate
    );
    assert_eq!(
        observer_round(false, RET_RESUMED, "a,a2", "a,b,c"),
        RoundAction::Silent
    );
    assert_eq!(
        observer_round(false, "other", "a,a2", "a,b,c"),
        RoundAction::Silent
    );
    assert_eq!(
        observer_round(false, RET_FAILED, "solo", "a,b"),
        RoundAction::BadMap(vec!["solo".to_string()])
    );
}

#[test]
fn rewrite_owner_map_updates_failed_over_slots_only() {
    let raw = r#"{"10":"10.0.0.1:32681","20":"10.0.0.2:32681","30":"10.0.0.1:32681"}"#;
    let updated = rewrite_owner_map(raw, "10.0.0.1:32681", "10.0.0.4:32681").unwrap();
    let parsed = topology::parse_owner_map(&updated);
    assert_eq!(parsed.get(&10).map(String::as_str), Some("10.0.0.4:32681"));
    assert_eq!(parsed.get(&20).map(String::as_str), Some("10.0.0.2:32681"));
    assert_eq!(parsed.get(&30).map(String::as_str), Some("10.0.0.4:32681"));
    // Unrelated node -> None (no Raft write).
    assert_eq!(
        rewrite_owner_map(raw, "10.0.0.9:32681", "10.0.0.4:32681"),
        None
    );
}
