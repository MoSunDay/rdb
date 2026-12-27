//! Multi-file SQLite namespace isolation over Hrana HTTP (`11-4`):
//! Maps `X-Rdb-Database` / `/v2/db/<key>/pipeline` onto `__db_<ns>__<table>`.

use std::collections::{HashMap, HashSet};

use crate::sql::exec::{ExecOutcome, SqlSession};
use crate::sql::parse::ast::{Statement, TableRef};

pub use super::namespace_rewrite::rewrite_stmt_for_namespace;
use crate::sql::storage::{catalog, schema::Value};
use crate::state::Shared;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachCmd {
    Attach { target: String, alias: String },
    Detach { alias: String },
}

pub fn sanitize_db_key(raw: &str) -> Result<Option<String>, &'static str> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("rdb") {
        return Ok(None);
    }
    if t.len() > 64
        || !t
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("invalid database namespace key");
    }
    Ok(Some(t.to_ascii_lowercase()))
}

pub fn parse_route_db(
    path: &str,
    headers: &[(String, String)],
) -> Result<Option<(Option<String>, &'static str)>, &'static str> {
    if let Some(rest) = path
        .strip_prefix("/v2/db/")
        .or_else(|| path.strip_prefix("/v3/db/"))
    {
        if let Some((raw_key, action)) = rest.split_once('/') {
            let db = sanitize_db_key(raw_key)?;
            return match action {
                "pipeline" => Ok(Some((db, "pipeline"))),
                "drop" => Ok(Some((db, "drop"))),
                _ => Ok(None),
            };
        }
        return Ok(None);
    }
    if path == "/v2/pipeline" || path == "/v3/pipeline" {
        let hdr = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-rdb-database"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        return Ok(Some((sanitize_db_key(hdr)?, "pipeline")));
    }
    Ok(None)
}

#[inline]
pub fn ns_prefix(ns: &str) -> String {
    format!("__db_{ns}__")
}

pub(crate) fn is_system_table(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    matches!(
        l.as_str(),
        "sqlite_master"
            | "sqlite_schema"
            | "sqlite_sequence"
            | "sqlite_temp_master"
            | "sqlite_temp_schema"
    ) || l.starts_with("information_schema.")
}

pub(crate) fn qualify_table(
    name: &str,
    ns: &str,
    _attached: &HashMap<String, String>,
    ctes: &HashSet<String>,
) -> String {
    if name.starts_with("__db_")
        || is_system_table(name)
        || ctes.contains(&name.to_ascii_lowercase())
    {
        return name.to_string();
    }
    format!("{}{name}", ns_prefix(ns))
}

/// Rewrite `<attached_alias>.<table>` (outside quotes) to `__db_<att_ns>__<table>`
/// before SQL parsing so `ATTACH DATABASE` works seamlessly with single-part names.
pub fn rewrite_attached_sql(sql: &str, attached: &HashMap<String, String>) -> String {
    if attached.is_empty() || !sql.contains('.') {
        return sql.to_string();
    }
    let mut out = sql.to_string();
    for (alias, att_ns) in attached {
        let needle = format!("{alias}.");
        let pfx = ns_prefix(att_ns);
        let mut res = String::with_capacity(out.len() + 16);
        let bytes = out.as_bytes();
        let mut i = 0;
        let mut in_sq = false;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                in_sq = !in_sq;
                res.push('\'');
                i += 1;
            } else if !in_sq
                && out[i..].len() >= needle.len()
                && out[i..i + needle.len()].eq_ignore_ascii_case(&needle)
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            {
                res.push_str(&pfx);
                i += needle.len();
            } else {
                let Some(ch) = out[i..].chars().next() else { break; };
                res.push(ch);
                i += ch.len_utf8();
            }
        }
        out = res;
    }
    out
}

pub fn parse_attach_detach(sql: &str) -> Option<AttachCmd> {
    let t = sql.trim().trim_end_matches(';').trim();
    let up = t.to_ascii_uppercase();
    fn strip_db(s: &str) -> &str {
        if s.len() >= 9 && s[..9].eq_ignore_ascii_case("DATABASE ") {
            s[9..].trim()
        } else {
            s
        }
    }
    if up.starts_with("ATTACH ") {
        let rest = strip_db(t[7..].trim());
        let idx = rest.to_ascii_uppercase().rfind(" AS ")?;
        let target = rest[..idx]
            .trim()
            .trim_matches('\'')
            .trim_matches('"')
            .to_string();
        let alias = rest[idx + 4..]
            .trim()
            .trim_matches('"')
            .trim_matches('`')
            .to_ascii_lowercase();
        return (!target.is_empty() && !alias.is_empty())
            .then_some(AttachCmd::Attach { target, alias });
    }
    if up.starts_with("DETACH ") {
        let alias = strip_db(t[7..].trim())
            .trim_matches('"')
            .trim_matches('`')
            .to_ascii_lowercase();
        return (!alias.is_empty()).then_some(AttachCmd::Detach { alias });
    }
    None
}

pub fn derive_attach_ns(raw: &str) -> String {
    if let Ok(Some(clean)) = sanitize_db_key(raw) {
        return clean;
    }
    let stem = std::path::Path::new(raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("db");
    let mut h: u64 = 0xcbf29ce484222325;
    for b in raw.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    let safe: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase();
    format!(
        "{}_{:012x}",
        if safe.is_empty() { "db" } else { &safe },
        h & 0xffff_ffff_ffff
    )
}

pub fn filter_namespace_outcome(stmt: &Statement, ns: &str, outcome: &mut ExecOutcome) {
    let pfx = ns_prefix(ns);
    let is_meta = matches!(stmt, Statement::ShowTables)
        || matches!(stmt, Statement::Select(q) if matches!(&q.from, TableRef::Table { name, .. } if is_system_table(name)));
    if !is_meta {
        return;
    }
    if let ExecOutcome::Rows { rows, .. } = outcome {
        rows.retain_mut(|row| {
            let mut belongs = false;
            for cell in row.iter_mut() {
                if let Value::Str(ref mut s) = cell {
                    if let Some(stripped) = s.strip_prefix(&pfx) {
                        *s = stripped.to_string();
                        belongs = true;
                    } else if s.contains(&pfx) {
                        *s = s.replace(&pfx, "");
                        belongs = true;
                    }
                }
            }
            belongs
        });
    }
}

pub async fn drop_namespace_tables(shared: &Shared, ns: &str) -> Result<usize, String> {
    let pfx = ns_prefix(ns);
    let tables: Vec<String> = catalog::list_tables(shared)
        .into_iter()
        .map(|s| s.name)
        .filter(|n| n.starts_with(&pfx))
        .collect();
    let mut sess = SqlSession::default();
    let mut dropped = 0usize;
    for tbl in tables {
        let stmt = Statement::DropTable {
            name: tbl,
            if_exists: true,
        };
        crate::sql::exec::execute(shared, &mut sess, stmt)
            .await
            .map_err(|e| e.to_string())?;
        dropped += 1;
    }
    Ok(dropped)
}
