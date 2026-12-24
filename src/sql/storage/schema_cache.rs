//! Hash-and-content-verified in-memory `TableSchema` cache eliminating
//! repeated `serde_json::from_str` on every SQL query and commit.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use super::schema::TableSchema;

const MAX_ENTRIES: usize = 4096;

struct CachedEntry {
    raw: String,
    schema: TableSchema,
}

fn cache() -> &'static RwLock<HashMap<u64, CachedEntry>> {
    static CACHE: OnceLock<RwLock<HashMap<u64, CachedEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Decode `TableSchema` from raw catalog JSON, returning a cloned cached copy
/// when an identical JSON entry is already cached.
pub fn parse_cached(raw: &str) -> Result<TableSchema, serde_json::Error> {
    let key = fnv64(raw.as_bytes());
    if let Ok(guard) = cache().read() {
        if let Some(hit) = guard.get(&key) {
            if hit.raw == raw {
                return Ok(hit.schema.clone());
            }
        }
    }
    let parsed: TableSchema = serde_json::from_str(raw)?;
    if let Ok(mut guard) = cache().write() {
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            key,
            CachedEntry {
                raw: raw.to_string(),
                schema: parsed.clone(),
            },
        );
    }
    Ok(parsed)
}

/// Clear all cached schemas (called after transactional DDL COMMIT).
pub fn invalidate_all() {
    if let Ok(mut guard) = cache().write() {
        guard.clear();
    }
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
        assert_eq!(parse_cached(&raw1).unwrap(), s1);
        assert_eq!(parse_cached(&raw1).unwrap(), s1);

        let mut s2 = s1.clone();
        s2.id = 78;
        let raw2 = serde_json::to_string(&s2).unwrap();
        assert_eq!(parse_cached(&raw2).unwrap(), s2);
    }
}
