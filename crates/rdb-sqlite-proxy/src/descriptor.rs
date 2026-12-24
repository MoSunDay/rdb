//! Local SQLite proxy file descriptor (`RDBSQLITEPROXY01`):
//! stores ONLY non-sensitive routing metadata (`endpoint`, `database_id`,
//! `read_preference`) in a lightweight `.db`/`.rdb` file on disk.
//! Authentication tokens are NEVER written to proxy files — they are read
//! strictly from environment variables (`RDB_AUTH_TOKEN` / `RDB_SQLITE_TOKEN`)
//! or a restricted token file (`RDB_SQLITE_TOKEN_FILE`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rdb_sql_client::RdbError;
use serde::{Deserialize, Serialize};

/// Magic prefix identifying an `rdb` SQLite proxy descriptor file.
pub const PROXY_MAGIC: &str = "RDBSQLITEPROXY01\n";

static MEM_SEQ: AtomicU64 = AtomicU64::new(1);

/// Non-sensitive local descriptor persisted inside a `.db` proxy file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyDescriptor {
    pub version: u32,
    pub endpoint: String,
    pub database_id: String,
    #[serde(default = "default_read_pref")]
    pub read_preference: String,
    #[serde(default)]
    pub ephemeral_memory: bool,
}

fn default_read_pref() -> String {
    "primary".to_string()
}

/// Read auth token strictly from env (`RDB_AUTH_TOKEN` / `RDB_SQLITE_TOKEN`)
/// or `RDB_SQLITE_TOKEN_FILE` (never embedded in proxy descriptor files).
pub fn resolve_auth_token() -> String {
    if let Ok(tok) = std::env::var("RDB_AUTH_TOKEN") {
        if !tok.trim().is_empty() {
            return tok.trim().to_string();
        }
    }
    if let Ok(tok) = std::env::var("RDB_SQLITE_TOKEN") {
        if !tok.trim().is_empty() {
            return tok.trim().to_string();
        }
    }
    if let Ok(path) = std::env::var("RDB_SQLITE_TOKEN_FILE") {
        if let Ok(raw) = fs::read_to_string(path.trim()) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// Derive a deterministic, collision-resistant `[a-z0-9_]` database namespace ID
/// (`<= 48` chars) from a filesystem path so two `.db` files in different
/// directories never collide on the shared `rdb` Server.
pub fn derive_database_id(path: &Path) -> String {
    let abs = canonical_or_joined(path);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("db");
    let clean_stem: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(20)
        .collect::<String>()
        .to_ascii_lowercase();
    let prefix = if clean_stem.is_empty() {
        "db"
    } else {
        clean_stem.as_str()
    };
    let mut h: u64 = 0xcbf29ce484222325;
    for b in abs.to_string_lossy().as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{prefix}_{h:016x}")
}

fn canonical_or_joined(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Parse an existing proxy descriptor file. Returns `Ok(None)` if the file does
/// not exist yet, or `Err` if it exists with incompatible non-proxy content.
pub fn read_descriptor(path: &Path) -> Result<Option<ProxyDescriptor>, RdbError> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path).map_err(|e| RdbError::Io(e.to_string()))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        RdbError::InvalidArgument(format!(
            "{} is a binary file, not an rdb SQLite proxy descriptor",
            path.display()
        ))
    })?;
    let Some(body) = text.strip_prefix(PROXY_MAGIC) else {
        return Err(RdbError::InvalidArgument(format!(
            "{} is missing RDBSQLITEPROXY01 header",
            path.display()
        )));
    };
    let desc: ProxyDescriptor = serde_json::from_str(body.trim())
        .map_err(|e| RdbError::InvalidArgument(format!("corrupt proxy descriptor: {e}")))?;
    if desc.endpoint.trim().is_empty() || desc.database_id.trim().is_empty() {
        return Err(RdbError::InvalidArgument(
            "proxy descriptor missing endpoint or database_id".into(),
        ));
    }
    Ok(Some(desc))
}

/// Atomically persist a proxy descriptor file (`write tmp + rename`).
pub fn write_descriptor_atomic(path: &Path, desc: &ProxyDescriptor) -> Result<(), RdbError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| RdbError::Io(e.to_string()))?;
        }
    }
    let payload = format!(
        "{PROXY_MAGIC}{}\n",
        serde_json::to_string_pretty(desc).map_err(|e| RdbError::Protocol(e.to_string()))?
    );
    let tmp = path.with_extension(format!(
        "rdbproxy.{}.{}.tmp",
        std::process::id(),
        MEM_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, payload.as_bytes()).map_err(|e| RdbError::Io(e.to_string()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        RdbError::Io(e.to_string())
    })
}

/// Resolve or atomically create a [`ProxyDescriptor`] for `path`.
pub fn open_or_create_descriptor(
    path: &str,
    server_override: Option<&str>,
    create_if_missing: bool,
) -> Result<(Option<PathBuf>, ProxyDescriptor), RdbError> {
    let trimmed = path.trim();
    if trimmed == ":memory:" || trimmed.is_empty() {
        let ep = resolve_server_endpoint(server_override)?;
        let seq = MEM_SEQ.fetch_add(1, Ordering::Relaxed);
        let desc = ProxyDescriptor {
            version: 1,
            endpoint: ep,
            database_id: format!("mem_{}_{seq}", std::process::id()),
            read_preference: default_read_pref(),
            ephemeral_memory: true,
        };
        return Ok((None, desc));
    }
    let clean_path = trimmed.strip_prefix("file:").unwrap_or(trimmed);
    let clean_path = clean_path.split('?').next().unwrap_or(clean_path);
    let p = PathBuf::from(clean_path);
    if let Some(mut existing) = read_descriptor(&p)? {
        if let Some(ov) = server_override.filter(|s| !s.trim().is_empty()) {
            existing.endpoint = ov.trim().to_string();
        }
        return Ok((Some(p), existing));
    }
    if !create_if_missing {
        return Err(RdbError::Io(format!(
            "SQLITE_CANTOPEN: proxy file does not exist: {}",
            p.display()
        )));
    }
    let ep = resolve_server_endpoint(server_override)?;
    let desc = ProxyDescriptor {
        version: 1,
        endpoint: ep,
        database_id: derive_database_id(&p),
        read_preference: default_read_pref(),
        ephemeral_memory: false,
    };
    write_descriptor_atomic(&p, &desc)?;
    Ok((Some(p), desc))
}

fn resolve_server_endpoint(override_url: Option<&str>) -> Result<String, RdbError> {
    if let Some(u) = override_url.filter(|s| !s.trim().is_empty()) {
        return Ok(u.trim().to_string());
    }
    if let Ok(u) = std::env::var("RDB_SQLITE_SERVER") {
        if !u.trim().is_empty() {
            return Ok(u.trim().to_string());
        }
    }
    if let Ok(u) = std::env::var("RDB_DATABASE_URL") {
        if !u.trim().is_empty() {
            return Ok(u.trim().to_string());
        }
    }
    Err(RdbError::InvalidArgument(
        "RDB_SQLITE_SERVER (or explicit server URL) is required to create a proxy .db file".into(),
    ))
}

/// Remove a local proxy descriptor file (best-effort if already absent).
pub fn remove_proxy_file(path: &Path) -> Result<(), RdbError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RdbError::Io(e.to_string())),
    }
}
