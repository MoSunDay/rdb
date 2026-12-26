//! Zero-allocation RESP multibulk slice parser (`21-4`).
//!
//! Borrows argument byte slices directly from the connection's TCP read buffer into an
//! inline 8-slot `ArgSlices<'a>` view (zero heap allocation for any command with `<= 8`
//! arguments such as `GET`, `EXISTS`, `MGET`, `HGET`, `HMGET`, `ZSCORE`, `ZRANGE`,
//! `LRANGE`, `XRANGE`), eliminating per-command `Vec<Vec<u8>>` copies on hot read bursts.

const MAX_ARGS: usize = 1024 * 1024;
const MAX_BULK_LEN: usize = 512 * 1024 * 1024;

/// Inline stack view of up to 8 RESP command arguments borrowing from the TCP read buffer.
pub struct ArgSlices<'a> {
    inline: [&'a [u8]; 8],
    len: usize,
    extra: Vec<&'a [u8]>,
}

impl<'a> ArgSlices<'a> {
    #[inline]
    pub fn new() -> Self {
        Self {
            inline: [b""; 8],
            len: 0,
            extra: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, s: &'a [u8]) {
        if self.len < 8 {
            self.inline[self.len] = s;
        } else {
            self.extra.push(s);
        }
        self.len += 1;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.len {
            None
        } else if i < 8 {
            Some(self.inline[i])
        } else {
            self.extra.get(i - 8).copied()
        }
    }

    #[inline]
    pub fn first(&self) -> Option<&'a [u8]> {
        self.get(0)
    }

    /// Iterate over all argument slices in order (`0..len`).
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        let head = self.len.min(8);
        self.inline[..head].iter().copied().chain(self.extra.iter().copied())
    }
}

impl Default for ArgSlices<'_> {
    fn default() -> Self {
        Self::new()
    }
}

pub enum SliceParseOutcome<'a> {
    /// Complete RESP multibulk array command + bytes consumed.
    Complete(ArgSlices<'a>, usize),
    /// Incomplete frame; wait for more bytes from the socket.
    Incomplete,
    /// Inline command or non-multibulk syntax; fall back to standard `codec::parse_command_into`.
    Fallback,
}

#[inline]
fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    let end = buf.len().saturating_sub(1);
    while i < end {
        if buf[i] == b'\r' && buf[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn parse_usize_ascii(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() || bytes.len() > 12 {
        return None;
    }
    let mut n = 0usize;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
    }
    Some(n)
}

/// Parse one RESP multibulk array (`*N\r\n$L\r\n<data>\r\n...`) directly into borrowed slices.
pub fn parse_slice_command<'a>(buf: &'a [u8]) -> SliceParseOutcome<'a> {
    if buf.is_empty() {
        return SliceParseOutcome::Incomplete;
    }
    if buf[0] != b'*' {
        return SliceParseOutcome::Fallback;
    }
    let Some(line_end) = find_crlf(buf, 1) else {
        return SliceParseOutcome::Incomplete;
    };
    let Some(argc) = parse_usize_ascii(&buf[1..line_end]) else {
        return SliceParseOutcome::Fallback;
    };
    if argc == 0 || argc > MAX_ARGS {
        return SliceParseOutcome::Fallback;
    }
    let mut pos = line_end + 2;
    let mut args = ArgSlices::new();
    if argc > 8 {
        args.extra.reserve(argc - 8);
    }
    for _ in 0..argc {
        if pos >= buf.len() {
            return SliceParseOutcome::Incomplete;
        }
        if buf[pos] != b'$' {
            return SliceParseOutcome::Fallback;
        }
        let Some(bl_end) = find_crlf(buf, pos + 1) else {
            return SliceParseOutcome::Incomplete;
        };
        let Some(blen) = parse_usize_ascii(&buf[pos + 1..bl_end]) else {
            return SliceParseOutcome::Fallback;
        };
        if blen > MAX_BULK_LEN {
            return SliceParseOutcome::Fallback;
        }
        let data_start = bl_end + 2;
        let Some(data_end) = data_start.checked_add(blen) else {
            return SliceParseOutcome::Fallback;
        };
        let Some(frame_end) = data_end.checked_add(2) else {
            return SliceParseOutcome::Fallback;
        };
        if frame_end > buf.len() {
            return SliceParseOutcome::Incomplete;
        }
        if buf[data_end] != b'\r' || buf[data_end + 1] != b'\n' {
            return SliceParseOutcome::Fallback;
        }
        args.push(&buf[data_start..data_end]);
        pos = frame_end;
    }
    SliceParseOutcome::Complete(args, pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multibulk_zero_alloc_and_handles_edges() {
        let raw = b"*3\r\n$4\r\nHGET\r\n$2\r\nh1\r\n$2\r\nf1\r\n*2\r\n$3\r\nGET\r\n$2\r\nk1\r\n";
        let SliceParseOutcome::Complete(a1, n1) = parse_slice_command(raw) else {
            panic!("expected Complete");
        };
        assert_eq!(a1.len(), 3);
        assert_eq!(a1.get(0), Some(&b"HGET"[..]));
        assert_eq!(a1.get(1), Some(&b"h1"[..]));
        assert_eq!(a1.get(2), Some(&b"f1"[..]));
        let SliceParseOutcome::Complete(a2, n2) = parse_slice_command(&raw[n1..]) else {
            panic!("expected Complete 2");
        };
        assert_eq!(n1 + n2, raw.len());
        assert_eq!(a2.get(0), Some(&b"GET"[..]));
        assert!(matches!(parse_slice_command(&raw[..10]), SliceParseOutcome::Incomplete));
        assert!(matches!(parse_slice_command(b"PING\r\n"), SliceParseOutcome::Fallback));
    }
}
