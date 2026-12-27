//! Wave execution handlers for [`super::meta_coalesce::MetaWriteCoalescer`] (`24-2`/`29-1`).

use std::collections::HashMap;

use crate::storage_port;
use crate::storage_port::types::{batch_delete, batch_put, new_batch, PortWriteBatch};

use super::meta_coalesce::{cas_stripe_index, MetaWriteOp, MetaWriteOutcome};
use super::meta_plane::{alloc_version_id, apply_chunk_ref_deltas_map, now_ms, ExtentMetaPlane};
use super::meta_schema::{
    decode_object_manifest, encode_object_manifest, extent_ledger_key, gc_queue_key, mp_part_key,
    mp_session_key, object_key, snapshot_key, EcStripeRef, ExtentMeta, ObjectManifest,
    INLINE_MAX_BYTES, META_CF,
};
use super::types::{ExtentError, ExtentId, ExtentResult, ExtentState};

pub(crate) fn validate_meta_op(op: &MetaWriteOp) -> ExtentResult<()> {
    if let MetaWriteOp::PutObjectCas { manifest, .. } = op {
        if let Some(ref inline) = manifest.inline_data {
            if inline.len() > INLINE_MAX_BYTES {
                return Err(ExtentError::InvalidArg(format!(
                    "inline object {} bytes exceeds {} KiB cap", inline.len(), INLINE_MAX_BYTES / 1024
                )));
            }
            if !manifest.chunks.is_empty() {
                return Err(ExtentError::InvalidArg("inline object must not carry chunks".into()));
            }
        }
    }
    Ok(())
}

fn add_chunk_deltas(map: &mut HashMap<ExtentId, (i64, u64, u64)>, chunks: &[super::meta_schema::ChunkRef], add: bool) {
    for c in chunks {
        let e = map.entry(c.extent_id).or_insert((0, 0, 0));
        if add { e.0 += 1; e.1 += u64::from(c.len); } else { e.0 -= 1; e.2 += u64::from(c.len); }
    }
}

fn load_with_overlay(
    mp: &ExtentMetaPlane,
    overlay: &HashMap<Vec<u8>, Option<ObjectManifest>>,
    ok_key: &[u8],
    skip_inline_decode: bool,
) -> ExtentResult<Option<ObjectManifest>> {
    if let Some(hit) = overlay.get(ok_key) { return Ok(hit.clone()); }
    match storage_port::kv_get(&mp.port, META_CF, ok_key).map_err(|e| ExtentError::Io(e.to_string()))? {
        // OMN1 inline objects are guaranteed to carry 0 chunks; unconditional PUTs need no decode!
        Some(raw) if skip_inline_decode && raw.len() >= 8 && &raw[0..4] == b"OMN1" => Ok(None),
        Some(raw) => Ok(Some(decode_object_manifest(&raw)?)),
        None => Ok(None),
    }
}

pub(crate) fn execute_meta_wave(mp: &ExtentMetaPlane, ops: Vec<MetaWriteOp>) -> Vec<ExtentResult<MetaWriteOutcome>> {
    let mut wb: PortWriteBatch = new_batch();
    let mut overlay: HashMap<Vec<u8>, Option<ObjectManifest>> = HashMap::with_capacity(ops.len());
    let mut deltas: HashMap<ExtentId, (i64, u64, u64)> = HashMap::new();
    let mut ec_attaches: Vec<(usize, ExtentId, u64, EcStripeRef)> = Vec::new();
    let mut out: Vec<ExtentResult<MetaWriteOutcome>> = Vec::with_capacity(ops.len());

    for op in ops {
        match op {
            MetaWriteOp::PutObjectCas { bucket, mut manifest, expected_version_id } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &manifest.key);
                let ok_key = object_key(&bucket, &manifest.key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, expected_version_id.is_none()) { Ok(p) => p, Err(e) => { out.push(Err(e)); continue; } };
                if let Some(exp) = expected_version_id {
                    let cur_v = prev.as_ref().map_or(0, |m| m.version_id);
                    if cur_v != exp {
                        out.push(Err(ExtentError::InvalidArg(format!("cas version conflict: expected={exp} actual={cur_v}"))));
                        continue;
                    }
                }
                let ver = alloc_version_id(mp);
                manifest.version_id = ver;
                if manifest.last_modified_ms == 0 { manifest.last_modified_ms = now_ms(); }
                let enc = match encode_object_manifest(&manifest) { Ok(b) => b, Err(e) => { out.push(Err(e)); continue; } };
                add_chunk_deltas(&mut deltas, &manifest.chunks, true);
                if let Some(ref old) = prev { add_chunk_deltas(&mut deltas, &old.chunks, false); }
                batch_put(&mut wb, META_CF, ok_key.clone(), enc);
                overlay.insert(ok_key, Some(manifest));
                out.push(Ok(MetaWriteOutcome::PutVersion(ver)));
            }
            MetaWriteOp::CommitSnapshot { sealed_em, snap, old_obsolete, gc_entries } => {
                let mut enc_err = None;
                let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(2 + old_obsolete.len() + gc_entries.len());
                match serde_json::to_vec(&sealed_em) {
                    Ok(v) => rows.push((extent_ledger_key(sealed_em.extent_id), v)),
                    Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                }
                if enc_err.is_none() {
                    match serde_json::to_vec(&snap) {
                        Ok(v) => rows.push((snapshot_key(&snap.namespace, &snap.name), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                for em in old_obsolete {
                    if enc_err.is_some() { break; }
                    match serde_json::to_vec(&em) {
                        Ok(v) => rows.push((extent_ledger_key(em.extent_id), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                for gc in gc_entries {
                    if enc_err.is_some() { break; }
                    match serde_json::to_vec(&gc) {
                        Ok(v) => rows.push((gc_queue_key(gc.extent_id), v)),
                        Err(e) => enc_err = Some(ExtentError::Protocol(format!("meta encode: {e}"))),
                    }
                }
                if let Some(e) = enc_err {
                    out.push(Err(e));
                    continue;
                }
                for (k, v) in rows {
                    batch_put(&mut wb, META_CF, k, v);
                }
                out.push(Ok(MetaWriteOutcome::Unit));
            }
            MetaWriteOp::CopyObjectAtomic(req) => {
                let s1 = cas_stripe_index(&req.src_bucket, &req.src_key);
                let s2 = cas_stripe_index(&req.dst_bucket, &req.dst_key);
                let (_g1, _g2) = if s1 == s2 {
                    (mp.coalescer.lock_stripe_idx(s1), None)
                } else if s1 < s2 {
                    (mp.coalescer.lock_stripe_idx(s1), Some(mp.coalescer.lock_stripe_idx(s2)))
                } else {
                    (mp.coalescer.lock_stripe_idx(s2), Some(mp.coalescer.lock_stripe_idx(s1)))
                };
                let src_ok = object_key(&req.src_bucket, &req.src_key);
                let src = match load_with_overlay(mp, &overlay, &src_ok, false) {
                    Ok(Some(m)) => m,
                    Ok(None) => { out.push(Err(ExtentError::NotFound(0))); continue; }
                    Err(e) => { out.push(Err(e)); continue; }
                };
                if let Some(ref im) = req.src_if_match {
                    if !crate::s3::router::etag_matches(im, &src.etag) {
                        out.push(Err(ExtentError::InvalidArg("precondition_failed: copy source If-Match failed".into())));
                        continue;
                    }
                }
                if let Some(ref inm) = req.src_if_none_match {
                    if crate::s3::router::etag_matches(inm, &src.etag) {
                        out.push(Err(ExtentError::InvalidArg("precondition_failed: copy source If-None-Match failed".into())));
                        continue;
                    }
                }
                let dst_ok = object_key(&req.dst_bucket, &req.dst_key);
                let dst_prev = match load_with_overlay(mp, &overlay, &dst_ok, false) {
                    Ok(p) => p,
                    Err(e) => { out.push(Err(e)); continue; }
                };
                if let Some(ref im) = req.dst_if_match {
                    let ok = dst_prev.as_ref().is_some_and(|m| crate::s3::router::etag_matches(im, &m.etag));
                    if !ok {
                        out.push(Err(ExtentError::InvalidArg("precondition_failed: destination If-Match failed".into())));
                        continue;
                    }
                }
                if let Some(ref inm) = req.dst_if_none_match {
                    let hit = dst_prev.as_ref().is_some_and(|m| crate::s3::router::etag_matches(inm, &m.etag));
                    if hit {
                        out.push(Err(ExtentError::InvalidArg("precondition_failed: destination If-None-Match failed".into())));
                        continue;
                    }
                }
                let ver = alloc_version_id(mp);
                let dst_manifest = ObjectManifest {
                    key: req.dst_key.clone(),
                    size: src.size,
                    etag: src.etag.clone(),
                    content_type: req.replace_content_type.unwrap_or(src.content_type),
                    version_id: ver,
                    last_modified_ms: now_ms(),
                    inline_data: src.inline_data,
                    chunks: src.chunks,
                };
                let enc = match encode_object_manifest(&dst_manifest) {
                    Ok(b) => b,
                    Err(e) => { out.push(Err(e)); continue; }
                };
                add_chunk_deltas(&mut deltas, &dst_manifest.chunks, true);
                if let Some(ref old) = dst_prev {
                    add_chunk_deltas(&mut deltas, &old.chunks, false);
                }
                batch_put(&mut wb, META_CF, dst_ok.clone(), enc);
                overlay.insert(dst_ok, Some(dst_manifest.clone()));
                out.push(Ok(MetaWriteOutcome::Copied(Box::new(dst_manifest))));
            }
            MetaWriteOp::CasAttachEcStripe { extent_id, expected_epoch, ec_stripe } => {
                let idx = out.len();
                out.push(Ok(MetaWriteOutcome::Unit));
                ec_attaches.push((idx, extent_id, expected_epoch, ec_stripe));
            }
            MetaWriteOp::DeleteObjectCas { bucket, key, expected_version_id } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &key);
                let ok_key = object_key(&bucket, &key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, false) {
                    Ok(Some(p)) => p,
                    Ok(None) => { out.push(Ok(MetaWriteOutcome::Deleted(false))); continue; }
                    Err(e) => { out.push(Err(e)); continue; }
                };
                if let Some(exp) = expected_version_id {
                    if prev.version_id != exp {
                        out.push(Err(ExtentError::InvalidArg(format!("cas delete version conflict: expected={exp} actual={}", prev.version_id))));
                        continue;
                    }
                }
                add_chunk_deltas(&mut deltas, &prev.chunks, false);
                batch_delete(&mut wb, META_CF, ok_key.clone());
                overlay.insert(ok_key, None);
                out.push(Ok(MetaWriteOutcome::Deleted(true)));
            }
            MetaWriteOp::PutMpPart { bucket, upload_id, part } => {
                let enc = match serde_json::to_vec(&part) {
                    Ok(b) => b,
                    Err(e) => { out.push(Err(ExtentError::Protocol(format!("meta encode: {e}")))); continue; }
                };
                batch_put(&mut wb, META_CF, mp_part_key(&bucket, &upload_id, part.part_number), enc);
                out.push(Ok(MetaWriteOutcome::Unit));
            }
            MetaWriteOp::CompleteMultipart { bucket, upload_id, mut manifest, part_numbers } => {
                let _s = mp.coalescer.lock_stripe(&bucket, &manifest.key);
                let ok_key = object_key(&bucket, &manifest.key);
                let prev = match load_with_overlay(mp, &overlay, &ok_key, true) { Ok(p) => p, Err(e) => { out.push(Err(e)); continue; } };
                let ver = alloc_version_id(mp);
                manifest.version_id = ver;
                if manifest.last_modified_ms == 0 { manifest.last_modified_ms = now_ms(); }
                let enc = match encode_object_manifest(&manifest) { Ok(b) => b, Err(e) => { out.push(Err(e)); continue; } };
                add_chunk_deltas(&mut deltas, &manifest.chunks, true);
                if let Some(ref old) = prev { add_chunk_deltas(&mut deltas, &old.chunks, false); }
                batch_put(&mut wb, META_CF, ok_key.clone(), enc);
                batch_delete(&mut wb, META_CF, mp_session_key(&bucket, &upload_id));
                for pno in part_numbers { batch_delete(&mut wb, META_CF, mp_part_key(&bucket, &upload_id, pno)); }
                overlay.insert(ok_key, Some(manifest));
                out.push(Ok(MetaWriteOutcome::PutVersion(ver)));
            }
        }
    }
    if wb.ops.is_empty() && deltas.is_empty() && ec_attaches.is_empty() {
        return out;
    }
    let res = (|| -> ExtentResult<()> {
        if !deltas.is_empty() || !ec_attaches.is_empty() {
            let _lg = mp.ledger_mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut updated_extents: HashMap<ExtentId, ExtentMeta> = HashMap::new();
            if !deltas.is_empty() {
                apply_chunk_ref_deltas_map(mp, &mut wb, deltas, &mut updated_extents)?;
            }
            for (out_idx, eid, expected_epoch, ec_stripe) in ec_attaches {
                let ek = extent_ledger_key(eid);
                let cur_opt = if let Some(em) = updated_extents.get(&eid) {
                    Some(em.clone())
                } else {
                    match storage_port::kv_get(&mp.port, META_CF, &ek).map_err(|e| ExtentError::Io(e.to_string()))? {
                        Some(raw) => Some(serde_json::from_slice::<ExtentMeta>(&raw).map_err(|e| ExtentError::Protocol(format!("meta decode: {e}")))?),
                        None => None,
                    }
                };
                let Some(mut cur) = cur_opt else {
                    out[out_idx] = Err(ExtentError::NotFound(eid));
                    continue;
                };
                if cur.state != ExtentState::Sealed {
                    out[out_idx] = Err(ExtentError::InvalidArg(format!(
                        "cas_attach_ec_stripe rejected: extent {eid} state is {:?}, expected Sealed",
                        cur.state
                    )));
                    continue;
                }
                if cur.ec_stripe.is_some() {
                    out[out_idx] = Err(ExtentError::InvalidArg(format!(
                        "cas_attach_ec_stripe rejected: extent {eid} already EC-tiered"
                    )));
                    continue;
                }
                if cur.epoch != expected_epoch {
                    out[out_idx] = Err(ExtentError::StaleEpoch {
                        current_epoch: cur.epoch,
                        req_epoch: expected_epoch,
                    });
                    continue;
                }
                let old_replicas = std::mem::take(&mut cur.replicas);
                cur.ec_stripe = Some(ec_stripe);
                let enc = serde_json::to_vec(&cur).map_err(|e| ExtentError::Protocol(format!("meta encode: {e}")))?;
                batch_put(&mut wb, META_CF, ek, enc);
                updated_extents.insert(eid, cur.clone());
                out[out_idx] = Ok(MetaWriteOutcome::EcAttached(Box::new((cur, old_replicas))));
            }
        }
        if wb.ops.is_empty() {
            return Ok(());
        }
        storage_port::kv_write_batch(&mp.port, wb).map_err(|e| ExtentError::Io(e.to_string()))
    })();
    match res {
        Ok(()) => out,
        Err(e) => { let msg = e.to_string(); out.into_iter().map(|_| Err(ExtentError::Io(msg.clone()))).collect() }
    }
}
