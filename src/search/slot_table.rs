//! Dense sorted doc-slot & columnar agg table for `IndexHotCache` (`15-3`).
//!
//! Maps every document in a warm index to a dense `u32` slot ordered strictly
//! ascending by `docid`, storing parallel `doclens`, lazy numeric columns
//! (`Vec<f64>`, `NAN` for missing), and lazy dictionary-encoded string columns
//! (`Vec<u32>` codes + `Vec<String>` dictionary).
//!
//! Because posting lists are ALSO sorted ascending by `docid`, `eval_match`
//! merges postings against `docids` in a single linear pass with zero hashing
//! and zero per-doc heap allocations, and `eval_aggs` accumulates `terms` /
//! `avg` / `sum` / `min` / `max` / `stats` via direct `O(1)` array indexing.
//!
//! Single-doc `patch_doc` updates `docids`, `doclens`, and every populated
//! column in place so mixed read/write workloads stay 100% strongly consistent
//! without cold rebuilds.

use std::collections::HashMap;
use std::sync::Arc;

use dashmap::DashMap;
use serde_json::Value;

use crate::es::source::path_get;
use crate::search::index_codec::DocRecord;

pub const MISSING_STR_CODE: u32 = u32::MAX;

/// Dictionary-encoded string/keyword column for O(1) array-indexed `terms` aggs.
#[derive(Clone)]
pub struct StrCol {
    pub dict: Vec<String>,
    pub lookup: HashMap<String, u32>,
    pub codes: Vec<u32>,
}

impl StrCol {
    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.lookup.get(s) {
            return id;
        }
        let id = self.dict.len() as u32;
        self.dict.push(s.to_string());
        self.lookup.insert(s.to_string(), id);
        id
    }
}

/// Dense parallel arrays aligned by sorted `docids`.
pub struct DocSlotTable {
    pub docids: Vec<Vec<u8>>,
    pub doclens: Vec<u64>,
    pub num_cols: DashMap<String, Arc<Vec<f64>>>,
    pub str_cols: DashMap<String, Arc<StrCol>>,
}

impl DocSlotTable {
    /// Build a sorted slot table from `(docid, doclen)` pairs.
    pub fn from_pairs(mut pairs: Vec<(Vec<u8>, u64)>) -> Self {
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let n = pairs.len();
        let mut docids = Vec::with_capacity(n);
        let mut doclens = Vec::with_capacity(n);
        for (id, dl) in pairs {
            docids.push(id);
            doclens.push(dl.max(1));
        }
        Self {
            docids,
            doclens,
            num_cols: DashMap::new(),
            str_cols: DashMap::new(),
        }
    }

    /// Return (or lazily materialize) the numeric column for `field`.
    pub fn get_or_build_num_col<F>(&self, field: &str, mut visit_src: F) -> Arc<Vec<f64>>
    where
        F: FnMut(&[u8], &mut dyn FnMut(&Value)),
    {
        if let Some(hit) = self.num_cols.get(field) {
            return Arc::clone(hit.value());
        }
        let mut col = Vec::with_capacity(self.docids.len());
        for docid in &self.docids {
            let mut val = f64::NAN;
            visit_src(docid, &mut |doc: &Value| {
                if let Some(x) = path_get(doc, field).and_then(Value::as_f64) {
                    if x.is_finite() {
                        val = x;
                    }
                }
            });
            col.push(val);
        }
        let arc = Arc::new(col);
        self.num_cols.insert(field.to_string(), Arc::clone(&arc));
        arc
    }

    /// Return (or lazily materialize) the dictionary-encoded string column for `field`.
    pub fn get_or_build_str_col<F>(&self, field: &str, mut visit_src: F) -> Arc<StrCol>
    where
        F: FnMut(&[u8], &mut dyn FnMut(&Value)),
    {
        if let Some(hit) = self.str_cols.get(field) {
            return Arc::clone(hit.value());
        }
        let mut sc = StrCol {
            dict: Vec::new(),
            lookup: HashMap::new(),
            codes: Vec::with_capacity(self.docids.len()),
        };
        for docid in &self.docids {
            let mut code = MISSING_STR_CODE;
            visit_src(docid, &mut |doc: &Value| {
                if let Some(v) = path_get(doc, field).filter(|v| !v.is_null()) {
                    code = match v {
                        Value::String(s) => sc.intern(s),
                        other => sc.intern(&other.to_string()),
                    };
                }
            });
            sc.codes.push(code);
        }
        let arc = Arc::new(sc);
        self.str_cols.insert(field.to_string(), Arc::clone(&arc));
        arc
    }

    /// Produce a patched copy of `self` reflecting a single-doc upsert or delete.
    pub fn patched(
        &self,
        docid: &[u8],
        new_doc: Option<&DocRecord>,
        new_src: Option<&Value>,
    ) -> Self {
        let mut docids = self.docids.clone();
        let mut doclens = self.doclens.clone();
        let num_cols = DashMap::new();
        let str_cols = DashMap::new();

        match (new_doc, docids.binary_search_by(|d| d.as_slice().cmp(docid))) {
            (Some(rec), Ok(pos)) => {
                doclens[pos] = rec.doclen.max(1);
                for entry in self.num_cols.iter() {
                    let field = entry.key();
                    let mut col = (**entry.value()).clone();
                    col[pos] = extract_num(new_src, field);
                    num_cols.insert(field.clone(), Arc::new(col));
                }
                for entry in self.str_cols.iter() {
                    let field = entry.key();
                    let mut sc = (**entry.value()).clone();
                    sc.codes[pos] = extract_str_code(&mut sc, new_src, field);
                    str_cols.insert(field.clone(), Arc::new(sc));
                }
            }
            (Some(rec), Err(pos)) => {
                docids.insert(pos, docid.to_vec());
                doclens.insert(pos, rec.doclen.max(1));
                for entry in self.num_cols.iter() {
                    let field = entry.key();
                    let mut col = (**entry.value()).clone();
                    col.insert(pos, extract_num(new_src, field));
                    num_cols.insert(field.clone(), Arc::new(col));
                }
                for entry in self.str_cols.iter() {
                    let field = entry.key();
                    let mut sc = (**entry.value()).clone();
                    let code = extract_str_code(&mut sc, new_src, field);
                    sc.codes.insert(pos, code);
                    str_cols.insert(field.clone(), Arc::new(sc));
                }
            }
            (None, Ok(pos)) => {
                docids.remove(pos);
                doclens.remove(pos);
                for entry in self.num_cols.iter() {
                    let field = entry.key();
                    let mut col = (**entry.value()).clone();
                    col.remove(pos);
                    num_cols.insert(field.clone(), Arc::new(col));
                }
                for entry in self.str_cols.iter() {
                    let field = entry.key();
                    let mut sc = (**entry.value()).clone();
                    sc.codes.remove(pos);
                    str_cols.insert(field.clone(), Arc::new(sc));
                }
            }
            (None, Err(_)) => {
                for entry in self.num_cols.iter() {
                    num_cols.insert(entry.key().clone(), Arc::clone(entry.value()));
                }
                for entry in self.str_cols.iter() {
                    str_cols.insert(entry.key().clone(), Arc::clone(entry.value()));
                }
            }
        }

        Self {
            docids,
            doclens,
            num_cols,
            str_cols,
        }
    }

    /// O(N + M) batch merge of sorted, deduplicated `(docid, new_doc, new_src)`
    /// patches into a fresh `DocSlotTable` with a single pass per column (`17-4`).
    pub fn patched_batch(
        &self,
        patches: &[(&[u8], Option<&DocRecord>, Option<&Value>)],
    ) -> Self {
        if patches.is_empty() {
            return Self {
                docids: self.docids.clone(),
                doclens: self.doclens.clone(),
                num_cols: self.num_cols.clone(),
                str_cols: self.str_cols.clone(),
            };
        }
        enum Op {
            Keep(usize),
            Put(usize),
        }
        let cap = self.docids.len() + patches.len();
        let mut ops = Vec::with_capacity(cap);
        let mut docids = Vec::with_capacity(cap);
        let mut doclens = Vec::with_capacity(cap);
        let (mut i, mut j) = (0usize, 0usize);
        while i < self.docids.len() && j < patches.len() {
            let (pid, prec, _) = patches[j];
            match self.docids[i].as_slice().cmp(pid) {
                std::cmp::Ordering::Less => {
                    ops.push(Op::Keep(i));
                    docids.push(self.docids[i].clone());
                    doclens.push(self.doclens[i]);
                    i += 1;
                }
                std::cmp::Ordering::Equal => {
                    if let Some(rec) = prec {
                        ops.push(Op::Put(j));
                        docids.push(self.docids[i].clone());
                        doclens.push(rec.doclen.max(1));
                    }
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Greater => {
                    if let Some(rec) = prec {
                        ops.push(Op::Put(j));
                        docids.push(pid.to_vec());
                        doclens.push(rec.doclen.max(1));
                    }
                    j += 1;
                }
            }
        }
        while i < self.docids.len() {
            ops.push(Op::Keep(i));
            docids.push(self.docids[i].clone());
            doclens.push(self.doclens[i]);
            i += 1;
        }
        while j < patches.len() {
            let (pid, prec, _) = patches[j];
            if let Some(rec) = prec {
                ops.push(Op::Put(j));
                docids.push(pid.to_vec());
                doclens.push(rec.doclen.max(1));
            }
            j += 1;
        }
        let num_cols = DashMap::new();
        for entry in self.num_cols.iter() {
            let field = entry.key();
            let old = entry.value();
            let mut col = Vec::with_capacity(ops.len());
            for op in &ops {
                match *op {
                    Op::Keep(idx) => col.push(old[idx]),
                    Op::Put(pidx) => col.push(extract_num(patches[pidx].2, field)),
                }
            }
            num_cols.insert(field.clone(), Arc::new(col));
        }
        let str_cols = DashMap::new();
        for entry in self.str_cols.iter() {
            let field = entry.key();
            let old = entry.value();
            let mut sc = StrCol {
                dict: old.dict.clone(),
                lookup: old.lookup.clone(),
                codes: Vec::with_capacity(ops.len()),
            };
            for op in &ops {
                match *op {
                    Op::Keep(idx) => sc.codes.push(old.codes[idx]),
                    Op::Put(pidx) => {
                        let code = extract_str_code(&mut sc, patches[pidx].2, field);
                        sc.codes.push(code);
                    }
                }
            }
            str_cols.insert(field.clone(), Arc::new(sc));
        }
        Self { docids, doclens, num_cols, str_cols }
    }
}

#[inline]
fn extract_num(src: Option<&Value>, field: &str) -> f64 {
    src.and_then(|d| path_get(d, field))
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
        .unwrap_or(f64::NAN)
}

#[inline]
fn extract_str_code(sc: &mut StrCol, src: Option<&Value>, field: &str) -> u32 {
    match src
        .and_then(|d| path_get(d, field))
        .filter(|v| !v.is_null())
    {
        Some(Value::String(s)) => sc.intern(s),
        Some(other) => sc.intern(&other.to_string()),
        None => MISSING_STR_CODE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slot_table_builds_columns_and_patches_insert_update_delete() {
        let tbl = DocSlotTable::from_pairs(vec![(b"d2".to_vec(), 12), (b"d1".to_vec(), 8)]);
        assert_eq!(tbl.docids, vec![b"d1".to_vec(), b"d2".to_vec()]);
        assert_eq!(tbl.doclens, vec![8, 12]);

        let srcs: HashMap<Vec<u8>, Value> = [
            (b"d1".to_vec(), json!({"cat": "a", "score": 10.0})),
            (b"d2".to_vec(), json!({"cat": "b", "score": 20.0})),
        ]
        .into_iter()
        .collect();

        let nc = tbl.get_or_build_num_col("score", |id, cb| cb(&srcs[id]));
        assert_eq!(&*nc, &[10.0, 20.0]);
        let sc = tbl.get_or_build_str_col("cat", |id, cb| cb(&srcs[id]));
        assert_eq!(sc.dict.len(), 2);

        // Insert d15 between d1 and d2
        let rec_new = DocRecord {
            doclen: 15,
            terms: vec![],
            centroid: u64::MAX,
            vector: vec![],
            doc: br#"{"cat":"a","score":30.0}"#.to_vec(),
        };
        let src_new = json!({"cat": "a", "score": 30.0});
        let tbl2 = tbl.patched(b"d15", Some(&rec_new), Some(&src_new));
        assert_eq!(tbl2.docids, vec![b"d1".to_vec(), b"d15".to_vec(), b"d2".to_vec()]);
        assert_eq!(tbl2.num_cols.get("score").unwrap().value().as_slice(), &[10.0, 30.0, 20.0]);

        // Delete d1
        let tbl3 = tbl2.patched(b"d1", None, None);
        assert_eq!(tbl3.docids, vec![b"d15".to_vec(), b"d2".to_vec()]);
        assert_eq!(tbl3.num_cols.get("score").unwrap().value().as_slice(), &[30.0, 20.0]);
    }

    #[test]
    fn slot_table_patched_batch_matches_sequential_patches() {
        let tbl = DocSlotTable::from_pairs(vec![
            (b"d1".to_vec(), 5),
            (b"d3".to_vec(), 10),
            (b"d5".to_vec(), 15),
        ]);
        let srcs: HashMap<Vec<u8>, Value> = [
            (b"d1".to_vec(), json!({"cat": "a", "score": 1.0})),
            (b"d3".to_vec(), json!({"cat": "b", "score": 3.0})),
            (b"d5".to_vec(), json!({"cat": "a", "score": 5.0})),
        ]
        .into_iter()
        .collect();
        let _ = tbl.get_or_build_num_col("score", |id, cb| cb(&srcs[id]));
        let _ = tbl.get_or_build_str_col("cat", |id, cb| cb(&srcs[id]));

        let mk = |dl: u64, cat: &str, sc: f64| {
            let v = json!({"cat": cat, "score": sc});
            let r = DocRecord {
                doclen: dl,
                terms: vec![],
                centroid: u64::MAX,
                vector: vec![],
                doc: serde_json::to_vec(&v).unwrap(),
            };
            (r, v)
        };
        let (r2, v2) = mk(20, "c", 2.0);
        let (r3, v3) = mk(30, "d", 33.0);
        let (r6, v6) = mk(60, "a", 6.0);
        let batch = tbl.patched_batch(&[
            (b"d1".as_slice(), None, None),
            (b"d2".as_slice(), Some(&r2), Some(&v2)),
            (b"d3".as_slice(), Some(&r3), Some(&v3)),
            (b"d6".as_slice(), Some(&r6), Some(&v6)),
        ]);
        let seq = tbl
            .patched(b"d1", None, None)
            .patched(b"d2", Some(&r2), Some(&v2))
            .patched(b"d3", Some(&r3), Some(&v3))
            .patched(b"d6", Some(&r6), Some(&v6));
        assert_eq!(batch.docids, seq.docids);
        assert_eq!(batch.doclens, seq.doclens);
        assert_eq!(
            batch.num_cols.get("score").unwrap().value().as_slice(),
            seq.num_cols.get("score").unwrap().value().as_slice()
        );
    }
}
