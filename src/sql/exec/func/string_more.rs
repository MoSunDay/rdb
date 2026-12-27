//! Second half of the string family: SUBSTRING, LPAD/RPAD, LOCATE/
//! INSTR, REPLACE and the TRIM forms. Split from `string.rs` at the
//! file budget; the two halves share `value_text`/`text_arg`/`int_arg`
//! coercions and the NULL-propagates convention.

use crate::sql::parse::error::{ErrorCode, SqlError, SqlResult};
use crate::sql::storage::schema::Value;

use super::string::{int_arg, text_arg, MAX_FUNC_RESULT_BYTES};
use super::wrong_param_count;

/// Evaluate one string_more function; `None` = name not owned here.
pub fn eval(name: &str, args: &[Value]) -> Option<SqlResult<Value>> {
    match name {
        "substring" => Some(substring(name, args)),
        "lpad" => Some(pad(name, args, true)),
        "rpad" => Some(pad(name, args, false)),
        "locate" => Some(locate(name, args)),
        "instr" => Some(instr(name, args)),
        "replace" => Some(replace(name, args)),
        "trim" => Some(trim(name, args)),
        "printf" => Some(sqlite_printf(name, args)),
        _ => None,
    }
}

/// SUBSTRING(s, pos[, len]): 1-based, negative pos counts from the
/// end, pos 0 / past-the-end / len <= 0 all yield ''.
fn substring(name: &str, args: &[Value]) -> SqlResult<Value> {
    let invalid = || wrong_param_count(name);
    let (s, pos, len) = match args {
        [s, pos] => (s, pos, None),
        [s, pos, len] => (s, pos, Some(len)),
        _ => return Err(invalid()),
    };
    if matches!(s, Value::Null) || matches!(pos, Value::Null) {
        return Ok(Value::Null);
    }
    if let Some(l) = len {
        if matches!(l, Value::Null) {
            return Ok(Value::Null);
        }
    }
    let pos = int_arg(pos)?;
    if let Value::Bytes(bytes) = s {
        let total = bytes.len() as i64;
        let len = match len {
            Some(l) => int_arg(l)?,
            None => total,
        };
        let start0 = if pos < 0 { total + 1 + pos } else { pos } - 1;
        if start0 < 0 || start0 >= total || len <= 0 {
            return Ok(Value::Bytes(Vec::new()));
        }
        let take = len.min(total - start0) as usize;
        return Ok(Value::Bytes(
            bytes[start0 as usize..start0 as usize + take].to_vec(),
        ));
    }
    let full = text_arg(s)?;
    let truncated = full.split('\0').next().unwrap_or("");
    let chars: Vec<char> = truncated.chars().collect();
    let total = chars.len() as i64;
    let len = match len {
        Some(l) => int_arg(l)?,
        None => total,
    };
    // 1-based start; negative wraps to total+1+pos.
    let start0 = if pos < 0 { total + 1 + pos } else { pos } - 1;
    if start0 < 0 || start0 >= total || len <= 0 {
        return Ok(Value::Str(String::new()));
    }
    let take = len.min(total - start0) as usize;
    Ok(Value::Str(
        chars[start0 as usize..start0 as usize + take]
            .iter()
            .collect(),
    ))
}

/// LPAD/RPAD(s, len, pad): len < s truncates; the pad repeats; NULL
/// pad (or an empty pad that would be needed) is NULL, like MySQL.
/// The result is exactly `len` characters, and its byte length is
/// decided BEFORE any buffer is built: past MAX_FUNC_RESULT_BYTES the
/// call is NULL (a huge `len` must not become a huge allocation).
fn pad(name: &str, args: &[Value], left: bool) -> SqlResult<Value> {
    let [s, len, pad] = args else {
        return Err(wrong_param_count(name));
    };
    if matches!(s, Value::Null) || matches!(len, Value::Null) || matches!(pad, Value::Null) {
        return Ok(Value::Null);
    }
    let len = int_arg(len)?;
    if len < 0 {
        return Ok(Value::Null);
    }
    let want = len as usize;
    let s: Vec<char> = text_arg(s)?.chars().collect();
    if s.len() >= want {
        // Truncate to exactly `want` characters (MySQL keeps the head).
        let bytes: usize = s[..want].iter().map(|c| c.len_utf8()).sum();
        if bytes > MAX_FUNC_RESULT_BYTES {
            return Ok(Value::Null);
        }
        return Ok(Value::Str(s[..want].iter().collect()));
    }
    let pad: Vec<char> = text_arg(pad)?.chars().collect();
    if pad.is_empty() {
        return Ok(Value::Null);
    }
    // Exact result bytes without building it: the kept text plus pad
    // cycles (u128 -- `want - s.len()` can approach i64 range).
    let need = want as u128 - s.len() as u128;
    let cycle: u128 = pad.iter().map(|c| c.len_utf8() as u128).sum();
    let head: u128 = pad
        .iter()
        .take((need % pad.len() as u128) as usize)
        .map(|c| c.len_utf8() as u128)
        .sum();
    let bytes = s.len() as u128 + need / pad.len() as u128 * cycle + head;
    if bytes > MAX_FUNC_RESULT_BYTES as u128 {
        return Ok(Value::Null);
    }
    let mut filled: Vec<char> = Vec::with_capacity(want);
    let need = want - s.len();
    while filled.len() < need {
        let take = (need - filled.len()).min(pad.len());
        filled.extend_from_slice(&pad[..take]);
    }
    if left {
        filled.extend_from_slice(&s);
        Ok(Value::Str(filled.into_iter().collect()))
    } else {
        filled.splice(0..0, s.iter().copied());
        Ok(Value::Str(filled.into_iter().collect()))
    }
}

/// LOCATE(substr, s[, pos]): 1-based, 0 when absent, NULL operands
/// are NULL, a start position < 1 never matches. INSTR(s, substr) is
/// the same search with the arguments flipped.
fn locate(name: &str, args: &[Value]) -> SqlResult<Value> {
    let (needle, hay, from) = match args {
        [n, h] => (n, h, 1),
        // NULL start position is NULL before the count coercion.
        [_, _, Value::Null] => return Ok(Value::Null),
        [n, h, f] => (n, h, int_arg(f)?),
        _ => return Err(wrong_param_count(name)),
    };
    if matches!(needle, Value::Null) || matches!(hay, Value::Null) {
        return Ok(Value::Null);
    }
    let needle = text_arg(needle)?;
    let hay = text_arg(hay)?;
    Ok(Value::Int(find_from(&hay, &needle, from)))
}

fn instr(name: &str, args: &[Value]) -> SqlResult<Value> {
    let [hay, needle] = args else {
        return Err(wrong_param_count(name));
    };
    if matches!(needle, Value::Null) || matches!(hay, Value::Null) {
        return Ok(Value::Null);
    }
    let needle = text_arg(needle)?;
    let hay = text_arg(hay)?;
    Ok(Value::Int(find_from(&hay, &needle, 1)))
}

/// Character-index (1-based) of `needle` in `hay` at/after `from`.
fn find_from(hay: &str, needle: &str, from: i64) -> i64 {
    if from < 1 {
        return 0;
    }
    let hay_chars: Vec<char> = hay.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    let start = (from - 1) as usize;
    if start > hay_chars.len() {
        return 0;
    }
    if needle_chars.is_empty() {
        // MySQL: the empty needle matches at the start position.
        return start as i64 + 1;
    }
    let mut i = start;
    while i + needle_chars.len() <= hay_chars.len() {
        if hay_chars[i..i + needle_chars.len()] == needle_chars[..] {
            return i as i64 + 1;
        }
        i += 1;
    }
    0
}

/// REPLACE(s, from, to): empty `from` leaves s unchanged; any NULL
/// operand is NULL.
fn replace(name: &str, args: &[Value]) -> SqlResult<Value> {
    let [s, from, to] = args else {
        return Err(wrong_param_count(name));
    };
    if matches!(s, Value::Null) || matches!(from, Value::Null) || matches!(to, Value::Null) {
        return Ok(Value::Null);
    }
    let s = text_arg(s)?;
    let from = text_arg(from)?;
    let to = text_arg(to)?;
    if from.is_empty() {
        return Ok(Value::Str(s));
    }
    let count = s.matches(&from).count();
    let final_len = if to.len() >= from.len() {
        let growth = to.len() - from.len();
        count
            .checked_mul(growth)
            .and_then(|g| s.len().checked_add(g))
    } else {
        let shrink = from.len() - to.len();
        Some(s.len().saturating_sub(count.saturating_mul(shrink)))
    };
    if final_len.is_none_or(|n| n > MAX_FUNC_RESULT_BYTES) {
        return Ok(Value::Null);
    }
    Ok(Value::Str(s.replace(&from, &to)))
}

/// TRIM(s) strips spaces; TRIM(s, remstr, BOTH|LEADING|TRAILING)
/// (translated from the `TRIM(.. FROM ..)` special form) strips
/// repeated remstr occurrences on that side.
fn trim(name: &str, args: &[Value]) -> SqlResult<Value> {
    match args {
        [s] => {
            if matches!(s, Value::Null) {
                return Ok(Value::Null);
            }
            Ok(Value::Str(text_arg(s)?.trim_matches(' ').to_string()))
        }
        [s, remstr, mode] => {
            if matches!(s, Value::Null) || matches!(remstr, Value::Null) {
                return Ok(Value::Null);
            }
            let s = text_arg(s)?;
            let rem = text_arg(remstr)?;
            let Value::Str(m) = mode else {
                return Err(SqlError::new(
                    ErrorCode::NotSupported,
                    format!("trim mode {mode:?}"),
                ));
            };
            // MySQL strips repeated occurrences of the whole remstr
            // unit (a char set only when remstr is one char long).
            let out = match m.as_str() {
                "BOTH" => cut_suffix(cut_prefix(&s, &rem), &rem),
                "LEADING" => cut_prefix(&s, &rem),
                "TRAILING" => cut_suffix(&s, &rem),
                other => {
                    return Err(SqlError::new(
                        ErrorCode::NotSupported,
                        format!("trim mode {other}"),
                    ))
                }
            };
            Ok(Value::Str(out.to_string()))
        }
        _ => Err(wrong_param_count(name)),
    }
}

/// Repeatedly drop a whole-string prefix/suffix (the remstr unit).
fn cut_prefix<'a>(t: &'a str, rem: &str) -> &'a str {
    let mut t = t;
    if !rem.is_empty() {
        while t.starts_with(rem) {
            t = &t[rem.len()..];
        }
    }
    t
}

fn cut_suffix<'a>(t: &'a str, rem: &str) -> &'a str {
    let mut t = t;
    if !rem.is_empty() {
        while t.ends_with(rem) {
            t = &t[..t.len() - rem.len()];
        }
    }
    t
}

/// SQLite `printf(fmt, ...)` supporting `%s`, `%d`/`%i`/`%u`, `%f`, `%x`/`%X`, `%c`, `%.*c`, `%%`.
fn sqlite_printf(name: &str, args: &[Value]) -> SqlResult<Value> {
    if args.is_empty() {
        return Err(wrong_param_count(name));
    }
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let fmt = text_arg(&args[0])?;
    let bytes = fmt.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut ai = 1usize;
    let next_arg = |idx: &mut usize| -> Value {
        let v = args.get(*idx).cloned().unwrap_or(Value::Null);
        *idx += 1;
        v
    };
    while i < bytes.len() {
        if bytes[i] != b'%' {
            let Some(ch) = fmt[i..].chars().next() else { break; };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'%' {
            out.push('%');
            i += 1;
            continue;
        }
        while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b' ' | b'0' | b'#') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'*' {
            let _ = next_arg(&mut ai);
            i += 1;
        } else {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        let mut precision: Option<usize> = None;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'*' {
                let n = int_arg(&next_arg(&mut ai)).unwrap_or(0).max(0) as usize;
                precision = Some(n);
                i += 1;
            } else {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                precision = fmt[start..i].parse::<usize>().ok();
            }
        }
        if i >= bytes.len() {
            break;
        }
        let spec = bytes[i] as char;
        i += 1;
        let val = next_arg(&mut ai);
        match spec {
            's' => {
                if !matches!(val, Value::Null) {
                    let s = text_arg(&val)?;
                    match precision {
                        Some(p) => out.extend(s.chars().take(p)),
                        None => out.push_str(&s),
                    }
                }
            }
            'c' => {
                let ch = if matches!(val, Value::Null) {
                    None
                } else {
                    text_arg(&val)?.chars().next()
                };
                let count = precision.unwrap_or(1).min(MAX_FUNC_RESULT_BYTES);
                if let Some(c) = ch {
                    for _ in 0..count {
                        out.push(c);
                    }
                }
            }
            'd' | 'i' => {
                let n = if matches!(val, Value::Null) {
                    0
                } else {
                    int_arg(&val)?
                };
                out.push_str(&n.to_string());
            }
            'u' => {
                let n = if matches!(val, Value::Null) {
                    0
                } else {
                    int_arg(&val)? as u64
                };
                out.push_str(&n.to_string());
            }
            'x' => {
                let n = if matches!(val, Value::Null) {
                    0
                } else {
                    int_arg(&val)? as u64
                };
                out.push_str(&format!("{n:x}"));
            }
            'X' => {
                let n = if matches!(val, Value::Null) {
                    0
                } else {
                    int_arg(&val)? as u64
                };
                out.push_str(&format!("{n:X}"));
            }
            'f' | 'F' | 'g' | 'G' => {
                let f = if matches!(val, Value::Null) {
                    0.0
                } else {
                    match &val {
                        Value::Double(d) => *d,
                        Value::Int(k) => *k as f64,
                        Value::Str(s) => s.parse::<f64>().unwrap_or(0.0),
                        _ => 0.0,
                    }
                };
                let p = precision.unwrap_or(6);
                out.push_str(&format!("{f:.p$}"));
            }
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    Ok(Value::Str(out))
}

#[cfg(test)]
#[path = "string_more_tests.rs"]
mod tests;
