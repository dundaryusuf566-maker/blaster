//! Same workload as `blaster bench`, persisted to Relate.
//!
//!   cargo run -p blaster-relate --release --example relate_bench -- [--files 2000] [--funcs 20] [--edits 500]
//!
//! Runs twice: in-memory Relate and a durable single-file store (`*.rl`).

use blaster_core::demo::{edit_sequence, synthetic_fragment};
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{Lang, NodeId, NodeKind};
use blaster_core::store::GraphStore;
use blaster_relate::RelateStore;
use std::time::Instant;

fn flag(args: &[String], name: &str, default: usize) -> usize {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let files = flag(&args, "--files", 2000);
    let funcs = flag(&args, "--funcs", 20);
    let edits = flag(&args, "--edits", 500);

    let file_store = std::env::temp_dir().join(format!("blaster-bench-{}.rl", std::process::id()));
    let _ = std::fs::remove_file(&file_store);
    for (label, uri) in [("relate :memory:", ":memory:".to_string()), ("relate single-file (.rl)", file_store.to_string_lossy().to_string())] {
        println!("== {label}");
        let mut g = RelateStore::open(&uri).expect("open");

        let t0 = Instant::now();
        g.replace_files((0..files).map(|fi| synthetic_fragment(fi, files, funcs, 0)).collect()).expect("bulk index");
        let initial = t0.elapsed();
        println!(
            "initial index (1 tx): {files} files, {} nodes, {} edges, {} pending in {:?} ({:.1} µs/file)",
            g.node_count(),
            g.edge_count(),
            g.pending_count(),
            initial,
            initial.as_secs_f64() * 1e6 / files as f64
        );

        let mut lat = Vec::with_capacity(edits);
        let mut db_lat = Vec::with_capacity(edits);
        let mut ops = 0;
        for (k, fi) in edit_sequence(files, edits).into_iter().enumerate() {
            let t = Instant::now();
            g.replace_file(synthetic_fragment(fi, files, funcs, k as u64 + 1));
            lat.push(t.elapsed().as_secs_f64() * 1e6);
            let w = g.last_write();
            db_lat.push(w.micros as f64);
            ops += w.delta_ops;
        }
        let pct = |v: &mut Vec<f64>, p: f64| {
            v.sort_by(f64::total_cmp);
            v[((v.len() as f64 - 1.0) * p).round() as usize]
        };
        println!(
            "re-index 1 file ({edits} edits): p50 {:.0} µs, p95 {:.0} µs, p99 {:.0} µs | of which Relate tx p50 {:.0} µs, p95 {:.0} µs | {:.1} graph ops/edit",
            pct(&mut lat, 0.5),
            pct(&mut lat, 0.95),
            pct(&mut lat, 0.99),
            pct(&mut db_lat, 0.5),
            pct(&mut db_lat, 0.95),
            ops as f64 / edits as f64
        );

        let seed = NodeId::code(NodeKind::Function, Lang::Go, "svc", "pkg0.F0");
        let t = Instant::now();
        let r = blast_radius(&g, &[seed], &ImpactPolicy { max_depth: 6, ..Default::default() });
        println!("blast radius from pkg0.F0 (depth ≤ 6, reads via Cypher): {} hits in {:?}\n", r.hits.len(), t.elapsed());
    }
    let _ = std::fs::remove_file(&file_store);
}
