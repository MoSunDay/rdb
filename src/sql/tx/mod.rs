//! SQL transaction machinery: timestamp oracle (M1: node-local) and,
//! from M2 on, MVCC snapshot sessions, conflict detection and GC.

pub mod commit_latch;
pub mod floor;
pub mod global;
pub mod group_commit;
pub mod group_commit_elr;
#[cfg(test)]
mod group_commit_tests;
pub mod latch;
pub mod nodes;
pub mod pipeline_elr;
pub mod row_intent;
pub mod session;
pub mod ts;

pub use global::ClusterTs;
pub use session::{
    begin, commit, commit_with_sync, conflict_check, materialize_bulk_deletes, merge_rows,
    release_savepoint, rollback, rollback_to, savepoint, stage_append, stage_delete,
    stage_delete_with_old, stage_upsert, stage_upsert_with_old, unknown_savepoint,
    BulkIndexDelete, Savepoint, Txn, TxnKey, TxnWrite,
};
pub use ts::Oracle;
