//! Runtime port adapters and per-Store ORkv/Extent attachment registries (split from `state.rs`, `26-4`).

use super::*;

/// Obtain the multi-model, slot-free [`crate::storage_port::StoragePort`] view
/// over `shared` (O(1) `Arc` clone; switches seamlessly to ORkv in Stage 2).
pub fn storage_port(shared: &Shared) -> crate::storage_port::StoragePort {
    crate::storage_port::from_legacy_store(Arc::clone(&shared.store))
}

#[cfg(feature = "backend-orkv")]
static ORKV_CLUSTER_REGISTRY: std::sync::OnceLock<
    RwLock<HashMap<usize, std::sync::Weak<crate::cluster_port::OrkvNativeCluster>>>,
> = std::sync::OnceLock::new();

#[cfg(feature = "backend-orkv")]
pub fn attach_orkv_cluster(
    store: &Arc<store::Store>,
    cluster: &Arc<crate::cluster_port::OrkvNativeCluster>,
) {
    let map = ORKV_CLUSTER_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
    let mut g = map
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.retain(|_, v| v.strong_count() > 0);
    g.insert(Arc::as_ptr(store) as usize, Arc::downgrade(cluster));
}

#[cfg(feature = "backend-orkv")]
pub fn detach_orkv_cluster(store: &Arc<store::Store>) {
    if let Some(map) = ORKV_CLUSTER_REGISTRY.get() {
        let mut g = map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.remove(&(Arc::as_ptr(store) as usize));
    }
}

#[cfg(feature = "backend-orkv")]
pub fn lookup_orkv_cluster(
    store: &Arc<store::Store>,
) -> Option<Arc<crate::cluster_port::OrkvNativeCluster>> {
    let map = ORKV_CLUSTER_REGISTRY.get()?;
    let g = map
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get(&(Arc::as_ptr(store) as usize))?.upgrade()
}

static EXTENT_RUNTIME_REGISTRY: std::sync::OnceLock<
    RwLock<HashMap<usize, Arc<crate::extent::runtime::ExtentRuntime>>>,
> = std::sync::OnceLock::new();

fn store_ptr_key(store: &store::Store) -> usize {
    store as *const store::Store as usize
}

/// Attach a live [`crate::extent::runtime::ExtentRuntime`] to `store` so Kafka, AMQP,
/// and ES/HNSW fronts automatically route bulk payloads onto multi-node Extent Store (`26-2`).
pub fn attach_extent_runtime(
    store: &store::Store,
    rt: Arc<crate::extent::runtime::ExtentRuntime>,
) {
    let map = EXTENT_RUNTIME_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()));
    let mut g = map.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.insert(store_ptr_key(store), rt);
}

/// Detach & stop the [`crate::extent::runtime::ExtentRuntime`] bound to `store` on shutdown.
pub fn detach_extent_runtime(store: &store::Store) {
    if let Some(map) = EXTENT_RUNTIME_REGISTRY.get() {
        let removed = map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&store_ptr_key(store));
        if let Some(rt) = removed {
            crate::extent::runtime::stop_extent_runtime(&rt);
        }
    }
}

/// Look up the [`crate::extent::runtime::ExtentRuntime`] attached to `store` (O(1)).
pub fn lookup_extent_runtime(
    store: &store::Store,
) -> Option<Arc<crate::extent::runtime::ExtentRuntime>> {
    let map = EXTENT_RUNTIME_REGISTRY.get()?;
    let g = map.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get(&store_ptr_key(store)).cloned()
}

/// Look up the [`crate::extent::runtime::ExtentRuntime`] attached to a [`crate::storage_port::StoragePort`].
pub fn lookup_extent_runtime_for_port(
    port: &crate::storage_port::StoragePort,
) -> Option<Arc<crate::extent::runtime::ExtentRuntime>> {
    let key = match port {
        #[cfg(feature = "backend-orkv")]
        crate::storage_port::StoragePort::Orkv(crate::storage_port::orkv_adapter::OrkvHandle::ViaStore(st)) => {
            store_ptr_key(st)
        }
        #[cfg(feature = "backend-orkv")]
        crate::storage_port::StoragePort::Orkv(crate::storage_port::orkv_adapter::OrkvHandle::Direct(_)) => {
            return None;
        }
        #[cfg(feature = "backend-rocksdb")]
        crate::storage_port::StoragePort::LegacyRocks(st) => store_ptr_key(st),
    };
    let map = EXTENT_RUNTIME_REGISTRY.get()?;
    let g = map.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get(&key).cloned()
}

/// Look up the [`crate::extent::runtime::ExtentRuntime`] attached to `shared`.
pub fn extent_runtime(shared: &Shared) -> Option<Arc<crate::extent::runtime::ExtentRuntime>> {
    lookup_extent_runtime(&shared.store)
}

/// Reload persisted SQL catalog (`EMBEDDED_CATALOG_PREFIX`), SQL timestamp floor,
/// and durable AMQP broker state from `shared.store` (used on boot & leader promotion).
pub fn hydrate_local_catalog(shared: &Shared) {
    if let Ok(rows) = store::ops::prefix_iter_collect(&shared.store, EMBEDDED_CATALOG_PREFIX, 0) {
        let mut r = shared
            .raft
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !rows.is_empty() {
            r.kv.retain(|k, _| {
                !k.starts_with("sql_catalog/")
                    && !k.starts_with("sql_dropped/")
                    && !k.starts_with("sql_sequence/")
                    && !k.starts_with("sql_sequence_hwm/")
            });
            for (k, v) in rows {
                let suffix = k.strip_prefix(EMBEDDED_CATALOG_PREFIX).unwrap_or(&k);
                if let (Ok(ks), Ok(vs)) = (String::from_utf8(suffix.to_vec()), String::from_utf8(v))
                {
                    r.kv.insert(ks, vs);
                }
            }
        }
    }
    let key_floor = crate::sql::tx::floor::recover(&shared.store);
    let floor = if key_floor > 0 {
        key_floor
    } else {
        crate::sql::tx::floor::scan_max_ts(&shared.store)
    };
    if floor > 0 {
        shared.sql_ts.advance_to(floor);
    }
    crate::amqp::broker::reload_published_runtime();
}

/// Shared 16-shard LRU SQL AST cache scoped to `shared` (`10-3` T09).
#[inline]
pub fn sql_ast_cache(shared: &Shared) -> &crate::sql::parse::ast_cache::AstCache {
    shared.sql_ts.ast_cache()
}

/// Construct the slot-free cluster runtime handle for `shared` (02-3 / 06-2).
pub fn cluster_runtime(shared: &Shared) -> crate::cluster_port::ClusterRuntimePort {
    #[cfg(feature = "backend-orkv")]
    if let Some(c) = lookup_orkv_cluster(&shared.store) {
        return crate::cluster_port::orkv_cluster_runtime(c);
    }
    crate::cluster_port::legacy_guard::build_cluster_runtime(shared)
}
