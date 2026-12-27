use super::*;
use crate::state::testutil;
use crate::state::Shared;
use crate::topology;

const INSTANCES: &str = "127.0.0.1:32681,127.0.0.1:32683,127.0.0.1:32685";

fn shared_for(bind: &str) -> (std::sync::MutexGuard<'static, ()>, Shared) {
    let guard = crate::command::string::TEST_STORE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut conf = testutil::test_config();
    conf.bind = bind.to_string();
    (guard, testutil::shared_with(conf))
}

/// Seed a string via the real SET handler (correct slot prefix).
/// `test_ctx` receives argv WITHOUT the command name.
fn seed(shared: &Shared, key: &[u8], val: &[u8]) {
    seed_for(shared, key, val);
}

#[test]
fn redirect_importing_gate_serves_only_asking() {
    let (_guard, shared) = shared_for("127.0.0.1:32681");
    *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
    shared
        .importing
        .write()
        .unwrap()
        .insert(100, "127.0.0.1:32681".to_string());
    // Non-ASKING: redirected MOVED back to the source.
    assert_eq!(
        redirect_line(&shared, 100, b"k", false),
        Some("MOVED 100 127.0.0.1:32681".to_string())
    );
    // ASKING: served locally even though the band owner is this node
    // and the importing table names it as source.
    assert_eq!(redirect_line(&shared, 100, b"k", true), None);
}

#[test]
fn redirect_owner_map_override_wins_over_band() {
    let (_guard, shared) = shared_for("127.0.0.1:32681");
    *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
    // Band says slot 100 lives here; the raft owner map overrides.
    assert_eq!(redirect_line(&shared, 100, b"k", false), None);
    shared
        .topology
        .write()
        .unwrap()
        .owner_map
        .insert(100, "127.0.0.1:32683".to_string());
    assert_eq!(
        redirect_line(&shared, 100, b"k", false),
        Some("MOVED 100 127.0.0.1:32683".to_string())
    );
}

#[test]
fn redirect_migrating_missing_key_asks_to_destination() {
    let (_guard, shared) = shared_for("127.0.0.1:32681");
    *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
    // `{b}` tags to slot 3300, inside this node's (0-5461) band.
    let (slot, _) = crate::hash::slot_with_prefix(crate::hash::hash_tag(b"{b}here"));
    shared
        .migrating
        .write()
        .unwrap()
        .insert(slot, "127.0.0.1:32683".to_string());
    // Key absent locally -> ASK to the destination.
    assert_eq!(
        redirect_line(&shared, slot, b"gone", false),
        Some(format!("ASK {slot} 127.0.0.1:32683"))
    );
    // Key present locally -> served (still the source owner).
    seed(&shared, b"{b}here", b"1");
    assert_eq!(redirect_line(&shared, slot, b"{b}here", false), None);
}

/// Poison a routing lock the way real poisoning happens: a writer
/// panics while holding the guard. (The catch_unwind prints a noisy
/// panic backtrace to stderr; that is expected in tests.)
fn poison<T>(lock: &std::sync::RwLock<T>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _g = lock.write().unwrap();
        panic!("poison");
    }));
    assert!(lock.is_poisoned());
}

#[test]
fn redirect_survives_poisoned_routing_locks() {
    let (_guard, shared) = shared_for("127.0.0.1:32681");
    *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
    let (slot, _) = crate::hash::slot_with_prefix(crate::hash::hash_tag(b"{b}here"));
    shared
        .migrating
        .write()
        .unwrap()
        .insert(slot, "127.0.0.1:32683".to_string());
    // Poison all three AFTER the setup writes: redirect_line must read
    // through the poison (the guarded data is still valid), not panic.
    poison(&shared.topology);
    poison(&shared.importing);
    poison(&shared.migrating);
    // Local band (slot 100) still served.
    assert_eq!(redirect_line(&shared, 100, b"k", false), None);
    // Foreign band still MOVED (7000 lives on the second node).
    assert_eq!(
        redirect_line(&shared, 7000, b"k", false),
        Some("MOVED 7000 127.0.0.1:32683".to_string())
    );
    // MIGRATING + absent key still ASK to the destination.
    assert_eq!(
        redirect_line(&shared, slot, b"gone", false),
        Some(format!("ASK {slot} 127.0.0.1:32683"))
    );
}

/// Same poison, one level up: dispatch routes (redirect_line) and runs
/// the GET handler without the poisoned locks cascade-panicking the
/// task. `bar` tags to slot 5061, inside the local (0-5461) band, so
/// the absent key resolves to a null bulk, not a MOVED.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // TEST_STORE_LOCK guard must outlive Shared
async fn dispatch_survives_poisoned_routing_locks() {
    let (_guard, shared) = shared_for("127.0.0.1:32681");
    *shared.topology.write().unwrap() = topology::refresh(INSTANCES);
    poison(&shared.topology);
    poison(&shared.importing);
    poison(&shared.migrating);
    let mut out = Vec::new();
    let mut close = false;
    let wrote = dispatch(
        &shared,
        vec![b"get".to_vec(), b"bar".to_vec()],
        &mut ConnState::default(),
        &mut out,
        &mut close,
    )
    .await;
    assert_eq!(out, b"$-1\r\n");
    assert!(!close);
    assert!(!wrote);
}

#[test]
fn panic_payload_strings_and_ints() {
    fn as_any(b: impl 'static + Send) -> Box<dyn std::any::Any + Send> {
        Box::new(b)
    }
    assert_eq!(panic_payload(&as_any("boom".to_string())), "boom");
    assert_eq!(panic_payload(&as_any("bang")), "bang");
    assert_eq!(panic_payload(&as_any(7_i32)), "7");
    assert_eq!(panic_payload(&as_any(true)), "unknown panic payload");
}
