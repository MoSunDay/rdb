//! Unit tests for `lite::offset` (`16-4`).

use super::*;

fn st(committed_ms: u64) -> GroupState {
    GroupState {
        created_ms: 1,
        delivered: EntryId {
            ms: committed_ms,
            seq: 0,
        },
        committed: EntryId {
            ms: committed_ms,
            seq: 0,
        },
        pending: 0,
        ordered: false,
        inflight_max: 0,
        maxdelivery: 0,
        dlq: Vec::new(),
    }
}

#[test]
fn rename_stream_rekeys_and_remarks_dirty() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    insert_new(&c, b"t/q0", b"h", st(11));
    // Destination already cached (its records are overwritten by
    // RENAME): that state must not survive under the moved stream.
    insert_new(&c, b"t/q9", b"g", st(99));
    insert_new(&c, b"other/q0", b"g", st(5));
    assert_eq!(dirty_len(&c), 0);
    rename_stream(&c, b"t/q0", b"t/q9");
    assert_eq!(peek_cached(&c, b"t/q0", b"g"), None);
    assert_eq!(peek_cached(&c, b"t/q0", b"h"), None);
    assert_eq!(peek_cached(&c, b"t/q9", b"g").unwrap().committed.ms, 10);
    assert_eq!(peek_cached(&c, b"t/q9", b"h").unwrap().committed.ms, 11);
    assert_eq!(peek_cached(&c, b"other/q0", b"g").unwrap().committed.ms, 5);
    let mut keys = dirty_keys(&c);
    keys.sort();
    assert_eq!(
        keys,
        vec![
            (b"t/q9".to_vec(), b"g".to_vec()),
            (b"t/q9".to_vec(), b"h".to_vec())
        ]
    );
    // The next flush round lands them under the NEW name only.
    let flushed = flush_dirty(&c);
    assert!(flushed.iter().all(|((s, _), _)| s == b"t/q9"));
    assert_eq!(flushed.len(), 2);
}

#[test]
fn ack_counts_and_clamps() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    // in-order acks (no surviving pending row): 2 of 3 beyond the
    // watermark, committed advances to the max acked id.
    assert_eq!(
        ack(
            &c,
            b"t/q0",
            b"g",
            &[
                EntryId { ms: 11, seq: 0 },
                EntryId { ms: 12, seq: 0 },
                EntryId { ms: 9, seq: 9 }
            ],
            None
        ),
        Some(2)
    );
    // re-ack of old ids counts nothing
    assert_eq!(
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 11, seq: 0 }], None),
        Some(0)
    );
    assert_eq!(dirty_len(&c), 1);
    let flushed = flush_dirty(&c);
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0].1.committed, EntryId { ms: 12, seq: 0 });
    assert_eq!(dirty_len(&c), 0);
    // unknown group: no crash, None
    assert_eq!(
        ack(&c, b"t/q0", b"nope", &[EntryId { ms: 1, seq: 0 }], None),
        None
    );
}

#[test]
fn ack_stops_at_the_first_surviving_pending_row() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    // Out-of-order ack: 12-0 acked while 11-0 stays pending. The
    // reply still counts it, but the watermark must NOT skip the
    // gap -- Kafka committed-offset semantics (a skip would make a
    // restart resume past an unacked message: silent loss).
    assert_eq!(
        ack(
            &c,
            b"t/q0",
            b"g",
            &[EntryId { ms: 12, seq: 0 }],
            Some(EntryId { ms: 11, seq: 0 })
        ),
        Some(1)
    );
    assert!(
        flush_dirty(&c).is_empty(),
        "the gap froze the position: nothing new to persist"
    );
    // Gap closes: 11-0 acked, next survivor is 13-0. The position
    // moves to the contiguous prefix max -- 11-0. The earlier acked
    // 12-0 is NOT remembered (no acked-set state): it lies in the
    // redelivered tail, at-least-once duplicates by contract.
    assert_eq!(
        ack(
            &c,
            b"t/q0",
            b"g",
            &[EntryId { ms: 11, seq: 0 }],
            Some(EntryId { ms: 13, seq: 0 })
        ),
        Some(1)
    );
    assert_eq!(flush_dirty(&c)[0].1.committed, EntryId { ms: 11, seq: 0 });
    // All acked below the max acked id: position = max acked.
    assert_eq!(
        ack(&c, b"t/q0", b"g", &[EntryId { ms: 14, seq: 0 }], None),
        Some(1)
    );
    assert_eq!(flush_dirty(&c)[0].1.committed, EntryId { ms: 14, seq: 0 });
    // A gap with NO acked id below it moves nothing (the ack still
    // counts -- the id IS acked on the PEL side, just not committed).
    assert_eq!(
        ack(
            &c,
            b"t/q0",
            b"g",
            &[EntryId { ms: 20, seq: 0 }],
            Some(EntryId { ms: 15, seq: 0 })
        ),
        Some(1)
    );
    assert!(flush_dirty(&c).is_empty());
}

#[test]
fn set_position_and_remove() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    set_position(&c, b"t/q0", b"g", EntryId { ms: 5, seq: 5 });
    assert_eq!(dirty_len(&c), 1);
    // A rewind re-dirties the entry (delivered moves back with it).
    let flushed = flush_dirty(&c);
    assert_eq!(flushed[0].1.delivered, EntryId { ms: 5, seq: 5 });
    remove_stream(&c, b"t/q0");
    assert_eq!(dirty_len(&c), 0);
}

#[test]
fn drop_superseded_keeps_current_states_only() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    // Flush round A snapshots committed=20; a NEWER ack lands
    // BEFORE A's write: A's stale snapshot must be dropped.
    ack(&c, b"t/q0", b"g", &[EntryId { ms: 20, seq: 0 }], None).unwrap();
    let round_a = flush_dirty(&c);
    ack(&c, b"t/q0", b"g", &[EntryId { ms: 30, seq: 0 }], None).unwrap();
    assert!(drop_superseded(&c, round_a).is_empty(), "superseded");
    assert_eq!(dirty_len(&c), 1, "the newer state stays dirty");
    // Round B (committed=30) is still current: it survives and keeps
    // the advanced watermark.
    let round_b = drop_superseded(&c, flush_dirty(&c));
    assert_eq!(round_b.len(), 1);
    assert_eq!(round_b[0].1.committed, EntryId { ms: 30, seq: 0 });
    // A group removed between snapshot and write is also dropped:
    // writing it would resurrect a deleted group record.
    ack(&c, b"t/q0", b"g", &[EntryId { ms: 40, seq: 0 }], None).unwrap();
    let round_c = flush_dirty(&c);
    remove_stream(&c, b"t/q0");
    assert!(drop_superseded(&c, round_c).is_empty(), "removed group");
}

#[test]
fn dirty_keys_peek_does_not_drain() {
    let c = new_cache();
    insert_new(&c, b"t/q0", b"g", st(10));
    // Nothing dirty yet: the peek is empty.
    assert!(dirty_keys(&c).is_empty());
    ack(&c, b"t/q0", b"g", &[EntryId { ms: 20, seq: 0 }], None).unwrap();
    // Peek lists the dirty (stream, group) pair without draining --
    // the flush round derives its latch keys from this snapshot.
    assert_eq!(dirty_keys(&c), vec![(b"t/q0".to_vec(), b"g".to_vec())]);
    assert_eq!(dirty_len(&c), 1, "peek must not clear the dirty set");
    // Draining via flush_dirty empties the peek too.
    let drained = flush_dirty(&c);
    assert_eq!(drained.len(), 1);
    assert!(dirty_keys(&c).is_empty());
}
