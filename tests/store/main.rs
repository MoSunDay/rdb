//! Backend-agnostic storage & cluster port contract suite (`--test store`, 02-3).
//!
//! Compiles under both default (`full`) and embedder (`--no-default-features --features store`)
//! builds so the contract stays 100% decoupled from legacy Redis Cluster / Raft crates.

mod cluster_port_contract;
mod orkv_multimodel_contract;
mod storage_port_contract;
