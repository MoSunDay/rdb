//! Control-plane health/readiness endpoints (`/healthz`, `/readyz`) and
//! authenticated online hot-backup (`/admin/backup`) routed through
//! `StoragePort::create_checkpoint` with strict path-traversal defense.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[cfg(feature = "full")]
use crate::storage_port::{from_legacy_store, tx_backup};
use crate::store::Store;

/// Validate `raw_dest` as a safe relative checkpoint destination below
/// `{base_dir}/backups/`: refuses empty names, NULs, backslashes, absolute
/// paths, `..` traversal components, symlinks, and already-existing targets.
pub fn validate_backup_dest(base_dir: &Path, raw_dest: &str) -> Result<PathBuf, String> {
    let trimmed = raw_dest.trim();
    if trimmed.is_empty() {
        return Err("missing backup destination 'dest'".to_string());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.starts_with('/') {
        return Err("invalid backup destination path".to_string());
    }
    let rel = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() || s.starts_with('.') {
                    return Err("invalid backup destination segment".to_string());
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("path traversal is forbidden in backup destination".to_string());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("empty backup destination path".to_string());
    }
    let backup_root = base_dir.join("backups");
    if let Ok(meta) = std::fs::symlink_metadata(&backup_root) {
        if meta.file_type().is_symlink() {
            return Err("refusing to write backup through symlinked backups dir".to_string());
        }
    }
    let full = backup_root.join(&clean);
    if std::fs::symlink_metadata(&full).is_ok() {
        return Err(format!(
            "backup destination already exists: {}",
            clean.display()
        ));
    }
    Ok(full)
}

/// Render `GET /healthz` JSON response.
pub fn route_healthz(store_ready: bool, backend: &str, mode: &str) -> (&'static str, String) {
    ("200 OK", serde_json::json!({"status": "ok", "store_ready": store_ready, "backend": backend, "mode": mode}).to_string())
}

/// Render `GET /readyz` JSON response (storage backend, mode, epoch, watermark).
pub fn route_readyz(
    store: Option<&Arc<Store>>,
    backend: &str,
    mode: &str,
    epoch: u64,
    watermark: u64,
) -> (&'static str, String) {
    let Some(st) = store else {
        return ("503 Service Unavailable", serde_json::json!({"ready": false, "backend": backend, "mode": mode, "epoch": epoch, "watermark": watermark}).to_string());
    };
    let last_seq = st.db.latest_sequence_number();
    ("200 OK", serde_json::json!({"ready": true, "backend": backend, "mode": mode, "epoch": epoch, "watermark": watermark, "last_seq": last_seq}).to_string())
}

/// Handle `POST /admin/backup?dest=<name>`: enforces POST, constant-time token
/// auth (`Authorization: Bearer <token>` or `?token=<token>`), traversal guard,
/// and invokes `BackupPort::create_checkpoint`.
#[cfg(feature = "full")]
pub fn route_admin_backup(
    store: Option<&Arc<Store>>,
    method: &str,
    head: &str,
    token: &str,
    params: &[(String, String)],
) -> (&'static str, String) {
    let jerr = |e: &str| serde_json::json!({"ok": false, "error": e}).to_string();
    if !method.eq_ignore_ascii_case("POST") {
        return ("405 Method Not Allowed", jerr("POST required"));
    }
    if !admin_authorized(head, params, token) {
        return ("401 Unauthorized", jerr("unauthorized"));
    }
    let Some(st) = store else {
        return ("503 Service Unavailable", jerr("store not ready"));
    };
    let dest_arg = params
        .iter()
        .find(|(k, _)| k == "dest")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let base_dir = st.db.path().parent().unwrap_or_else(|| st.db.path());
    let dest_path = match validate_backup_dest(base_dir, dest_arg) {
        Ok(p) => p,
        Err(e) => return ("400 Bad Request", jerr(&e)),
    };
    if let Some(parent) = dest_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return (
                "500 Internal Server Error",
                jerr(&format!("mkdir backup dir: {e}")),
            );
        }
    }
    let port = from_legacy_store(Arc::clone(st));
    match tx_backup::create_checkpoint(&port, &dest_path) {
        Ok(s) => (
            "200 OK",
            serde_json::json!({"ok": true, "dest_dir": s.dest_dir, "last_seq": s.last_seq, "file_count": s.file_count, "total_bytes": s.total_bytes}).to_string(),
        ),
        Err(e) => ("500 Internal Server Error", jerr(&e.to_string())),
    }
}

#[cfg(feature = "full")]
fn admin_authorized(head: &str, params: &[(String, String)], expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let hdr_ok = head.lines().skip(1).any(|line| {
        let Some((k, v)) = line.split_once(':') else {
            return false;
        };
        if !k.trim().eq_ignore_ascii_case("authorization") {
            return false;
        }
        let Some((scheme, rest)) = v.trim().split_once(char::is_whitespace) else {
            return false;
        };
        scheme.eq_ignore_ascii_case("bearer")
            && crate::utils::ct_eq(rest.trim_start().as_bytes(), expected.as_bytes())
    });
    let query_ok = params
        .iter()
        .any(|(k, v)| k == "token" && crate::utils::ct_eq(v.as_bytes(), expected.as_bytes()));
    hdr_ok | query_ok
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;

    #[test]
    fn backup_dest_blocks_traversal_and_admin_backup_auth_and_checkpoint() {
        let dir = tempfile::tempdir().expect("tempdir");
        for bad in [
            "",
            "../escape",
            "/etc/passwd",
            "a/../../b",
            ".hidden",
            "a\\b",
        ] {
            assert!(validate_backup_dest(dir.path(), bad).is_err(), "{bad}");
        }
        let ok = validate_backup_dest(dir.path(), "snap-01").unwrap();
        assert_eq!(ok, dir.path().join("backups/snap-01"));

        let st = Arc::new(crate::store::open(dir.path().join("data").to_str().unwrap()).unwrap());
        crate::store::set(&st, b"kv/", b"k1", b"v1").unwrap();

        let (st_405, _) =
            route_admin_backup(Some(&st), "GET", "", "tok", &[("dest".into(), "s1".into())]);
        assert_eq!(st_405, "405 Method Not Allowed");
        let (st_401, _) = route_admin_backup(
            Some(&st),
            "POST",
            "",
            "tok",
            &[("dest".into(), "s1".into())],
        );
        assert_eq!(st_401, "401 Unauthorized");
        let (st_400, _) = route_admin_backup(
            Some(&st),
            "POST",
            "POST /admin/backup HTTP/1.1\r\nAuthorization: Bearer tok\r\n",
            "tok",
            &[("dest".into(), "../bad".into())],
        );
        assert_eq!(st_400, "400 Bad Request");
        let (st_200, body) = route_admin_backup(
            Some(&st),
            "POST",
            "POST /admin/backup HTTP/1.1\r\nAuthorization: Bearer tok\r\n",
            "tok",
            &[("dest".into(), "snap1".into())],
        );
        assert_eq!(st_200, "200 OK", "{body}");
        assert!(body.contains("\"ok\":true"));
        let reopened =
            crate::store::open(dir.path().join("backups/snap1").to_str().unwrap()).unwrap();
        assert_eq!(
            crate::store::get(&reopened, b"kv/", b"k1").unwrap(),
            Some(b"v1".to_vec())
        );
    }
}
