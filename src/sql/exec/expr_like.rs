//! SQL LIKE wildcard matching (`%` any run, `_` one char, `\` escape)
//! shared by the expression executor's `Expr::Like` arm and the SHOW
//! metadata surface.
//!
//! Fast path (`T08`): ASCII strings execute directly over `&[u8]` with zero
//! heap allocations (fast substring/prefix/suffix scans for common `%needle%`,
//! `needle%`, `%needle` shapes and O(1)-space two-pointer backtracking for
//! general wildcards/escapes). Non-ASCII UTF-8 falls back to iterative char DP.

/// Case-sensitive SQL LIKE matching (`%`, `_`, `\` escape).
pub(crate) fn like_match(s: &str, pattern: &str) -> bool {
    if s.is_ascii() && pattern.is_ascii() {
        return like_match_ascii(s.as_bytes(), pattern.as_bytes(), false);
    }
    like_match_unicode(s, pattern)
}

/// Case-insensitive SQL LIKE matching used to fuse `LOWER(x) LIKE LOWER(y)`
/// without allocating intermediate lowercased `String`s (`T08`).
pub(crate) fn like_match_ci(s: &str, pattern: &str) -> bool {
    if s.is_ascii() && pattern.is_ascii() {
        return like_match_ascii(s.as_bytes(), pattern.as_bytes(), true);
    }
    let sl = s.to_lowercase();
    let pl = pattern.to_lowercase();
    like_match_unicode(&sl, &pl)
}

#[inline]
fn byte_eq(a: u8, b: u8, ci: bool) -> bool {
    if ci {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

#[inline]
fn slice_eq(a: &[u8], b: &[u8], ci: bool) -> bool {
    if ci {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8], ci: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    if !ci {
        let mut i = 0;
        while i <= limit {
            if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
                return true;
            }
            i += 1;
        }
        return false;
    }
    let f_lo = first.to_ascii_lowercase();
    let f_hi = first.to_ascii_uppercase();
    let mut i = 0;
    while i <= limit {
        let b = haystack[i];
        if (b == f_lo || b == f_hi) && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            return true;
        }
        i += 1;
    }
    false
}

/// Zero-allocation ASCII LIKE matcher supporting `%`, `_`, and `\` escapes.
fn like_match_ascii(s: &[u8], p: &[u8], ci: bool) -> bool {
    // Fast short-circuits for plain literal / prefix / suffix / `%needle%`
    // patterns containing no `_` or `\` and no internal `%`.
    if !p.contains(&b'_') && !p.contains(&b'\\') {
        let lead = p.first() == Some(&b'%');
        let trail = p.len() > 1 && p.last() == Some(&b'%');
        let inner_start = usize::from(lead);
        let inner_end = if trail { p.len() - 1 } else { p.len() };
        if inner_start <= inner_end {
            let mid = &p[inner_start..inner_end];
            if !mid.contains(&b'%') {
                return match (lead, trail) {
                    (false, false) => slice_eq(s, mid, ci),
                    (true, false) => {
                        s.len() >= mid.len() && slice_eq(&s[s.len() - mid.len()..], mid, ci)
                    }
                    (false, true) => s.len() >= mid.len() && slice_eq(&s[..mid.len()], mid, ci),
                    (true, true) => contains_bytes(s, mid, ci),
                };
            }
        }
    }

    // General zero-allocation two-pointer backtracking with `\` escape handling.
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si: usize = 0;

    while si < s.len() {
        if pi < p.len() {
            let pb = p[pi];
            if pb == b'\\' {
                if pi + 1 < p.len() {
                    if byte_eq(s[si], p[pi + 1], ci) {
                        si += 1;
                        pi += 2;
                        continue;
                    }
                } else if s[si] == b'\\' {
                    // Trailing lone `\` matches a literal backslash.
                    si += 1;
                    pi += 1;
                    continue;
                }
            } else if pb == b'%' {
                star_pi = Some(pi);
                star_si = si;
                pi += 1;
                continue;
            } else if pb == b'_' || byte_eq(s[si], pb, ci) {
                si += 1;
                pi += 1;
                continue;
            }
        }
        if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'%' {
        pi += 1;
    }
    pi == p.len()
}

fn like_match_unicode(s: &str, pattern: &str) -> bool {
    let s: Vec<char> = s.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (n, m) = (s.len(), p.len());
    let mut escaped = vec![false; m];
    let mut k = 0;
    while k < m {
        if p[k] == '\\' && k + 1 < m {
            escaped[k + 1] = true;
            k += 2;
        } else {
            k += 1;
        }
    }
    let mut prev = vec![false; m + 1];
    let mut cur = vec![false; m + 1];
    prev[0] = true;
    for j in 1..=m {
        prev[j] = !escaped[j - 1] && p[j - 1] == '%' && prev[j - 1];
    }
    for i in 1..=n {
        cur[0] = false;
        for j in 1..=m {
            let c = p[j - 1];
            cur[j] = if escaped[j - 1] {
                prev[j - 2] && s[i - 1] == c
            } else if c == '%' {
                cur[j - 1] || prev[j]
            } else if c == '_' {
                prev[j - 1]
            } else if c == '\\' && j < m {
                false
            } else {
                prev[j - 1] && s[i - 1] == c
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m]
}

#[cfg(test)]
#[path = "expr_like_tests.rs"]
mod tests;
