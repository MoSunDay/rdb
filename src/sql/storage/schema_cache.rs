//! Lock-free hash-and-content-verified `Arc<TableSchema>` cache eliminating
//! repeated `serde_json::from_str` and `TableSchema` deep clones on every SQL
//! query and commit (`19-1`).

use std::sync::{Arc, OnceLock};

use dashmap::DashMap;

use super::schema::TableSchema;

const MAX_ENTRIES: usize = 4096;

struct CachedEntry {
    raw: String,
    schema: Arc<TableSchema>,
}

fn cache() -> &'static DashMap<u64, CachedEntry> {
    static CACHE: OnceLock<DashMap<u64, CachedEntry>> = OnceLock::new();
    CACHE.get_or_init(DashMap::new)
}

#[inline]
fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Decode `Arc<TableSchema>` from raw catalog JSON, returning a refcount-bumped
/// cached `Arc` when an identical JSON entry is already cached (zero clone, lock-free).
pub fn parse_cached_arc(raw: &str) -> Result<Arc<TableSchema>, serde_json::Error> {
    let key = fnv64(raw.as_bytes());
    let map = cache();
    if let Some(hit) = map.get(&key) {
        if hit.raw == raw {
            return Ok(Arc::clone(&hit.schema));
        }
    }
    let parsed = Arc::new(serde_json::from_str::<TableSchema>(raw)?);
    if map.len() >= MAX_ENTRIES {
        map.clear();
    }
    map.insert(
        key,
        CachedEntry {
            raw: raw.to_string(),
            schema: Arc::clone(&parsed),
        },
    );
    Ok(parsed)
}

/// Decode `TableSchema` from raw catalog JSON, returning a cloned cached copy.
pub fn parse_cached(raw: &str) -> Result<TableSchema, serde_json::Error> {
    parse_cached_arc(raw).map(|s| (*s).clone())
}

/// Clear all cached schemas (called after transactional DDL COMMIT).
pub fn invalidate_all() {
    cache().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel, SqlType};

    #[test]
    fn caches_and_reflects_updated_json_immediately() {
        let s1 = TableSchema {
            id: 77,
            name: "cache_t".to_string(),
            columns: vec![ColumnDef {
                name: "id".to_string(),
                sql_type: SqlType::Int,
                nullable: false,
                default: None,
            }],
            pk: vec!["id".to_string()],
            auto_increment: None,
            engine: Engine::Row,
            indexes: Vec::new(),
            key_model: KeyModel::MySql,
            distribution: None,
            ordered_native: false,
            base_column_count: None,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: None,
        };
        let raw1 = serde_json::to_string(&s1).unwrap();
        let a1 = parse_cached_arc(&raw1).unwrap();
        let a2 = parse_cached_arc(&raw1).unwrap();
        assert!(Arc::ptr_eq(&a1, &a2));
        assert_eq!(*a1, s1);

        let mut s2 = s1.clone();
        s2.id = 78;
        let raw2 = serde_json::to_string(&s2).unwrap();
        assert_eq!(parse_cached(&raw2).unwrap(), s2);
    }
}
