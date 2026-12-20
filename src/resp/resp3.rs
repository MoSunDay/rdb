//! RESP3 wire encoders and pure RESP2 -> RESP3 reply translator (04-1).
//!
//! All existing command handlers continue emitting byte-exact RESP2 frames
//! (zero regression risk for RESP2 clients). When a connection negotiates
//! `HELLO 3`, `translate_reply` deterministically upgrades the reply buffer
//! to RESP3 wire types (`_` Null, `%` Map, `~` Set, `,` Double, `#` Boolean,
//! `>` Push, `=` Verbatim) while preserving binary-safe bulk strings verbatim.

use crate::resp::codec::{append_array, append_bulk, append_bulk_string, append_int};

/// RESP3 Null (`_\r\n`) or RESP2 Null Bulk (`$-1\r\n`).
pub fn append_null(buf: &mut Vec<u8>, proto: u8) {
    if proto >= 3 {
        buf.extend_from_slice(b"_\r\n");
    } else {
        buf.extend_from_slice(b"$-1\r\n");
    }
}

/// RESP3 Boolean (`#t\r\n`/`#f\r\n`) or RESP2 integer (`:1\r\n`/`:0\r\n`).
pub fn append_bool(buf: &mut Vec<u8>, v: bool, proto: u8) {
    if proto >= 3 {
        buf.extend_from_slice(if v { b"#t\r\n" } else { b"#f\r\n" });
    } else {
        append_int(buf, i64::from(v));
    }
}

/// RESP3 Double (`,val\r\n`, including `inf`, `-inf`, `nan`) or RESP2 bulk string.
pub fn append_double(buf: &mut Vec<u8>, v: f64, proto: u8) {
    let s = if v.is_nan() {
        "nan".to_string()
    } else if v.is_infinite() {
        if v.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        }
    } else {
        v.to_string()
    };
    if proto >= 3 {
        buf.push(b',');
        buf.extend_from_slice(s.as_bytes());
        buf.extend_from_slice(b"\r\n");
    } else {
        append_bulk_string(buf, &s);
    }
}

/// RESP3 Map header (`%pairs\r\n`) or RESP2 flat array header (`*(2*pairs)\r\n`).
pub fn append_map_header(buf: &mut Vec<u8>, pairs: usize, proto: u8) {
    if proto >= 3 {
        buf.push(b'%');
        buf.extend_from_slice(pairs.to_string().as_bytes());
        buf.extend_from_slice(b"\r\n");
    } else {
        append_array(buf, pairs * 2);
    }
}

/// RESP3 Set header (`~count\r\n`) or RESP2 array header (`*count\r\n`).
pub fn append_set_header(buf: &mut Vec<u8>, count: usize, proto: u8) {
    if proto >= 3 {
        buf.push(b'~');
        buf.extend_from_slice(count.to_string().as_bytes());
        buf.extend_from_slice(b"\r\n");
    } else {
        append_array(buf, count);
    }
}

/// RESP3 Push header (`>count\r\n`) or RESP2 array header (`*count\r\n`).
pub fn append_push_header(buf: &mut Vec<u8>, count: usize, proto: u8) {
    if proto >= 3 {
        buf.push(b'>');
        buf.extend_from_slice(count.to_string().as_bytes());
        buf.extend_from_slice(b"\r\n");
    } else {
        append_array(buf, count);
    }
}

/// RESP3 Verbatim string (`=len\r\n<enc>:<data>\r\n`, `enc` = 3 ASCII bytes like `txt`)
/// or RESP2 bulk string of `data`.
pub fn append_verbatim(buf: &mut Vec<u8>, enc: [u8; 3], data: &[u8], proto: u8) {
    if proto >= 3 {
        let total = 4 + data.len();
        buf.push(b'=');
        buf.extend_from_slice(total.to_string().as_bytes());
        buf.extend_from_slice(b"\r\n");
        buf.extend_from_slice(&enc);
        buf.push(b':');
        buf.extend_from_slice(data);
        buf.extend_from_slice(b"\r\n");
    } else {
        append_bulk(buf, data);
    }
}

/// Standard Redis `HELLO` handshake map (7 entries: server, version, proto, id, mode, role, modules).
pub fn append_hello_reply(
    buf: &mut Vec<u8>,
    proto: u8,
    client_id: u64,
    is_cluster: bool,
    is_replica: bool,
) {
    append_map_header(buf, 7, proto);
    append_bulk_string(buf, "server");
    append_bulk_string(buf, "rdb");
    append_bulk_string(buf, "version");
    append_bulk_string(buf, "7.2.0");
    append_bulk_string(buf, "proto");
    append_int(buf, i64::from(proto));
    append_bulk_string(buf, "id");
    append_int(buf, client_id as i64);
    append_bulk_string(buf, "mode");
    append_bulk_string(buf, if is_cluster { "cluster" } else { "standalone" });
    append_bulk_string(buf, "role");
    append_bulk_string(buf, if is_replica { "replica" } else { "master" });
    append_bulk_string(buf, "modules");
    append_array(buf, 0);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopHint {
    Default,
    Map,
    Set,
    Double,
}

fn top_hint(cmd: &str, sub: Option<&str>) -> TopHint {
    match (cmd, sub) {
        ("hgetall", _) => TopHint::Map,
        ("config", Some("get")) => TopHint::Map,
        ("command", Some("docs")) => TopHint::Map,
        ("xinfo", Some("stream")) => TopHint::Map,
        ("smembers" | "sunion" | "sinter" | "sdiff", _) => TopHint::Set,
        ("zscore" | "zincrby" | "incrbyfloat" | "hincrbyfloat", _) => TopHint::Double,
        _ => TopHint::Default,
    }
}

/// Translate one complete RESP2 reply frame into RESP3 for a `proto == 3` connection.
/// If `resp2` is malformed or already a native RESP3 frame, returns `resp2` unchanged.
pub fn translate_reply(resp2: &[u8], cmd: &str, sub: Option<&str>) -> Vec<u8> {
    if resp2.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(resp2.len() + 8);
    let mut pos = 0usize;
    let hint = top_hint(cmd, sub);
    if translate_frame(resp2, &mut pos, &mut out, hint) && pos == resp2.len() {
        out
    } else {
        resp2.to_vec()
    }
}

fn find_crlf(buf: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i + 1 < buf.len() {
        if buf[i] == b'\r' && buf[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn translate_frame(buf: &[u8], pos: &mut usize, out: &mut Vec<u8>, hint: TopHint) -> bool {
    let Some(&lead) = buf.get(*pos) else {
        return false;
    };
    let Some(eol) = find_crlf(buf, *pos + 1) else {
        return false;
    };
    let body = &buf[*pos + 1..eol];
    match lead {
        b'+' | b'-' | b':' => {
            out.extend_from_slice(&buf[*pos..eol + 2]);
            *pos = eol + 2;
            true
        }
        b'$' => {
            let Some(len) = std::str::from_utf8(body)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
            else {
                return false;
            };
            if len < 0 {
                out.extend_from_slice(b"_\r\n");
                *pos = eol + 2;
                return true;
            }
            let n = len as usize;
            let data_start = eol + 2;
            let data_end = data_start + n;
            if data_end + 2 > buf.len() || &buf[data_end..data_end + 2] != b"\r\n" {
                return false;
            }
            let payload = &buf[data_start..data_end];
            if hint == TopHint::Double {
                if let Ok(text) = std::str::from_utf8(payload) {
                    if text.parse::<f64>().is_ok()
                        || text.eq_ignore_ascii_case("inf")
                        || text.eq_ignore_ascii_case("-inf")
                        || text.eq_ignore_ascii_case("nan")
                    {
                        out.push(b',');
                        out.extend_from_slice(payload);
                        out.extend_from_slice(b"\r\n");
                        *pos = data_end + 2;
                        return true;
                    }
                }
            }
            out.extend_from_slice(&buf[*pos..data_end + 2]);
            *pos = data_end + 2;
            true
        }
        b'*' => {
            let Some(count) = std::str::from_utf8(body)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
            else {
                return false;
            };
            *pos = eol + 2;
            if count < 0 {
                out.extend_from_slice(b"_\r\n");
                return true;
            }
            let n = count as usize;
            match hint {
                TopHint::Map if n.is_multiple_of(2) => append_map_header(out, n / 2, 3),
                TopHint::Set => append_set_header(out, n, 3),
                _ => append_array(out, n),
            }
            for _ in 0..n {
                if !translate_frame(buf, pos, out, TopHint::Default) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_all_resp3_primitive_and_aggregate_types() {
        let mut b = Vec::new();
        append_null(&mut b, 3);
        append_bool(&mut b, true, 3);
        append_bool(&mut b, false, 3);
        append_double(&mut b, 3.5, 3);
        append_double(&mut b, f64::INFINITY, 3);
        append_double(&mut b, f64::NEG_INFINITY, 3);
        append_double(&mut b, f64::NAN, 3);
        append_push_header(&mut b, 2, 3);
        append_verbatim(&mut b, *b"txt", b"hi", 3);
        assert_eq!(
            b,
            b"_\r\n#t\r\n#f\r\n,3.5\r\n,inf\r\n,-inf\r\n,nan\r\n>2\r\n=6\r\ntxt:hi\r\n"
        );
    }

    #[test]
    fn translates_nulls_maps_sets_doubles_and_binary_bulks() {
        assert_eq!(translate_reply(b"$-1\r\n", "get", None), b"_\r\n");
        assert_eq!(translate_reply(b"*-1\r\n", "exec", None), b"_\r\n");
        assert_eq!(
            translate_reply(b"*2\r\n$1\r\na\r\n$-1\r\n", "mget", None),
            b"*2\r\n$1\r\na\r\n_\r\n"
        );
        assert_eq!(
            translate_reply(
                b"*4\r\n$1\r\nk\r\n$1\r\nv\r\n$2\r\nk2\r\n$2\r\nv2\r\n",
                "hgetall",
                None
            ),
            b"%2\r\n$1\r\nk\r\n$1\r\nv\r\n$2\r\nk2\r\n$2\r\nv2\r\n"
        );
        assert_eq!(
            translate_reply(b"*2\r\n$1\r\na\r\n$1\r\nb\r\n", "smembers", None),
            b"~2\r\n$1\r\na\r\n$1\r\nb\r\n"
        );
        assert_eq!(
            translate_reply(b"$4\r\n12.5\r\n", "zscore", None),
            b",12.5\r\n"
        );
        let bin = b"$6\r\na\r\n\x00b!\r\n";
        assert_eq!(translate_reply(bin, "get", None), bin);
    }

    #[test]
    fn hello_reply_respects_proto_version() {
        let mut r2 = Vec::new();
        append_hello_reply(&mut r2, 2, 7, false, false);
        assert!(r2.starts_with(b"*14\r\n$6\r\nserver\r\n$3\r\nrdb\r\n"));
        let mut r3 = Vec::new();
        append_hello_reply(&mut r3, 3, 7, true, true);
        assert!(r3.starts_with(b"%7\r\n$6\r\nserver\r\n$3\r\nrdb\r\n"));
        assert!(String::from_utf8_lossy(&r3).contains("cluster"));
        assert!(String::from_utf8_lossy(&r3).contains("replica"));
    }
}
