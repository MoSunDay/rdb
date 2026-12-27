//! S3-compatible object storage front for rdb.
//!
//! A local-filesystem object store exposed over a hand-rolled HTTP/1.1
//! server (the `es/http.rs` / `rocksmq` school; no hyper, no new
//! crates). The layout maps the StarRocks tablet -> object-storage
//! hierarchy onto plain directories:
//!
//! ```text
//! StarRocks: warehouse/db/table/partition/tablet/schema_hash/rowset/segment
//! rdb:       <bucket>/rocksdb/<node bind>/ckpt_<unix_ms>/<sst files>
//! ```
//!
//! Buckets are directories under the store root, object keys are
//! slash-separated relative paths, and every object carries a sibling
//! `<obj>.s3meta.json` sidecar (etag/content-type). Real files land on
//! the local FS; the S3 REST surface (ListBuckets/ListObjectsV2/GET/
//! PUT/DELETE/HEAD, ranged GET) is what `checkpoint.rs` publishes
//! RocksDB checkpoints into and what aws cli / curl can read back.
//!
//! Layout of this module:
//! - `object`: the FS-backed object store (pure std::fs, testable);
//! - `xml`: S3 XML response rendering;
//! - `http`: the HTTP/1.1 transport + routing;
//! - `checkpoint`: the periodic RocksDB checkpoint publisher.

pub(crate) mod blob_pack;
pub(crate) mod blob_pack_gc;
mod blob_pack_index;
pub(crate) mod blob_pack_stream;
#[cfg(test)]
mod blob_pack_tests;
pub mod checkpoint;
pub mod cluster_backend;
mod fast_md5;
pub(crate) mod cluster_multipart;
pub(crate) mod cluster_ops_ext;
#[cfg(test)]
mod cluster_parity_tests;
#[cfg(test)]
mod cluster_perf_tests;
#[cfg(test)]
mod cluster_tests;
pub mod http;
pub mod http_chunked;
pub(crate) mod stream_io;
pub mod meta_cache;
pub mod multipart;
pub mod multipart_store;
pub(crate) mod multipart_stream;
pub(crate) mod prefix_index;
pub mod multipart_xml;
pub mod object;
pub(crate) mod ops_ext;
pub mod router;
pub(crate) mod cluster_read;
pub mod xml;

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// (year, month, day) from days since 1970-01-01 -- Howard Hinnant's
/// `civil_from_days`, valid for the whole proleptic Gregorian range.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// `2026-09-22T12:34:56.789Z` -- the S3 LastModified shape
/// (millisecond precision, always UTC).
pub(crate) fn iso8601_millis(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1_000);
    let ms = unix_ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z",
        sod / 3_600,
        (sod % 3_600) / 60,
        sod % 60
    )
}

/// `Tue, 22 Sep 2026 12:34:56 GMT` -- the RFC 7231 HTTP-date used for
/// the `Date` and `Last-Modified` headers.
pub(crate) fn http_date(unix_secs: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = unix_secs.div_euclid(86_400);
    let sod = unix_secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    // 1970-01-01 was a Thursday (index 4 with Sunday = 0).
    let dow = (days + 4).rem_euclid(7) as usize;
    format!(
        "{}, {:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[dow],
        d,
        MONTHS[(mo - 1) as usize],
        sod / 3_600,
        (sod % 3_600) / 60,
        sod % 60
    )
}

/// Wall-clock milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `s3-<16 hex>` request id: md5 of (now, counter) -- unique within a
/// process and across restarts without pulling a uuid crate in.
/// 1-second cached RFC-7231 HTTP Date for response headers (zero calendar math on hot path).
pub(crate) fn http_date_cached(secs: i64) -> String {
    static LAST_SEC: AtomicI64 = AtomicI64::new(i64::MIN);
    static CACHED: OnceLock<RwLock<(i64, String)>> = OnceLock::new();
    let lock = CACHED.get_or_init(|| RwLock::new((i64::MIN, String::new())));
    if LAST_SEC.load(Ordering::Acquire) == secs {
        if let Ok(g) = lock.read() {
            if g.0 == secs {
                return g.1.clone();
            }
        }
    }
    let formatted = http_date(secs);
    if let Ok(mut g) = lock.write() {
        g.0 = secs;
        g.1 = formatted.clone();
        LAST_SEC.store(secs, Ordering::Release);
    }
    formatted
}

pub(crate) fn request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut z = COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    format!("s3-{:016x}", z ^ (z >> 31))
}

/// Outcome of parsing one `Range` request header.
pub(crate) enum Range {
    /// Malformed / multi-range / non-bytes spec: serve the full object.
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

/// Single-span `bytes=first[-last]` / `bytes=-suffix` parsing (the
/// only range grammar this front implements): `last` saturates to
/// the object end, a start at/past the size is `Unsatisfiable`,
/// anything unparsable, multi-span or inverted degrades to `Full`.
pub(crate) fn parse_range(spec: &str, size: u64) -> Range {
    let Some(rest) = spec.trim().strip_prefix("bytes=") else {
        return Range::Full;
    };
    if rest.contains(',') {
        return Range::Full; // multi-range is outside the subset
    }
    let Some((first, last)) = rest.split_once('-') else {
        return Range::Full;
    };
    if first.is_empty() {
        // suffix form: the final N bytes
        return match last.parse::<u64>() {
            Ok(n) if n > 0 && size > 0 => Range::Part(size - n.min(size), size - 1),
            _ => Range::Unsatisfiable,
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return Range::Full;
    };
    if start >= size {
        return Range::Unsatisfiable;
    }
    let end = match last.parse::<u64>() {
        Ok(l) if !last.is_empty() => l.min(size - 1),
        _ if last.is_empty() => size - 1,
        _ => return Range::Full,
    };
    if start > end {
        return Range::Full; // inverted span: ignore, like a malformed spec
    }
    Range::Part(start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_from_days_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(20_618), (2026, 6, 14)); // leap-year span
    }

    #[test]
    fn date_rendering_anchors() {
        assert_eq!(iso8601_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso8601_millis(1_789_450_496_789),
            "2026-09-15T05:34:56.789Z"
        );
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_789_450_496), "Tue, 15 Sep 2026 05:34:56 GMT");
    }

    #[test]
    fn range_header_single_span() {
        assert!(matches!(parse_range("bytes=0-2", 10), Range::Part(0, 2)));
        assert!(matches!(parse_range("bytes=5-", 10), Range::Part(5, 9)));
        assert!(matches!(parse_range("bytes=5-99", 10), Range::Part(5, 9))); // saturate
        assert!(matches!(parse_range("bytes=-3", 10), Range::Part(7, 9)));
        assert!(matches!(parse_range("bytes=-99", 10), Range::Part(0, 9)));
        assert!(matches!(parse_range("bytes=10-", 10), Range::Unsatisfiable));
        assert!(matches!(parse_range("bytes=0-", 0), Range::Unsatisfiable));
        for spec in [
            "bytes=0-1,3-4",
            "items=0-2",
            "bytes=x-2",
            "bytes=5-2",
            "bytes",
        ] {
            assert!(matches!(parse_range(spec, 10), Range::Full), "{spec}");
        }
    }
}
