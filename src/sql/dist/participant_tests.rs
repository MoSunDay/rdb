use super::{conflict_ts, decide, marker_key, Marker};
use crate::sql::columnar::meta::{self, SegmentMeta, SegmentState};
use crate::sql::columnar::Registry;
use crate::sql::tx::floor;
use crate::store::ops;

use crate::store::WriteBatch;

/// Lightest faithful scaffolding (same shape as the `floor` tests):
/// a real RocksDB `Store` on a tempdir, no raft/catalog around it.
fn open_store() -> (tempfile::TempDir, crate::store::Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open(
        crate::store::data_path(dir.path().to_str().unwrap(), "t")
            .to_str()
            .expect("utf8 path"),
    )
    .expect("open store");
    (dir, store)
}

fn staged_segment(table_id: u32, segment_id: u64, commit_ts: u64) -> SegmentMeta {
    SegmentMeta {
        table_id,
        table_name: format!("t{table_id}"),
        segment_id,
        commit_ts,
        state: SegmentState::Prepared,
        num_rows: 1,
        file: format!("{table_id}_{segment_id}.bin"),
        columns: vec![],
    }
}

/// Stage one segment meta (Prepared) plus its in-doubt marker in a
/// single atomic batch -- the same `(meta_key, encode_meta)` /
/// `marker_key` + serde_json write paths `vote` uses.
fn stage_marker_with_segment(
    store: &crate::store::Store,
    txn_id: &str,
    seg: &SegmentMeta,
    commit_ts: u64,
) -> Vec<u8> {
    let key = meta::meta_key(seg.table_id, seg.segment_id);
    let mut batch = WriteBatch::default();
    batch.put(&key, meta::encode_meta(seg).expect("encode meta"));
    batch.put(
        marker_key(txn_id),
        serde_json::to_vec(&Marker {
            coordinator: "http://127.0.0.1:9".into(),
            read_ts: commit_ts.saturating_sub(1),
            commit_ts,
            started_at: 0,
            keys: vec![key.clone()],
            delete_on_commit: Vec::new(),
            restore_on_abort: Vec::new(),
        })
        .expect("marker json"),
    );
    ops::batch_write(store, batch).expect("stage prepare batch");
    key
}

#[test]
fn conflict_ts_extracts_committed_ts_from_veto_reason() {
    let reason = "conflict: write-write conflict on row committed at ts 4202538 \
                  after read ts 4202537";
    assert_eq!(conflict_ts(reason), Some(4202538));
    // Trailing digits (no "after read ts" tail) still parse.
    assert_eq!(
        conflict_ts("conflict: write-write conflict on row committed at ts 7"),
        Some(7)
    );
}

#[test]
fn conflict_ts_rejects_non_conflict_reasons() {
    assert_eq!(conflict_ts("dup: duplicate entry for key"), None);
    assert_eq!(conflict_ts("conflict: unparsable row key"), None);
    assert_eq!(
        conflict_ts("conflict: write-write conflict on row committed at ts "),
        None
    );
    assert_eq!(conflict_ts(""), None);
}

/// Mixed-slice regression: a locally staged columnar segment can
/// carry commit_ts ABOVE the coordinator's commit point (90 here,
/// segment 100). decide(commit) makes that segment Live, so both
/// the returned `hi` and the persisted floor must cover 100 --
/// otherwise a kill -9 reboot starts the oracle under the segment
/// and it is briefly invisible (floor must be >= any Live ts).
#[test]
fn decide_commit_hi_covers_segment_ts_above_marker_commit_ts() {
    let (dir, store) = open_store();
    let seg = staged_segment(7, 11, 100);
    let key = stage_marker_with_segment(&store, "t-mixed", &seg, 90);

    let registry = Registry::default();
    let hi = decide(
        &store,
        dir.path(),
        &registry,
        "t-mixed",
        "127.0.0.1:1",
        /* commit */ true,
        &[],
    )
    .expect("decide");

    assert_eq!(
        hi, 100,
        "hi must reach the segment's commit_ts, not stop at the marker's 90"
    );
    // Persisted floor: decoded from FLOOR_KEY via the boot path.
    assert!(
        floor::recover(&store) >= 100,
        "floor {} must not sit below a segment this decision made Live",
        floor::recover(&store)
    );
    // The flip itself is unchanged: Prepared -> Live on disk and in
    // the registry.
    let raw = ops::get_physical(&store, &key)
        .expect("get meta")
        .expect("meta present");
    assert_eq!(
        meta::decode_meta(&raw).expect("decode meta").state,
        SegmentState::Live
    );
    assert_eq!(
        registry.segments(7).as_slice(),
        &[{
            let mut m = seg.clone();
            m.state = SegmentState::Live;
            m
        }]
    );
    drop(store);
    drop(dir);
}

/// The raise is a max, never a regression: a segment staged BELOW
/// the marker's commit_ts leaves `hi` at the marker's ts.
#[test]
fn decide_commit_hi_stays_at_marker_ts_when_segment_is_lower() {
    let (dir, store) = open_store();
    let seg = staged_segment(8, 21, 50);
    let key = stage_marker_with_segment(&store, "t-low", &seg, 90);

    let registry = Registry::default();
    let hi = decide(
        &store,
        dir.path(),
        &registry,
        "t-low",
        "127.0.0.1:1",
        /* commit */ true,
        &[],
    )
    .expect("decide");

    assert_eq!(hi, 90);
    assert_eq!(floor::recover(&store), 90);
    assert_eq!(
        meta::decode_meta(
            &ops::get_physical(&store, &key)
                .expect("get meta")
                .expect("meta present")
        )
        .expect("decode meta")
        .state,
        SegmentState::Live
    );
    drop(store);
    drop(dir);
}

#[test]
fn unique_del_deferred_until_commit_and_preserved_on_abort() {
    let (dir, store) = open_store();
    let reg = Registry::default();
    let raft = std::sync::RwLock::new(crate::state::RaftState::default());
    let uk = crate::sql::index::keys::unique_key(
        1,
        1,
        &crate::sql::storage::codec::encode_key(&crate::sql::storage::schema::Value::Int(7))
            .unwrap(),
    );
    let mut seed = WriteBatch::default();
    seed.put(&uk, b"pk_owner");
    ops::batch_write(&store, seed).unwrap();

    let entries = vec![super::Entry {
        kind: super::EntryKind::UniqueDel,
        key: uk.clone(),
        value: Vec::new(),
    }];
    let v = super::vote(
        &store,
        &raft,
        dir.path(),
        "tx-500",
        "127.0.0.1:1",
        500,
        499,
        &entries,
        &[],
    )
    .expect("vote ok");
    assert_eq!(v, super::Vote::Yes);
    assert_eq!(
        ops::get_physical(&store, &uk).unwrap().as_deref(),
        Some(b"pk_owner".as_slice())
    );

    decide(
        &store,
        dir.path(),
        &reg,
        "tx-500",
        "127.0.0.1:2",
        false,
        &[],
    )
    .expect("abort");
    assert_eq!(
        ops::get_physical(&store, &uk).unwrap().as_deref(),
        Some(b"pk_owner".as_slice())
    );

    let v2 = super::vote(
        &store,
        &raft,
        dir.path(),
        "tx-501",
        "127.0.0.1:1",
        501,
        500,
        &entries,
        &[],
    )
    .expect("vote2 ok");
    assert_eq!(v2, super::Vote::Yes);
    decide(&store, dir.path(), &reg, "tx-501", "127.0.0.1:2", true, &[]).expect("commit");
    assert!(ops::get_physical(&store, &uk).unwrap().is_none());
    drop(store);
    drop(dir);
}

#[test]
fn coordinator_decide_preserves_sibling_index_ops_in_outcome() {
    let (dir, store) = open_store();
    let reg = Registry::default();
    let sibling_op: super::WireOp = (b"0/\x21sibling".to_vec(), Some(Vec::new()));
    let mut initial_map = std::collections::BTreeMap::new();
    initial_map.insert("127.0.0.2:6379".to_string(), vec![sibling_op.clone()]);
    let rec = super::OutcomeRecord {
        commit: true,
        commit_ts: 777,
        written_at: 1,
        index_ops: initial_map,
        own_ops: Vec::new(),
    };
    let mut seed = WriteBatch::default();
    seed.put(
        super::outcome_key("tx-777"),
        serde_json::to_vec(&rec).unwrap(),
    );
    ops::batch_write(&store, seed).unwrap();

    decide(
        &store,
        dir.path(),
        &reg,
        "tx-777",
        "127.0.0.1:6379",
        true,
        &[],
    )
    .expect("decide");
    let after = super::read_outcome(&store, "tx-777").expect("outcome still present");
    assert!(after.commit);
    assert_eq!(
        after.index_ops.get("127.0.0.2:6379"),
        Some(&vec![sibling_op])
    );
    drop(store);
    drop(dir);
}
