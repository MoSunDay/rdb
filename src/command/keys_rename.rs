//! Atomic latched key/stream RENAME helpers split from `command::keys_core` (`26-4`).

use super::*;

/// RENAME/RENAMENX outcome.
#[derive(Debug, PartialEq, Eq)]
pub enum RenameOutcome {
    SrcMissing,
    /// RENAMENX and the destination exists.
    DstBlocked,
    Moved,
}

/// Move one key's whole record family (envelope + elements + expire index
/// entry) from `src` to `dst` under both latch keys (locked in byte
/// order), overwriting an existing destination atomically.
pub async fn rename_key(
    shared: &Shared,
    prefix: &[u8],
    src: &[u8],
    dst: &[u8],
    nx: bool,
    now: u64,
) -> Result<RenameOutcome, String> {
    rename_under(shared, prefix, src, dst, nx, now, false).await
}

/// RENAME of one lite stream onto another of the SAME parent (`prefix`
/// is that parent slot, see `setops::rename_slot`). The move is
/// [`rename_key`]'s; on top of it both names' stream flush latches
/// (`lite::stream_latch_key`, the X-* meta latch) are held across the
/// move, so every offset flush round is ordered either before it (its
/// group records travel with the family) or after it (its snapshot no
/// longer holds the old name); once committed, the cached group states
/// are re-keyed to the new name (`Runtime::stream_renamed`).
pub async fn rename_stream(
    shared: &Shared,
    prefix: &[u8],
    src: &[u8],
    dst: &[u8],
    nx: bool,
    now: u64,
) -> Result<RenameOutcome, String> {
    rename_under(shared, prefix, src, dst, nx, now, true).await
}

async fn rename_under(
    shared: &Shared,
    prefix: &[u8],
    src: &[u8],
    dst: &[u8],
    nx: bool,
    now: u64,
    stream: bool,
) -> Result<RenameOutcome, String> {
    if src == dst {
        // Same key: a plain existence check (the two latch locks would
        // otherwise self-deadlock on one latch cell).
        return Ok(
            if resolve_arc(&shared.store, prefix, src, now).is_present() {
                RenameOutcome::Moved
            } else {
                RenameOutcome::SrcMissing
            },
        );
    }
    let (ka, kb) = {
        let ka = latch_key(prefix, src);
        let kb = latch_key(prefix, dst);
        if ka <= kb {
            (ka, kb)
        } else {
            (kb, ka)
        }
    };
    let _ga = latch::lock(&shared.latch, &ka).await;
    let _gb = latch::lock(&shared.latch, &kb).await;
    // Stream rename: the two flush windows too, byte-sorted (user-key
    // latches first, flush latches second -- the X-* verbs and the flush
    // rounds take flush latches only, so no cycle).
    let mut flush = Vec::new();
    if stream {
        let mut keys = vec![
            crate::lite::stream_latch_key_for(shared.conf.keyspace_layout, src),
            crate::lite::stream_latch_key_for(shared.conf.keyspace_layout, dst),
        ];
        keys.sort();
        for k in &keys {
            flush.push(latch::lock(&shared.latch, k).await);
        }
    }
    let src_state = resolve_arc(&shared.store, prefix, src, now);
    if !src_state.is_present() {
        return Ok(RenameOutcome::SrcMissing);
    }
    let dst_state = resolve_arc(&shared.store, prefix, dst, now);
    if nx && dst_state.is_present() {
        return Ok(RenameOutcome::DstBlocked);
    }
    let mut batch = WriteBatch::default();
    delete_batch(&mut batch, Some(&shared.store), prefix, dst, &dst_state);
    match &src_state {
        KeyState::RawString { value } => {
            batch.put(codec::string_key(prefix, dst), value);
            batch.delete(codec::string_key(prefix, src));
        }
        KeyState::Enveloped {
            kind, expire_ms, ..
        } => {
            move_family(
                &mut batch,
                &shared.store,
                prefix,
                *kind,
                src,
                dst,
                *expire_ms,
            )?;
        }
        KeyState::Missing => unreachable!("checked above"),
    }
    crate::resp::write_group_commit::commit_resp_batch(Arc::clone(&shared.store), batch)
        .await
        .map(|_| {
            if stream {
                shared.lite.stream_renamed(src, dst);
            }
            RenameOutcome::Moved
        })
}

/// Copy every record of `src`'s family to `dst` (rewriting the user key
/// in each physical key), delete the src ranges, move the index entry.
/// `Err` = the source scan failed: a partial record set must NEVER be
/// committed, or RENAME would silently drop the unread records.
fn move_family(
    batch: &mut WriteBatch,
    store: &Store,
    prefix: &[u8],
    kind: u8,
    src: &[u8],
    dst: &[u8],
    expire_ms: u64,
) -> Result<(), String> {
    let family = codec::family_of(kind).unwrap_or(codec::STRING_FAMILY);
    // Per-kind ranges (see codec::family_delete_ranges): collect and
    // delete each, so other keys' records never enter the move.
    let ranges = codec::family_delete_ranges(prefix, family, src);
    let mut records: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (lower, upper) in &ranges {
        ops::for_each_from(store, lower, false, &mut |k, v| {
            if k >= upper.as_slice() {
                return false;
            }
            records.push((k.to_vec(), v.to_vec()));
            true
        })?;
    }
    let plen = expire::slot_prefix_len(&ranges[0].0).unwrap_or(prefix.len());
    for (k, v) in records {
        match codec::decode_data_key(&k, plen) {
            Some((kind, _, suffix)) => {
                batch.put(codec::elem_key(prefix, kind, dst, suffix), v);
            }
            None => batch.put(k, v), // unparseable: keep verbatim
        }
    }
    for (lower, upper) in ranges {
        batch.delete_range(lower, upper);
    }
    // Streams own a SECOND window the family span misses: the kafka
    // committed-offset ledger (OFFSET_FAMILY, kind 0x20) rows keyed by
    // the full stream name. Folding them here mirrors the delete side
    // (`expire::family_delete_entries` already folds 0x20 on a stream
    // overwrite) -- skipping it would leave the rows orphaned at the
    // old name. Ledger rows carry no TTL (envelope 0), so the expire
    // index below is untouched by this leg.
    if family == codec::STREAM_FAMILY {
        let src_root = codec::data_key(prefix, codec::KIND_STREAM_OFFSET, src);
        let ledger_ranges = codec::family_delete_ranges(prefix, codec::OFFSET_FAMILY, src);
        for (lower, upper) in &ledger_ranges {
            // Keys in [lower, upper) all start with `lower` (see
            // `family_delete_ranges`'s key-confined ranges), so the
            // remaining bytes are exactly the `"/" ++ group` suffix.
            ops::for_each_from(store, lower, false, &mut |k, v| {
                if k >= upper.as_slice() {
                    return false;
                }
                let suffix = k.get(src_root.len()..).unwrap_or(&[]);
                batch.put(
                    codec::elem_key(prefix, codec::KIND_STREAM_OFFSET, dst, suffix),
                    v,
                );
                true
            })?;
        }
        for (lower, upper) in ledger_ranges {
            batch.delete_range(lower, upper);
        }
        // Streams own a THIRD window the family span misses: staged
        // delay rows (kind 0x1D, WP2). They are keyed due-major
        // (`codec::delay_row_key`: due ++ stream ++ locked id), so the
        // stream name is NOT the data-key body -- the rows are located
        // by walking the 0x1D window and matching the decoded stream,
        // then re-keyed at `dst` verbatim (due and locked id carry
        // over; the due sweep exchanges them at the NEW name). Delay
        // rows carry no TTL, so the expire index below is untouched.
        let (d_lower, d_upper) = codec::delay_window(prefix);
        ops::for_each_from(store, &d_lower, false, &mut |k, v| {
            if k >= d_upper.as_slice() {
                return false; // left the 0x1D window
            }
            if let Some((due, stream, locked)) = codec::decode_delay_row_key(k, prefix.len()) {
                if stream == src {
                    batch.put(codec::delay_row_key(prefix, due, dst, locked), v);
                    batch.delete(k);
                }
            }
            true
        })?;
    }
    let src_root = codec::data_key(prefix, family.0, src);
    let dst_root = codec::data_key(prefix, family.0, dst);
    expire::set_ttl_entries(batch, prefix, dst_root, 0, expire_ms);
    if expire_ms > 0 {
        batch.delete(codec::expire_index_key(prefix, expire_ms, &src_root));
    }
    Ok(())
}
