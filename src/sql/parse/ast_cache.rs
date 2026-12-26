//! Sharded concurrent LRU cache of parsed SQL [`Statement`] ASTs (`10-3` T09).
//!
//! Shared across all connections on a [`crate::state::Shared`] instance
//! (Embedded, Hrana, PGWire, MySQL Wire) so short-lived sessions reuse parsed
//! `Arc<Statement>` trees instead of reparsing identical SQL templates.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::SqlResult;
use crate::sql::parse::{bind_placeholders, parse_statement, placeholder_count};
use crate::sql::storage::schema::Value;

/// Number of independent lock shards (power of two).
pub const AST_CACHE_SHARDS: usize = 16;

/// Default total AST cache capacity across all shards (`128` per shard).
pub const DEFAULT_AST_CACHE_CAP: usize = 2048;

/// Maximum SQL length eligible for caching (avoids large literal bulk INSERTs
/// evicting hot parameterized templates).
pub const MAX_CACHEABLE_SQL_BYTES: usize = 2048;

/// One cached parsed AST template and its precomputed placeholder count.
#[derive(Debug, Clone)]
pub struct CachedAst {
    pub stmt: Arc<Statement>,
    pub placeholders: usize,
}

#[derive(Default)]
struct CacheShard {
    entries: HashMap<String, (CachedAst, u64)>,
    clock: u64,
}

/// Concurrent 16-shard LRU cache storing `Arc<Statement>` templates.
pub struct AstCache {
    shards: Box<[Mutex<CacheShard>]>,
    per_shard_cap: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for AstCache {
    fn default() -> Self {
        new_cache(DEFAULT_AST_CACHE_CAP)
    }
}

/// Construct a new sharded AST cache with approximately `total_cap` capacity.
pub fn new_cache(total_cap: usize) -> AstCache {
    let per_shard_cap = total_cap.div_ceil(AST_CACHE_SHARDS).max(1);
    let mut shards = Vec::with_capacity(AST_CACHE_SHARDS);
    for _ in 0..AST_CACHE_SHARDS {
        shards.push(Mutex::new(CacheShard::default()));
    }
    AstCache {
        shards: shards.into_boxed_slice(),
        per_shard_cap,
        hits: AtomicU64::new(0),
        misses: AtomicU64::new(0),
    }
}

#[inline]
fn shard_index(sql: &str) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in sql.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h as usize) & (AST_CACHE_SHARDS - 1)
}

/// Normalize surrounding whitespace/semicolons so minor formatting differences
/// share the same cached AST entry.
#[inline]
pub fn normalize_cache_key(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

/// Look up `sql` in `cache`, parsing outside the shard lock on miss.
pub fn get_or_parse(cache: &AstCache, sql: &str) -> SqlResult<CachedAst> {
    let key = normalize_cache_key(sql);
    let idx = shard_index(key);
    {
        let mut guard = cache.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let s = &mut *guard;
        let next_tick = s.clock.wrapping_add(1);
        if let Some((cached, tick)) = s.entries.get_mut(key) {
            s.clock = next_tick;
            *tick = next_tick;
            let out = cached.clone();
            drop(guard);
            cache.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(out);
        }
    }
    cache.misses.fetch_add(1, Ordering::Relaxed);
    let parsed = parse_statement(key)?;
    let placeholders = placeholder_count(&parsed);
    let cached = CachedAst {
        stmt: Arc::new(parsed),
        placeholders,
    };
    if key.len() <= MAX_CACHEABLE_SQL_BYTES {
        let mut shard = cache.shards[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shard.clock = shard.clock.wrapping_add(1);
        let tick = shard.clock;
        if let Some(slot) = shard.entries.get_mut(key) {
            slot.1 = tick;
        } else {
            if shard.entries.len() >= cache.per_shard_cap {
                if let Some(evict_key) = shard
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, t))| *t)
                    .map(|(k, _)| k.clone())
                {
                    shard.entries.remove(&evict_key);
                }
            }
            shard
                .entries
                .insert(key.to_string(), (cached.clone(), tick));
        }
    }
    Ok(cached)
}

/// Look up or parse `sql` and bind positional `?` placeholders if required.
pub fn parse_and_bind(cache: &AstCache, sql: &str, bound: &[Value]) -> SqlResult<Statement> {
    let key = normalize_cache_key(sql);
    if key.len() > MAX_CACHEABLE_SQL_BYTES {
        cache.misses.fetch_add(1, Ordering::Relaxed);
        let mut stmt = parse_statement(key)?;
        if !bound.is_empty() || placeholder_count(&stmt) > 0 {
            bind_placeholders(&mut stmt, bound)?;
        }
        return Ok(stmt);
    }
    let cached = get_or_parse(cache, sql)?;
    let mut stmt = (*cached.stmt).clone();
    if !bound.is_empty() || cached.placeholders > 0 {
        bind_placeholders(&mut stmt, bound)?;
    }
    Ok(stmt)
}

/// Return cumulative `(hits, misses)` counters for observability and tests.
pub fn cache_stats(cache: &AstCache) -> (u64, u64) {
    (
        cache.hits.load(Ordering::Relaxed),
        cache.misses.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_lru_caches_and_evicts_oldest() {
        let cache = new_cache(AST_CACHE_SHARDS * 2);
        let a = get_or_parse(&cache, "SELECT id, name FROM users WHERE id = ?").unwrap();
        let b = get_or_parse(&cache, "  SELECT id, name FROM users WHERE id = ?; ").unwrap();
        assert!(Arc::ptr_eq(&a.stmt, &b.stmt));
        assert_eq!(a.placeholders, 1);
        let (hits, misses) = cache_stats(&cache);
        assert_eq!((hits, misses), (1, 1));

        for i in 0..64 {
            let sql = format!("SELECT {i}");
            let _ = get_or_parse(&cache, &sql).unwrap();
        }
        let total_entries: usize = cache
            .shards
            .iter()
            .map(|s| s.lock().unwrap().entries.len())
            .sum();
        assert!(total_entries <= AST_CACHE_SHARDS * 2);
    }
}
