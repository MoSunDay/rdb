//! SQLite/MySQL `CREATE TRIGGER`, `DROP TRIGGER`, and `FOREIGN KEY` / `CHECK`
//! DDL parsing helpers (`03-4`). Pure free functions, zero state.

use sqlparser::ast::{ForeignKeyConstraint, ReferentialAction};

use crate::sql::parse::ast::Statement;
use crate::sql::parse::error::{SqlError, SqlResult};
use crate::sql::storage::schema::{FkAction, ForeignKeyDef, TriggerEvent, TriggerTiming};

/// Attempt to parse `CREATE [TEMP|TEMPORARY] TRIGGER ...` or `DROP TRIGGER ...`
/// before handing off to `sqlparser`, since SQLite's `BEGIN ... ; END` trigger
/// grammar differs from `MySqlDialect`.
pub(crate) fn try_parse_trigger(raw: &str) -> SqlResult<Option<Statement>> {
    let trimmed = strip_comments(raw).trim().trim_end_matches(';').trim();
    let up = trimmed.to_ascii_uppercase();
    if up.starts_with("DROP TRIGGER ")
        || up.starts_with("DROP TRIGGER\t")
        || up.starts_with("DROP TRIGGER\n")
    {
        return Ok(Some(parse_drop_trigger(trimmed)?));
    }
    if up.starts_with("CREATE TRIGGER ")
        || up.starts_with("CREATE TEMP TRIGGER ")
        || up.starts_with("CREATE TEMPORARY TRIGGER ")
    {
        return Ok(Some(parse_create_trigger(trimmed)?));
    }
    Ok(None)
}

fn strip_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            match rest.find('\n') {
                Some(i) => s = &rest[i + 1..],
                None => return "",
            }
        } else if let Some(rest) = s.strip_prefix("/*") {
            match rest.find("*/") {
                Some(i) => s = &rest[i + 2..],
                None => return s,
            }
        } else {
            return s;
        }
    }
}

fn parse_drop_trigger(trimmed: &str) -> SqlResult<Statement> {
    let rest = trimmed["DROP TRIGGER".len()..].trim();
    let up = rest.to_ascii_uppercase();
    let (if_exists, name_raw) = if up.starts_with("IF EXISTS ") {
        (true, rest["IF EXISTS".len()..].trim())
    } else {
        (false, rest)
    };
    let name = unquote_ident(name_raw)?;
    Ok(Statement::DropTrigger { name, if_exists })
}

fn parse_create_trigger(trimmed: &str) -> SqlResult<Statement> {
    let begin_pos = find_keyword_outside_quotes(trimmed, "BEGIN")
        .ok_or_else(|| SqlError::parse("CREATE TRIGGER requires BEGIN ... END body"))?;
    let header = trimmed[..begin_pos].trim();
    let after_begin = trimmed[begin_pos + 5..].trim();
    let end_pos = rfind_keyword_outside_quotes(after_begin, "END")
        .ok_or_else(|| SqlError::parse("CREATE TRIGGER missing terminating END"))?;
    let body_raw = after_begin[..end_pos].trim();
    let body_stmts = split_trigger_body(body_raw)?;
    if body_stmts.is_empty() {
        return Err(SqlError::parse(
            "CREATE TRIGGER body must contain at least one statement",
        ));
    }

    // Parse header: CREATE [TEMP|TEMPORARY] TRIGGER [IF NOT EXISTS] name
    //   (BEFORE|AFTER) (INSERT|UPDATE [OF c1, c2]|DELETE) ON tbl [FOR EACH ROW] [WHEN expr]
    let when_pos = find_keyword_outside_quotes(header, "WHEN");
    let (head_main, when_sql) = match when_pos {
        Some(pos) => (
            header[..pos].trim(),
            Some(header[pos + 4..].trim().to_string()),
        ),
        None => (header, None),
    };
    let tokens = tokenize_header(head_main);
    let mut i = 0usize;
    expect_kw(&tokens, &mut i, "CREATE")?;
    if peek_kw(&tokens, i, "TEMP") || peek_kw(&tokens, i, "TEMPORARY") {
        i += 1;
    }
    expect_kw(&tokens, &mut i, "TRIGGER")?;
    let if_not_exists = if peek_kw(&tokens, i, "IF")
        && peek_kw(&tokens, i + 1, "NOT")
        && peek_kw(&tokens, i + 2, "EXISTS")
    {
        i += 3;
        true
    } else {
        false
    };
    let name = next_ident(&tokens, &mut i, "trigger name")?;
    let timing = if peek_kw(&tokens, i, "BEFORE") {
        i += 1;
        TriggerTiming::Before
    } else if peek_kw(&tokens, i, "AFTER") {
        i += 1;
        TriggerTiming::After
    } else {
        TriggerTiming::Before
    };
    let mut update_columns = Vec::new();
    let event = if peek_kw(&tokens, i, "INSERT") {
        i += 1;
        TriggerEvent::Insert
    } else if peek_kw(&tokens, i, "DELETE") {
        i += 1;
        TriggerEvent::Delete
    } else if peek_kw(&tokens, i, "UPDATE") {
        i += 1;
        if peek_kw(&tokens, i, "OF") {
            i += 1;
            while i < tokens.len() && !peek_kw(&tokens, i, "ON") {
                for raw in tokens[i].split(',') {
                    let col = raw.trim();
                    if !col.is_empty() {
                        update_columns.push(unquote_ident(col)?);
                    }
                }
                i += 1;
            }
        }
        TriggerEvent::Update
    } else {
        return Err(SqlError::parse(
            "CREATE TRIGGER expects INSERT, UPDATE, or DELETE",
        ));
    };
    expect_kw(&tokens, &mut i, "ON")?;
    let table = next_ident(&tokens, &mut i, "target table")?;
    if peek_kw(&tokens, i, "FOR")
        && peek_kw(&tokens, i + 1, "EACH")
        && peek_kw(&tokens, i + 2, "ROW")
    {
        i += 3;
    }
    if i != tokens.len() {
        return Err(SqlError::parse(format!(
            "unexpected token '{}' in CREATE TRIGGER header",
            tokens[i]
        )));
    }
    Ok(Statement::CreateTrigger {
        name,
        if_not_exists,
        table,
        timing,
        event,
        update_columns,
        when_sql,
        body_stmts,
        raw_sql: trimmed.to_string(),
    })
}

/// Split semicolon-separated statements inside `BEGIN ... END`, ignoring quotes.
fn split_trigger_body(body: &str) -> SqlResult<Vec<String>> {
    let mut out = Vec::new();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'\'' | b'"' | b'`') {
            i = skip_quoted(bytes, i);
            continue;
        }
        if b == b';' {
            let piece = body[start..i].trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail = body[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    Ok(out)
}

fn find_keyword_outside_quotes(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kb = kw.as_bytes();
    let mut i = 0usize;
    while i + kb.len() <= bytes.len() {
        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            i = skip_quoted(bytes, i);
            continue;
        }
        if bytes[i..i + kb.len()].eq_ignore_ascii_case(kb)
            && is_word_boundary(bytes, i, i + kb.len())
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn rfind_keyword_outside_quotes(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kb = kw.as_bytes();
    let mut i = 0usize;
    let mut found = None;
    while i + kb.len() <= bytes.len() {
        if matches!(bytes[i], b'\'' | b'"' | b'`') {
            i = skip_quoted(bytes, i);
            continue;
        }
        if bytes[i..i + kb.len()].eq_ignore_ascii_case(kb)
            && is_word_boundary(bytes, i, i + kb.len())
        {
            found = Some(i);
        }
        i += 1;
    }
    found
}

fn skip_quoted(bytes: &[u8], mut i: usize) -> usize {
    let q = bytes[i];
    i += 1;
    while i < bytes.len() {
        if bytes[i] == q {
            i += 1;
            if i < bytes.len() && bytes[i] == q {
                i += 1;
                continue;
            }
            break;
        }
        if q == b'\'' && bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        i += 1;
    }
    i
}

fn is_word_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let left =
        start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
    let right = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
    left && right
}

fn tokenize_header(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn peek_kw(tokens: &[String], i: usize, kw: &str) -> bool {
    tokens.get(i).is_some_and(|t| t.eq_ignore_ascii_case(kw))
}

fn expect_kw(tokens: &[String], i: &mut usize, kw: &str) -> SqlResult<()> {
    if peek_kw(tokens, *i, kw) {
        *i += 1;
        Ok(())
    } else {
        Err(SqlError::parse(format!(
            "expected keyword {kw} in CREATE TRIGGER"
        )))
    }
}

fn next_ident(tokens: &[String], i: &mut usize, what: &str) -> SqlResult<String> {
    let raw = tokens
        .get(*i)
        .ok_or_else(|| SqlError::parse(format!("missing {what} in CREATE TRIGGER")))?;
    *i += 1;
    unquote_ident(raw)
}

fn unquote_ident(raw: &str) -> SqlResult<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(SqlError::parse("empty identifier"));
    }
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('`') && s.ends_with('`') && s.len() >= 2)
        || (s.starts_with('[') && s.ends_with(']') && s.len() >= 2)
    {
        return Ok(s[1..s.len() - 1].to_string());
    }
    Ok(s.to_string())
}

/// Translate sqlparser `ReferentialAction` into persisted [`FkAction`].
pub(crate) fn translate_fk_action(a: Option<&ReferentialAction>) -> FkAction {
    match a {
        Some(ReferentialAction::Cascade) => FkAction::Cascade,
        Some(ReferentialAction::SetNull) => FkAction::SetNull,
        Some(ReferentialAction::SetDefault) => FkAction::SetDefault,
        Some(ReferentialAction::Restrict) => FkAction::Restrict,
        Some(ReferentialAction::NoAction) | None => FkAction::NoAction,
    }
}

/// Translate table-level or column-level `ForeignKeyConstraint` into [`ForeignKeyDef`].
pub(crate) fn translate_fk_constraint(
    fk: &ForeignKeyConstraint,
    override_col: Option<&str>,
) -> SqlResult<ForeignKeyDef> {
    let columns = match override_col {
        Some(col) => vec![col.to_string()],
        None => fk.columns.iter().map(|id| id.value.clone()).collect(),
    };
    if columns.is_empty() {
        return Err(SqlError::parse(
            "FOREIGN KEY must specify at least one column",
        ));
    }
    let ref_table = crate::sql::parse::translate::object_name(&fk.foreign_table)?;
    let ref_columns: Vec<String> = fk
        .referred_columns
        .iter()
        .map(|id| id.value.clone())
        .collect();
    Ok(ForeignKeyDef {
        name: fk.name.as_ref().map(|n| n.value.clone()),
        columns,
        ref_table,
        ref_columns,
        on_delete: translate_fk_action(fk.on_delete.as_ref()),
        on_update: translate_fk_action(fk.on_update.as_ref()),
    })
}
