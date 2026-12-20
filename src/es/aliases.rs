//! Durable ES index aliases backed by `StoragePort` (`CF_SYS`) (04-2).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::state::Shared;
use crate::storage_port::keyspace::CF_SYS;
use crate::storage_port::{from_legacy_store, kv_delete, kv_get, kv_put, kv_scan_prefix};

use super::reply::{self, Reply};
use super::write::{self, EsErr};

const ALIAS_PREFIX: &[u8] = b"es_alias/";

fn alias_key(alias: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(ALIAS_PREFIX.len() + alias.len());
    k.extend_from_slice(ALIAS_PREFIX);
    k.extend_from_slice(alias.as_bytes());
    k
}

/// Resolve an alias to its concrete target index name(s); returns `[name]`
/// if `name` is not a registered alias.
pub fn resolve_targets(shared: &Shared, name: &str) -> Vec<String> {
    let port = from_legacy_store(Arc::clone(&shared.store));
    let Ok(Some(raw)) = kv_get(&port, CF_SYS, &alias_key(name)) else {
        return vec![name.to_string()];
    };
    let targets: Vec<String> = serde_json::from_slice(&raw).unwrap_or_default();
    if targets.is_empty() {
        vec![name.to_string()]
    } else {
        targets
    }
}

/// Resolve a name to its first concrete target index (for single-index endpoints).
pub fn resolve_one(shared: &Shared, name: &str) -> String {
    resolve_targets(shared, name)
        .into_iter()
        .next()
        .unwrap_or_else(|| name.to_string())
}

fn load_set(shared: &Shared, alias: &str) -> BTreeSet<String> {
    let port = from_legacy_store(Arc::clone(&shared.store));
    let Ok(Some(raw)) = kv_get(&port, CF_SYS, &alias_key(alias)) else {
        return BTreeSet::new();
    };
    serde_json::from_slice::<Vec<String>>(&raw)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

fn save_set(shared: &Shared, alias: &str, set: &BTreeSet<String>) -> Result<(), EsErr> {
    let port = from_legacy_store(Arc::clone(&shared.store));
    if set.is_empty() {
        kv_delete(&port, CF_SYS, &alias_key(alias))
            .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))
    } else {
        let vec: Vec<&String> = set.iter().collect();
        let bytes = serde_json::to_vec(&vec)
            .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))?;
        kv_put(&port, CF_SYS, &alias_key(alias), &bytes)
            .map_err(|e| EsErr::new(500, "internal_server_error", e.to_string()))
    }
}

/// `PUT /{index}/_alias/{alias}`.
pub fn put_alias(shared: &Shared, index: &str, alias: &str) -> Reply {
    match write::index_meta(shared, index) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return reply::error(
                404,
                "index_not_found_exception",
                &format!("no such index [{index}]"),
            )
        }
        Err(e) => return e.reply(),
    }
    let mut set = load_set(shared, alias);
    set.insert(index.to_string());
    match save_set(shared, alias, &set) {
        Ok(()) => reply::json(200, json!({"acknowledged": true})),
        Err(e) => e.reply(),
    }
}

/// `DELETE /{index}/_alias/{alias}`.
pub fn delete_alias(shared: &Shared, index: &str, alias: &str) -> Reply {
    let mut set = load_set(shared, alias);
    if !set.remove(index) {
        return reply::error(
            404,
            "aliases_not_found_exception",
            &format!("aliases [{alias}] missing for index [{index}]"),
        );
    }
    match save_set(shared, alias, &set) {
        Ok(()) => reply::json(200, json!({"acknowledged": true})),
        Err(e) => e.reply(),
    }
}

/// `POST /_aliases` with `{"actions": [{"add": ...}, {"remove": ...}]}`.
pub fn post_aliases(shared: &Shared, body: &[u8]) -> Reply {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return reply::error(400, "x_content_parse_exception", "malformed JSON body"),
    };
    let Some(actions) = val.get("actions").and_then(Value::as_array) else {
        return reply::error(
            400,
            "parsing_exception",
            "[_aliases] requires an [actions] array",
        );
    };
    for act in actions {
        let Some(obj) = act.as_object() else {
            return reply::error(400, "parsing_exception", "action must be an object");
        };
        let Some((verb, spec)) = obj.iter().next() else {
            return reply::error(400, "parsing_exception", "action cannot be empty");
        };
        let Some(so) = spec.as_object() else {
            return reply::error(400, "parsing_exception", "action body must be an object");
        };
        let Some(index) = so.get("index").and_then(Value::as_str) else {
            return reply::error(400, "parsing_exception", "action requires [index]");
        };
        let Some(alias) = so.get("alias").and_then(Value::as_str) else {
            return reply::error(400, "parsing_exception", "action requires [alias]");
        };
        match verb.as_str() {
            "add" => {
                let rep = put_alias(shared, index, alias);
                if rep.status != 200 {
                    return rep;
                }
            }
            "remove" => {
                let mut set = load_set(shared, alias);
                set.remove(index);
                if let Err(e) = save_set(shared, alias, &set) {
                    return e.reply();
                }
            }
            other => {
                return reply::error(
                    400,
                    "parsing_exception",
                    &format!("unsupported alias action [{other}]"),
                );
            }
        }
    }
    reply::json(200, json!({"acknowledged": true}))
}

/// `GET /_alias`, `GET /_aliases`, `GET /{index}/_alias`.
pub fn get_aliases(shared: &Shared, index_filter: Option<&str>) -> Reply {
    let port = from_legacy_store(Arc::clone(&shared.store));
    let rows = kv_scan_prefix(&port, CF_SYS, ALIAS_PREFIX, 10_000).unwrap_or_default();
    let mut by_index: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for (k, v) in rows {
        let alias = String::from_utf8_lossy(&k[ALIAS_PREFIX.len()..]).into_owned();
        let targets: Vec<String> = serde_json::from_slice(&v).unwrap_or_default();
        for idx in targets {
            if index_filter.is_some_and(|f| f != idx) {
                continue;
            }
            by_index
                .entry(idx)
                .or_default()
                .insert(alias.clone(), json!({}));
        }
    }
    if let Some(idx) = index_filter {
        if !by_index.contains_key(idx) {
            match write::index_meta(shared, idx) {
                Ok(Some(_)) => {
                    by_index.insert(idx.to_string(), Map::new());
                }
                Ok(None) => {
                    return reply::error(
                        404,
                        "index_not_found_exception",
                        &format!("no such index [{idx}]"),
                    )
                }
                Err(e) => return e.reply(),
            }
        }
    }
    let mut out = Map::new();
    for (idx, aliases) in by_index {
        out.insert(idx, json!({"aliases": Value::Object(aliases)}));
    }
    reply::json(200, Value::Object(out))
}
