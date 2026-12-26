//! 12-4 Physical Storage Amplification (WA / SA / MVCC GC / Compaction P99.9 time-series /
//! Peak RSS / Cold-Restart 100MB-500MB-2GB curve) + 3 Real App Workloads on rdb::embedded.

mod apps_rdb;

use std::path::Path;
use std::time::Instant;

use bytes::Bytes;
use orkv_core::CF_KV;
use orkv_lsm::{
    batch_delete, batch_put, lsm_compact, lsm_current_seq, lsm_flush, lsm_gc_blobs, lsm_get,
    lsm_write_batch, new_write_batch, open_lsm, LsmOptions,
};
use serde_json::{json, Value};

pub fn pct_stats(lats: &[f64], elapsed_s: f64, ops: usize) -> Value {
    if lats.is_empty() {
        return json!({"ops": ops, "ops_per_s": 0.0, "p50_ms": 0.0, "p95_ms": 0.0, "p99_ms": 0.0, "p999_ms": 0.0, "max_ms": 0.0});
    }
    let mut s = lats.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let at = |p: f64| -> f64 {
        let idx = ((s.len() as f64 - 1.0) * p).round().clamp(0.0, (s.len() - 1) as f64) as usize;
        (s[idx] * 1000.0).round() / 1000.0
    };
    json!({
        "ops": ops,
        "elapsed_s": (elapsed_s * 1000.0).round() / 1000.0,
        "ops_per_s": ((ops as f64 / elapsed_s.max(1e-9)) * 10.0).round() / 10.0,
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "p999_ms": at(0.999),
        "max_ms": (s[s.len() - 1] * 1000.0).round() / 1000.0,
    })
}

fn read_proc_io() -> (u64, u64) {
    let raw = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    let (mut wchar, mut write_bytes) = (0u64, 0u64);
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("wchar:") {
            wchar = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("write_bytes:") {
            write_bytes = v.trim().parse().unwrap_or(0);
        }
    }
    (wchar, write_bytes)
}

fn read_rss_hwm_mib() -> (f64, f64) {
    let raw = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let (mut rss, mut hwm) = (0.0, 0.0);
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = v.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                rss = (kb / 1024.0 * 10.0).round() / 10.0;
            }
        } else if let Some(v) = line.strip_prefix("VmHWM:") {
            if let Some(kb) = v.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                hwm = (kb / 1024.0 * 10.0).round() / 10.0;
            }
        }
    }
    (rss, hwm)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(m) = entry.metadata() {
                total += m.len();
            }
        }
    }
    total
}

fn pseudo_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    for chunk in out.chunks_mut(8) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        let b = x.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    out
}

fn bench_orkv_wa_sa_gc_compaction(root: &Path) -> Value {
    let dir = root.join("orkv_longevity_1m");
    let _ = std::fs::remove_dir_all(&dir);
    let opts = LsmOptions { sync_policy: orkv_core::SyncPolicy::NoSync, ..Default::default() };
    let lsm = open_lsm(&dir, opts).expect("open lsm longevity");

    let (io_w0, io_wb0) = read_proc_io();
    let total_rows = 1_000_000usize;
    let batch_sz = 500usize;
    let val_len = 128usize;
    let key_len = 16usize;
    let mut logical_written_bytes = 0u64;

    // 10 windows x 100k inserts -> capture Compaction P99.9 time-series
    let mut ts_windows = Vec::new();
    let t_ins0 = Instant::now();
    for win in 0..10usize {
        let mut wlats = Vec::with_capacity(100_000 / batch_sz);
        let w_t0 = Instant::now();
        for b in 0..(100_000 / batch_sz) {
            let base = win * 100_000 + b * batch_sz;
            let mut wb = new_write_batch();
            for j in 0..batch_sz {
                let id = base + j;
                let k = format!("row:{id:012}").into_bytes();
                let v = pseudo_payload(id as u64, val_len);
                logical_written_bytes += (k.len() + v.len()) as u64;
                batch_put(&mut wb, CF_KV, k, Bytes::from(v));
            }
            let s0 = Instant::now();
            lsm_write_batch(&lsm, wb).expect("write insert batch");
            wlats.push(s0.elapsed().as_secs_f64() * 1000.0);
        }
        let st = pct_stats(&wlats, w_t0.elapsed().as_secs_f64(), 100_000);
        ts_windows.push(json!({
            "window": format!("ins_{}k", (win + 1) * 100),
            "ops_per_s": st["ops_per_s"],
            "p50_ms": st["p50_ms"],
            "p99_ms": st["p99_ms"],
            "p999_ms": st["p999_ms"],
        }));
    }
    let ins_s = t_ins0.elapsed().as_secs_f64();

    // 50% Update (500,000 rows) + 50% Delete (500,000 rows) churn
    let mut upd_lats = Vec::with_capacity(500_000 / batch_sz);
    let t_upd0 = Instant::now();
    for b in 0..(500_000 / batch_sz) {
        let base = b * batch_sz;
        let mut wb = new_write_batch();
        for j in 0..batch_sz {
            let id = base + j;
            let k = format!("row:{id:012}").into_bytes();
            let v = pseudo_payload((id as u64) + 9_000_000, val_len);
            logical_written_bytes += (k.len() + v.len()) as u64;
            batch_put(&mut wb, CF_KV, k, Bytes::from(v));
        }
        let s0 = Instant::now();
        lsm_write_batch(&lsm, wb).expect("write update batch");
        upd_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let upd_st = pct_stats(&upd_lats, t_upd0.elapsed().as_secs_f64(), 500_000);
    ts_windows.push(json!({
        "window": "churn_50pct_update",
        "ops_per_s": upd_st["ops_per_s"],
        "p50_ms": upd_st["p50_ms"],
        "p99_ms": upd_st["p99_ms"],
        "p999_ms": upd_st["p999_ms"],
    }));

    let mut del_lats = Vec::with_capacity(500_000 / batch_sz);
    let t_del0 = Instant::now();
    for b in 0..(500_000 / batch_sz) {
        let base = 500_000 + b * batch_sz;
        let mut wb = new_write_batch();
        for j in 0..batch_sz {
            let id = base + j;
            let k = format!("row:{id:012}").into_bytes();
            logical_written_bytes += k.len() as u64;
            batch_delete(&mut wb, CF_KV, k);
        }
        let s0 = Instant::now();
        lsm_write_batch(&lsm, wb).expect("write delete batch");
        del_lats.push(s0.elapsed().as_secs_f64() * 1000.0);
    }
    let del_st = pct_stats(&del_lats, t_del0.elapsed().as_secs_f64(), 500_000);
    ts_windows.push(json!({
        "window": "churn_50pct_delete",
        "ops_per_s": del_st["ops_per_s"],
        "p50_ms": del_st["p50_ms"],
        "p99_ms": del_st["p99_ms"],
        "p999_ms": del_st["p999_ms"],
    }));

    let _ = lsm_flush(&lsm);
    let disk_before_gc = dir_size_bytes(&dir);

    // Run MVCC GC + full compaction
    let gc_t0 = Instant::now();
    let seq = lsm_current_seq(&lsm);
    let compacted = lsm_compact(&lsm, seq).unwrap_or(0);
    let gc_blobs = lsm_gc_blobs(&lsm).unwrap_or(0);
    let gc_ms = (gc_t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
    let disk_after_gc = dir_size_bytes(&dir);

    let (io_w1, io_wb1) = read_proc_io();
    let (rss_mib, hwm_mib) = read_rss_hwm_mib();
    drop(lsm);
    let _ = std::fs::remove_dir_all(&dir);

    let live_logical_bytes = 500_000u64 * (key_len + val_len) as u64;
    let phys_wchar = io_w1.saturating_sub(io_w0);
    let phys_wbytes = io_wb1.saturating_sub(io_wb0);
    let wa_wchar = ((phys_wchar as f64 / logical_written_bytes as f64) * 100.0).round() / 100.0;
    let wa_disk = ((phys_wbytes as f64 / logical_written_bytes as f64) * 100.0).round() / 100.0;
    let sa_before = ((disk_before_gc as f64 / live_logical_bytes as f64) * 100.0).round() / 100.0;
    let sa_after = ((disk_after_gc as f64 / live_logical_bytes as f64) * 100.0).round() / 100.0;
    let gc_reclaim_pct = if disk_before_gc > 0 {
        (((disk_before_gc as f64 - disk_after_gc as f64) / disk_before_gc as f64) * 10000.0).round() / 100.0
    } else {
        0.0
    };

    json!({
        "rows_inserted": total_rows,
        "rows_updated": 500_000,
        "rows_deleted": 500_000,
        "live_rows_final": 500_000,
        "insert_rows_per_s": ((total_rows as f64 / ins_s) * 10.0).round() / 10.0,
        "logical_written_bytes": logical_written_bytes,
        "live_logical_bytes": live_logical_bytes,
        "proc_io_wchar_bytes": phys_wchar,
        "proc_io_write_bytes": phys_wbytes,
        "write_amplification_wchar": wa_wchar,
        "write_amplification_disk": wa_disk,
        "disk_bytes_before_gc": disk_before_gc,
        "disk_bytes_after_gc": disk_after_gc,
        "space_amplification_before_gc": sa_before,
        "space_amplification_after_gc": sa_after,
        "mvcc_gc_reclaim_pct": gc_reclaim_pct,
        "gc_compact_ms": gc_ms,
        "compacted_units": compacted,
        "gc_blobs": gc_blobs,
        "rss_mib": rss_mib,
        "peak_rss_hwm_mib": hwm_mib,
        "compaction_p999_timeseries": ts_windows,
    })
}

fn bench_cold_restart_curve(root: &Path) -> Value {
    let mut tiers = serde_json::Map::new();
    // 100 MiB, 500 MiB, 2,048 MiB (2 GiB) real disk datasets — each deleted immediately after measuring!
    for &(label, target_mb) in &[("100MB", 100usize), ("500MB", 500usize), ("2GB", 2048usize)] {
        let dir = root.join(format!("orkv_cold_{label}"));
        let _ = std::fs::remove_dir_all(&dir);
        let row_bytes = 4096usize;
        let rows = (target_mb * 1024 * 1024) / row_bytes;
        let batch_sz = 256usize;
        let t_load = Instant::now();
        {
            let opts = LsmOptions { sync_policy: orkv_core::SyncPolicy::NoSync, ..Default::default() };
            let lsm = open_lsm(&dir, opts).expect("open lsm cold");
            let mut i = 0usize;
            while i < rows {
                let end = (i + batch_sz).min(rows);
                let mut wb = new_write_batch();
                for id in i..end {
                    let k = format!("c:{id:010}").into_bytes();
                    let v = pseudo_payload(id as u64, row_bytes - k.len());
                    batch_put(&mut wb, CF_KV, k, Bytes::from(v));
                }
                lsm_write_batch(&lsm, wb).expect("cold load batch");
                i = end;
            }
            let _ = lsm_flush(&lsm);
        } // Drop cleanly to close all file handles
        let load_s = (t_load.elapsed().as_secs_f64() * 100.0).round() / 100.0;
        let disk_bytes = dir_size_bytes(&dir);

        // Measure exact cold open + first verified point read!
        let t_open = Instant::now();
        let lsm2 = open_lsm(&dir, LsmOptions::default()).expect("cold reopen");
        let open_ms = (t_open.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        let t_rd = Instant::now();
        let probe_key = format!("c:{:010}", rows / 2);
        let got = lsm_get(&lsm2, CF_KV, probe_key.as_bytes()).expect("cold get");
        assert!(got.is_some());
        let first_read_ms = (t_rd.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        let (rss_mib, hwm_mib) = read_rss_hwm_mib();
        drop(lsm2);
        // Immediately release disk space!
        let _ = std::fs::remove_dir_all(&dir);

        let logical = (rows * row_bytes) as u64;
        tiers.insert(
            label.to_string(),
            json!({
                "target_mib": target_mb,
                "rows": rows,
                "load_s": load_s,
                "disk_bytes": disk_bytes,
                "space_amplification": ((disk_bytes as f64 / logical as f64) * 100.0).round() / 100.0,
                "cold_open_ms": open_ms,
                "first_read_ms": first_read_ms,
                "rss_mib": rss_mib,
                "peak_rss_hwm_mib": hwm_mib,
            }),
        );
    }
    Value::Object(tiers)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let apps_only = args.iter().any(|a| a == "--apps-only");
    let out_path = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| "/tmp/12-4-rust.json".to_string());
    let root = std::env::temp_dir().join(format!("rdb-deep-12-4-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");

    let (longevity, cold_curve) = if apps_only {
        (json!({"skipped": true}), json!({"skipped": true}))
    } else {
        eprintln!("[12-4 rs] 1/3: ORkv 1M insert + 50% update + 50% delete WA/SA/GC/Compaction...");
        let l = bench_orkv_wa_sa_gc_compaction(&root);
        eprintln!("[12-4 rs] 2/3: ORkv Cold-Restart curve (100MB / 500MB / 2GB)...");
        let c = bench_cold_restart_curve(&root);
        (l, c)
    };
    eprintln!("[12-4 rs] 3/3: 3 Real App Workloads on rdb::embedded (code-grapher / xianmeng / opencoder)...");
    let apps = apps_rdb::run_all_3_apps_rdb(&root).await;

    let report = json!({
        "orkv_physical_longevity": longevity,
        "orkv_cold_restart_curve": cold_curve,
        "rdb_embedded_3apps": apps,
    });
    std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).expect("write json");
    let _ = std::fs::remove_dir_all(&root);
    eprintln!("[12-4 rs] DONE -> {out_path}");
}
