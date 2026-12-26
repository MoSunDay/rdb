//! Record assembly for Fetch: walking a partition's Lite entries from
//! a requested ordinal and re-encoding them as one RecordBatch v2
//! (the inverse of `produce`'s field-pair writer).
//!
//! Header replay: produce-shaped pairs (one "h" JSON pair beside at
//! most a "k" and a "v"/`__null__` slot) decode back to REAL record
//! headers; every other shape keeps the generic JSON envelope in
//! value plus a marker header so clients can detect the fallback
//! (plans/2026-10-06-mq-gap/03, scope one).
//!
//! Byte budget: `budget` bounds the assembled records; the Kafka
//! at-least-one rule applies (a positive budget never yields zero
//! records while data exists). `WALK_CHUNK` entries are decoded per
//! store pass so a huge partition is walked incrementally.

use crate::kafka::produce::parse_headers_json;
use crate::ds::codec;
use crate::kafka::record::RecordHeaders;

pub(crate) type BorrowedKv<'a> = (Option<&'a [u8]>, Option<&'a [u8]>);

pub(super) const ENVELOPE_MARKER: &str = "rdb-envelope";

/// One entry flattened to its Kafka record shape (arrival ms +
/// key/value/headers; header names are raw bytes).
type DecodedFields = (Option<Vec<u8>>, Option<Vec<u8>>, RecordHeaders);

/// Inverse of `produce::record_fields`: entry pairs back to a Kafka
/// record's key/value/headers.
///
/// - 0 pairs -> (None, None, no headers)
/// - 1 pair  -> ("__null__" = null-null tombstone) or value-only
/// - 2 pairs, no "h" pair -> (key, value) / (key, None) via the
///   `__null__` value marker
/// - header-bearing produce shapes -> REAL headers restored from the
///   "h" pair's JSON (see [`restore_headers`])
/// - anything else -> generic envelope: value = JSON
///   `{"fields":[[hex(name),hex(value)]...]}`, key None, plus the
///   [`ENVELOPE_MARKER`] header (names are hex too, so even a
///   non-UTF-8 field name round-trips byte-exact; a plain Kafka
///   client never produces exotic shapes).
pub(crate) fn decode_fields_into(fields: Vec<(Vec<u8>, Vec<u8>)>) -> DecodedFields {
    decode_fields(&fields)
}

pub(super) fn decode_fields(fields: &[(Vec<u8>, Vec<u8>)]) -> DecodedFields {
    fn name(p: &(Vec<u8>, Vec<u8>)) -> &[u8] {
        p.0.as_slice()
    }
    match fields {
        [] => (None, None, Vec::new()),
        [only] if name(only) != b"h" => {
            if name(only) == b"__null__" {
                (None, None, Vec::new())
            } else {
                (None, Some(only.1.clone()), Vec::new())
            }
        }
        [a, b] if name(a) != b"h" && name(b) != b"h" => {
            // Positional (the produce writer's 2-pair shapes are
            // [("k",key),("v",value)] and [("k",key),("__null__","")]).
            if name(b) == b"__null__" {
                (Some(a.1.clone()), None, Vec::new())
            } else {
                (Some(a.1.clone()), Some(b.1.clone()), Vec::new())
            }
        }
        // Header-bearing candidate (or exotic storage): try the real
        // header restore first, keep the envelope as the fallback.
        _ => restore_headers(fields).unwrap_or_else(|| envelope_record(fields)),
    }
}

/// Produce-shaped restore: exactly one "h" pair whose bytes parse as
/// the headers JSON, every other pair (at most one each) named "k",
/// "v" or `__null__`. Deliberately a SUPERSET of what
/// `record_fields` writes: the check is order-insensitive and allows
/// an "h" pair with no value slot beside it -- shapes the writer
/// never produces but that still decode losslessly. Hand-written or
/// externally-written entries inside that superset restore as real
/// headers instead of degrading to the envelope; anything else
/// (broken JSON, unknown or duplicated names, more than 3 pairs, "v"
/// beside `__null__`) -> None = exotic fallback.
fn restore_headers(fields: &[(Vec<u8>, Vec<u8>)]) -> Option<DecodedFields> {
    if fields.len() > 3 {
        return None;
    }
    let mut key: Option<Vec<u8>> = None;
    let mut value: Option<Option<Vec<u8>>> = None; // outer None = no slot written
    let mut headers: Option<RecordHeaders> = None; // None = no "h" pair
    for (f, v) in fields {
        match f.as_slice() {
            b"h" if headers.is_none() => headers = Some(parse_headers_json(v)?),
            b"k" if key.is_none() => key = Some(v.clone()),
            b"v" if value.is_none() => value = Some(Some(v.clone())),
            b"__null__" if value.is_none() => value = Some(None),
            _ => return None,
        }
    }
    Some((key, value.unwrap_or(None), headers?))
}

/// Exotic fallback: value = JSON `{"fields":[[hex(name),hex(value)]...]}`
/// -- BOTH sides hex-encoded, so a field name of arbitrary
/// (non-UTF-8) bytes round-trips exactly and distinct names can never
/// collapse onto one lossy string (the previous JSON-escaped
/// `String::from_utf8_lossy` name was irreversible and
/// collision-prone; plans/2026-10-06-mq-gap 03: bytes are never
/// lost). key None, one null-valued [`ENVELOPE_MARKER`] header so a
/// client can tell the fallback from a produce-shaped record. There
/// is no compatibility surface to honor: the envelope is synthesized
/// per fetch response and never persisted, so no old-format envelope
/// can be encountered once this code runs.
fn envelope_record(fields: &[(Vec<u8>, Vec<u8>)]) -> DecodedFields {
    let mut json = String::from("{\"fields\":[");
    for (i, (f, v)) in fields.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!("[\"{}\",\"{}\"]", hex::encode(f), hex::encode(v)));
    }
    json.push_str("]}");
    (
        None,
        Some(json.into_bytes()),
        vec![(ENVELOPE_MARKER.as_bytes().to_vec(), None)],
    )
}

/// Zero-allocation fast decoder for standard headerless Kafka Lite entries
/// (`[("k", k), ("v"|"__null__", v)]` or `[("v"|"__null__", v)]`).
#[inline]
pub(crate) fn decode_borrowed_fast(raw: &[u8]) -> Option<BorrowedKv<'_>> {
    let (_, body) = codec::decode_envelope(raw);
    let n = u32::from_be_bytes(body.get(0..4)?.try_into().ok()?) as usize;
    if n == 0 || n > 2 {
        return None;
    }
    let mut i = 4usize;
    let mut take = |len: usize| -> Option<&[u8]> {
        let s = body.get(i..i + len)?;
        i += len;
        Some(s)
    };
    let f0_len = u32::from_be_bytes(take(4)?.try_into().ok()?) as usize;
    let f0 = take(f0_len)?;
    let v0_len = u32::from_be_bytes(take(4)?.try_into().ok()?) as usize;
    let v0 = take(v0_len)?;
    if n == 1 {
        return match f0 {
            b"v" => Some((None, Some(v0))),
            b"__null__" => Some((None, None)),
            _ => None,
        };
    }
    let f1_len = u32::from_be_bytes(take(4)?.try_into().ok()?) as usize;
    let f1 = take(f1_len)?;
    let v1_len = u32::from_be_bytes(take(4)?.try_into().ok()?) as usize;
    let v1 = take(v1_len)?;
    if f0 == b"k" {
        match f1 {
            b"v" => Some((Some(v0), Some(v1))),
            b"__null__" => Some((Some(v0), None)),
            _ => None,
        }
    } else {
        None
    }
}
