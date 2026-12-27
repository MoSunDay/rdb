//! Unit tests for `state.rs` Raft apply queue and fail-fast semantics.

use super::*;
use rtypes::RaftLogEntryData;

/// RaftState plus the stalled loop's receiver: alive (so the send
/// succeeds) but never draining (so the reply never arrives).
fn leader_with_stalled_apply_loop() -> (RaftState, tokio::sync::mpsc::Receiver<ApplyReq>) {
    let (tx, rx) = tokio::sync::mpsc::channel(APPLY_CHANNEL_CAPACITY);
    (
        RaftState {
            apply_tx: Some(tx),
            ..stub_raft(&testutil::test_config())
        },
        rx,
    )
}

/// D5: with the BOUNDED queue full (stalled loop, nobody draining),
/// `raft_apply_start` fails FAST with `apply queue full` instead of
/// queueing without bound behind the stall.
#[test]
fn apply_start_fails_fast_when_queue_is_full() {
    let (mut state, _stalled_rx) = leader_with_stalled_apply_loop();
    let entry = RaftLogEntryData {
        key: "k".to_string(),
        value: "v".to_string(),
    };
    for _ in 0..APPLY_CHANNEL_CAPACITY {
        raft_apply_start(&mut state, &entry).expect("capacity not yet reached");
    }
    let err = match raft_apply_start(&mut state, &entry) {
        Ok(_) => panic!("a full apply queue must reject the next entry"),
        Err(e) => e,
    };
    assert_eq!(err, "apply queue full");
}

/// D5: a dropped apply loop (closed queue) keeps the old dead-worker
/// text, not the queue-full one.
#[test]
fn apply_start_reports_closed_loop_when_receiver_dropped() {
    let (mut state, stalled_rx) = leader_with_stalled_apply_loop();
    drop(stalled_rx);
    let entry = RaftLogEntryData {
        key: "k".to_string(),
        value: "v".to_string(),
    };
    // Drain-free drop: the sender sees a closed channel only after
    // every in-flight try_send; with nothing queued the first send
    // must report the closed loop.
    let err = match raft_apply_start(&mut state, &entry) {
        Ok(_) => panic!("a closed apply queue must reject the entry"),
        Err(e) => e,
    };
    assert_eq!(err, "apply loop stopped");
}

/// A dead apply loop surfaces as `apply timeout` without blocking a
/// worker thread for the whole window: tokio's paused clock
/// auto-advances through the timeout.
#[tokio::test(start_paused = true)]
async fn apply_await_reports_timeout_on_dead_loop() {
    let (mut state, _stalled_rx) = leader_with_stalled_apply_loop();
    let entry = RaftLogEntryData {
        key: "k".to_string(),
        value: "v".to_string(),
    };
    let ticket = raft_apply_start(&mut state, &entry).expect("queueing succeeds");
    assert_eq!(
        raft_apply_await(ticket).await.expect_err("must time out"),
        "apply timeout",
        "dropped receiver reads the same as a timeout"
    );
}

/// Non-leader start fails fast: no ticket, no wait.
#[tokio::test(start_paused = true)]
async fn apply_start_rejects_follower_immediately() {
    let (mut state, _stalled_rx) = leader_with_stalled_apply_loop();
    state.is_leader = false;
    let entry = RaftLogEntryData {
        key: "k".to_string(),
        value: "v".to_string(),
    };
    let err = match raft_apply_start(&mut state, &entry) {
        Ok(_) => panic!("follower start must fail"),
        Err(e) => e,
    };
    assert_eq!(err, "not leader");
}

/// While a ticket is pending (loop stalled), `shared.raft` stays
/// readable: the guard covering `raft_apply_start` is dropped before
/// the await, so a stalled apply can no longer freeze the control-
/// plane view for up to 6s.
#[tokio::test(start_paused = true)]
async fn pending_apply_does_not_hold_raft_guard() {
    let (state, _stalled_rx) = leader_with_stalled_apply_loop();
    let raft: Arc<RwLock<RaftState>> = Arc::new(RwLock::new(state));
    let entry = RaftLogEntryData {
        key: "k".to_string(),
        value: "v".to_string(),
    };
    let ticket = {
        let mut guard = raft.write().unwrap();
        raft_apply_start(&mut guard, &entry).expect("queueing succeeds")
    }; // guard dropped HERE, before any waiting
    assert!(
        raft.try_read().is_ok(),
        "raft lock must be free while the apply is in flight"
    );
    let _ = raft_apply_await(ticket).await;
}
