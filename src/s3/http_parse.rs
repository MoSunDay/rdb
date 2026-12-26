//! S3 HTTP/1.1 request-head parser & URL/query decoder (split from `http.rs` in `20-4`).

use super::*;

/// Parsed head section (headers lowercased, content-length pre-parsed:
/// malformed values are request errors, like the Go http server).
pub(super) struct Head {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) content_length: Option<u64>,
}

pub(super) fn parse_head(bytes: &[u8]) -> Result<Head, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| "request head must be ASCII/UTF-8".to_string())?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or("empty request head")?;
    let mut parts = request_line.split(' ');
    let (method, target, version) = (
        parts.next().ok_or("malformed request line")?,
        parts.next().ok_or("malformed request line")?,
        parts.next().ok_or("malformed request line")?,
    );
    if parts.next().is_some()
        || method.is_empty()
        || !target.starts_with('/')
        || !version.starts_with("HTTP/1.")
        || !method
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'_' || b == b'-')
    {
        return Err("malformed request line".to_string());
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or("malformed header line")?;
        if name.is_empty() || name.contains(' ') {
            return Err("malformed header line".to_string());
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut content_length: Option<u64> = None;
    for (n, v) in &headers {
        if n == "content-length" {
            let parsed = v
                .parse::<u64>()
                .map_err(|_| "malformed content-length".to_string())?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err("conflicting content-length".to_string());
                }
            }
            content_length = Some(parsed);
        }
    }
    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        headers,
        content_length,
    })
}

/// Head -> routing request: segment 1 is the RAW bucket, everything
/// after the first `/` percent-decodes as ONE key (`%2F` yields a
/// literal `/` inside the key).
pub(super) fn build_req(head: &Head) -> Result<Req, String> {
    let target = head.target.split('#').next().unwrap_or("");
    let (raw_path, raw_query) = match target.find('?') {
        Some(i) => (&target[..i], &target[i + 1..]),
        None => (target, ""),
    };
    let trimmed = raw_path.strip_prefix('/').unwrap_or(raw_path);
    let (bucket, raw_key) = match trimmed.find('/') {
        None => (trimmed.to_string(), None),
        Some(i) => (
            trimmed[..i].to_string(),
            Some(percent_decode(&trimmed[i + 1..])?),
        ),
    };
    let mut query = Vec::new();
    for part in raw_query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        query.push((decode_query(k), decode_query(v)));
    }
    Ok(Req {
        method: head.method.clone(),
        bucket,
        key: raw_key,
        query,
        headers: head.headers.clone(),
    })
}

/// `%XX` decoding for path segments (`+` stays a literal plus).
fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = bytes
                    .get(i + 1)
                    .copied()
                    .and_then(hex_digit)
                    .ok_or("bad percent-escape")?;
                let lo = bytes
                    .get(i + 2)
                    .copied()
                    .and_then(hex_digit)
                    .ok_or("bad percent-escape")?;
                out.push(hi * 16 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "bad percent-escape".to_string())
}

/// Query-component decoding: `+` = space, `%XX` = byte; malformed
/// escapes pass through verbatim (query keys are advisory here).
fn decode_query(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => match (
                bytes.get(i + 1).and_then(|b| hex_digit(*b)),
                bytes.get(i + 2).and_then(|b| hex_digit(*b)),
            ) {
                (Some(hi), Some(lo)) => {
                    out.push(hi * 16 + lo);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_matches_regardless_of_case() {
        let hdrs = |v: &str| vec![("authorization".to_string(), v.to_string())];
        // mixed-case configured token, client sends it verbatim
        assert!(authorized(&hdrs("Bearer Sec-ABC-123"), "Sec-ABC-123"));
        // scheme is case-insensitive, token itself is case-sensitive
        assert!(authorized(&hdrs("bearer Sec-ABC-123"), "Sec-ABC-123"));
        assert!(authorized(&hdrs("  BEARER Sec-ABC-123  "), "Sec-ABC-123"));
        assert!(!authorized(&hdrs("bearer sec-abc-123"), "Sec-ABC-123"));
        assert!(!authorized(&hdrs("Bearer nope"), "Sec-ABC-123"));
        assert!(!authorized(&[], "Sec-ABC-123"));
        // empty configured token = front is open
        assert!(authorized(&[], ""));
        assert!(authorized(&hdrs("Bearer whatever"), ""));
    }

    #[test]
    fn header_values_with_control_bytes_are_rejected() {
        for bad in ["a\nb", "a\rb", "a\rb\nx", "a\0b", "a\tb", "a\u{7f}b"] {
            assert!(!valid_header_value(bad), "{bad:?}");
        }
        assert!(valid_header_value("text/plain; charset=utf-8"));
        // the wire-side guard never lets a CR/LF reach the raw head
        assert_eq!(
            sanitize_header_value("evil\nX-Injected: 1"),
            "evilX-Injected: 1"
        );
        assert_eq!(sanitize_header_value("clean"), "clean");
    }

    #[test]
    fn head_parsing_carries_content_length() {
        let head = parse_head(b"PUT /b/k HTTP/1.1\r\nHost: x\r\n\r\n").expect("parse");
        assert!(head.content_length.is_none());
        let head = parse_head(b"PUT /b/k HTTP/1.1\r\nContent-Length: 5\r\n\r\n").expect("parse");
        assert_eq!(head.content_length, Some(5));
        assert_eq!(
            head.headers[0],
            ("content-length".to_string(), "5".to_string())
        );
    }
}
