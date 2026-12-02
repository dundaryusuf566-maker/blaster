//! `blaster bench-e2e`: generate a large polyglot repo, index it end to end
//! and measure what a developer and an agent actually experience:
//! initial index, correctness against ground truth at scale, blast-radius
//! query latency and save-to-fresh-answer latency per kind of edit.

use crate::engine::Engine;
use crate::synth::{generate, GroundTruth, SynthConfig};
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{Lang, NodeId, NodeKind};
use blaster_core::store::GraphStore;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const PRECISE: f64 = 0.8;

#[derive(Debug, Default, Clone)]
pub struct Truth {
    pub expectations: usize,
    pub expected_hits: usize,
    pub found_hits: usize,
    pub missing: Vec<String>,
    pub heuristic_expected: usize,
    pub heuristic_ok: usize,
    pub leaks: Vec<String>,
}

impl Truth {
    pub fn recall(&self) -> f64 {
        if self.expected_hits == 0 {
            1.0
        } else {
            self.found_hits as f64 / self.expected_hits as f64
        }
    }
}

/// Check every ground-truth expectation against the engine's answers.
pub fn check_truth<S: GraphStore>(store: &S, truth: &GroundTruth) -> Truth {
    let mut t = Truth::default();
    for ex in &truth.expectations {
        t.expectations += 1;
        let seed = NodeId::code(NodeKind::Field, Lang::Go, &ex.go_service, &ex.go_field);
        if store.node(seed).is_none() {
            t.missing.push(format!("seed {}:{} not indexed", ex.go_service, ex.go_field));
            t.expected_hits += ex.precise.len();
            continue;
        }
        let r = blast_radius(store, &[seed], &ImpactPolicy::default());
        let precise: BTreeSet<(String, String)> =
            r.hits.iter().filter(|h| h.confidence >= PRECISE).map(|h| (h.node.service.clone(), h.node.qualified_name.clone())).collect();
        for p in &ex.precise {
            t.expected_hits += 1;
            if precise.contains(p) {
                t.found_hits += 1;
            } else {
                t.missing.push(format!("{} -> {}:{}", ex.go_field, p.0, p.1));
            }
        }
        for hq in &ex.heuristic {
            t.heuristic_expected += 1;
            if r.hits.iter().any(|h| h.node.service == hq.0 && h.node.qualified_name == hq.1 && h.confidence < PRECISE && h.confidence >= 0.5) {
                t.heuristic_ok += 1;
            }
        }
        let suffix = format!("-d{}", ex.domain);
        for (svc, q) in &precise {
            if !svc.is_empty() && !svc.ends_with(&suffix) {
                t.leaks.push(format!("{}:{} leaked into {svc}:{q}", ex.go_service, ex.go_field));
            }
        }
    }
    t
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[derive(Default)]
struct EditStats {
    total_ms: Vec<f64>,
    writes: Vec<f64>,
    fragments: Vec<f64>,
}

pub struct StoreResult {
    pub label: String,
    pub initial_parse_ms: f64,
    pub initial_store_ms: f64,
    pub initial_link_ms: f64,
    pub nodes: usize,
    pub edges: usize,
    pub bridges: usize,
    pub unresolved: usize,
    pub truth: Truth,
    pub query_p50_ms: f64,
    pub query_p95_ms: f64,
    pub edits: BTreeMap<&'static str, (usize, f64, f64, f64, f64)>,
}

pub fn run_one(
    root: &Path,
    files: &BTreeMap<String, String>,
    truth: &GroundTruth,
    store: Option<&str>,
    label: &str,
    cfg: &SynthConfig,
    edits: usize,
) -> StoreResult {
    let mut eng = Engine::open(root, store).unwrap_or_else(|e| panic!("open {label}: {e}"));
    let init = eng.initial.clone();
    let nodes = eng.store.node_count();
    let edges = eng.store.edge_count();
    let bridges = eng.bridge_count();
    let unresolved = eng.store.pending_count();
    eprintln!("[{label}] indexed: {nodes} nodes, {edges} edges in {:.0} ms", init.total_us() as f64 / 1000.0);

    let t = check_truth(&eng.store, truth);
    eprintln!("[{label}] truth: recall {:.1}%, leaks {}", t.recall() * 100.0, t.leaks.len());

    // Query latency: every ground-truth seed plus random functions.
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut seeds: Vec<NodeId> = truth.expectations.iter().map(|e| NodeId::code(NodeKind::Field, Lang::Go, &e.go_service, &e.go_field)).collect();
    let funcs = eng.store.nodes_of_kind(NodeKind::Function);
    for _ in 0..100 {
        seeds.push(funcs[rng.below(funcs.len())].id);
    }
    let mut q = Vec::new();
    for s in &seeds {
        let t0 = Instant::now();
        let _ = blast_radius(&eng.store, &[*s], &ImpactPolicy::default());
        q.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    // Incremental edits on in-memory copies of the sources (no disk churn).
    let mut cur = files.clone();
    let mut by_kind: BTreeMap<&'static str, EditStats> = BTreeMap::new();
    let ents: Vec<String> = ["Order", "Invoice", "Shipment", "Payment", "Refund", "Ticket", "Booking", "Subscription"]
        .iter()
        .cycle()
        .take(cfg.entities.max(1))
        .map(|s| s.to_string())
        .collect();
    for _ in 0..edits {
        let roll = rng.below(100);
        let d = rng.below(cfg.domains);
        let (kind, path, new_src) = if roll < 80 {
            let k = rng.below(cfg.filler_files.max(1));
            let path = match rng.below(4) {
                0 => format!("services/api-d{d}/internal/core/core{k}.go"),
                1 => format!("services/web-d{d}/src/lib/util{k}.ts"),
                2 => format!("services/ml-d{d}/pipeline/util{k}.py"),
                _ => format!("services/worker-d{d}/src/util{k}.rs"),
            };
            let s = cur[&path].clone();
            let s = if s.contains("+ 2") { s.replacen("+ 2", "+ 1", 1) } else { s.replacen("+ 1", "+ 2", 1) };
            ("body edit", path, s)
        } else if roll < 95 {
            let e = ents[rng.below(ents.len())].to_ascii_lowercase();
            let path = format!("services/web-d{d}/src/types/{e}.ts");
            let s = cur[&path].clone();
            let s = if s.contains("  note2?: string;\n") { s.replace("  note2?: string;\n", "") } else { s.replace("\n}\n", "\n  note2?: string;\n}\n") };
            ("new field (declaration)", path, s)
        } else {
            let path = format!("services/worker-d{d}/src/events.rs");
            let s = cur[&path].clone();
            let line = "    #[serde(rename = \"total_cents\")]\n";
            let s = if s.contains(line) { s.replacen(line, "", 1) } else { s.replacen("    pub amount_cents", &format!("{line}    pub amount_cents"), 1) };
            ("wire contract change", path, s)
        };
        cur.insert(path.clone(), new_src.clone());
        let r = eng.apply(vec![(path, Some(new_src))]);
        let st = by_kind.entry(kind).or_default();
        st.total_ms.push(r.total_us() as f64 / 1000.0);
        st.writes.push((r.graph_writes + r.bridge_writes) as f64);
        st.fragments.push(r.fragments as f64);
    }
    let edits_out = by_kind
        .into_iter()
        .map(|(k, mut s)| {
            let n = s.total_ms.len();
            let w = s.writes.iter().sum::<f64>() / n as f64;
            let f = s.fragments.iter().sum::<f64>() / n as f64;
            (k, (n, pct(&mut s.total_ms, 0.5), pct(&mut s.total_ms, 0.95), w, f))
        })
        .collect();

    StoreResult {
        label: label.to_string(),
        initial_parse_ms: init.parse_us as f64 / 1000.0,
        initial_store_ms: init.store_us as f64 / 1000.0,
        initial_link_ms: init.link_us as f64 / 1000.0,
        nodes,
        edges,
        bridges,
        unresolved,
        truth: t,
        query_p50_ms: pct(&mut q.clone(), 0.5),
        query_p95_ms: pct(&mut q, 0.95),
        edits: edits_out,
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

pub fn main(args: &[String]) {
    let num = |n: &str, d: usize| flag(args, n).and_then(|s| s.parse().ok()).unwrap_or(d);
    let cfg = SynthConfig {
        domains: num("--domains", 12),
        entities: num("--entities", 3),
        fields: num("--fields", 8),
        filler_files: num("--filler-files", 24),
        filler_funcs: num("--filler-funcs", 12),
    };
    let edits = num("--edits", 300);
    let stores = flag(args, "--stores").unwrap_or_else(|| "mem,relate-file".into());
    let root: PathBuf = flag(args, "--out").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join(format!("blaster-synth-{}", cfg.domains)));

    let repo = generate(&cfg);
    let stats = repo.stats(&cfg);
    let _ = std::fs::remove_dir_all(&root);
    repo.write(&root).expect("write synthetic repo");
    println!(
        "## Blaster end-to-end benchmark\n\nSynthetic polyglot monorepo: {} services (Go, TypeScript, Python, Rust, Java), {} source files, {} lines; {} ground-truth expectations. Repo: `{}`\n",
        stats.services,
        stats.files,
        stats.lines,
        repo.truth.expectations.len(),
        root.display()
    );

    let mut results = Vec::new();
    for s in stores.split(',').map(str::trim) {
        let (store, label) = match s {
            "mem" => (None, "MemStore (in-memory)".to_string()),
            "relate" => (Some(":memory:".to_string()), "Relate (in-memory)".to_string()),
            "relate-file" => {
                let p = root.with_extension("rl");
                let _ = std::fs::remove_file(&p);
                (Some(p.to_string_lossy().to_string()), "Relate (durable .rl file)".to_string())
            }
            other => {
                eprintln!("unknown store {other} (use mem, relate, relate-file)");
                continue;
            }
        };
        results.push(run_one(&root, &repo.files, &repo.truth, store.as_deref(), &label, &cfg, edits));
    }

    println!("### Initial index and correctness\n");
    println!("| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for r in &results {
        println!(
            "| {} | {:.0} ms | {:.0} ms | {:.0} ms | {} | {} | {} | {} | {}/{} ({:.1}%) | {}/{} | {} |",
            r.label,
            r.initial_parse_ms,
            r.initial_store_ms,
            r.initial_link_ms,
            r.nodes,
            r.edges,
            r.bridges,
            r.unresolved,
            r.truth.found_hits,
            r.truth.expected_hits,
            r.truth.recall() * 100.0,
            r.truth.heuristic_ok,
            r.truth.heuristic_expected,
            r.truth.leaks.len()
        );
    }
    println!("\n### Save → fresh answer (parse + diff + store + re-link)\n");
    println!("| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |");
    println!("|---|---|---|---|---|---|---|");
    for r in &results {
        for (k, (n, p50, p95, w, f)) in &r.edits {
            println!("| {} | {k} | {n} | {p50:.2} ms | {p95:.2} ms | {w:.1} | {f:.1} |", r.label);
        }
    }
    println!("\n### Blast-radius query\n");
    println!("| Store | p50 | p95 |");
    println!("|---|---|---|");
    for r in &results {
        println!("| {} | {:.2} ms | {:.2} ms |", r.label, r.query_p50_ms, r.query_p95_ms);
    }
    for r in &results {
        for m in r.truth.missing.iter().take(10) {
            eprintln!("[{}] MISSING {m}", r.label);
        }
        for l in r.truth.leaks.iter().take(10) {
            eprintln!("[{}] LEAK {l}", r.label);
        }
    }
    // A benchmark that is wrong is a failure, not a number: CI relies on this.
    let bad = results.iter().any(|r| !r.truth.missing.is_empty() || !r.truth.leaks.is_empty() || r.truth.heuristic_ok != r.truth.heuristic_expected);
    if bad {
        eprintln!("bench-e2e: ground truth NOT met");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_synthetic_repo_is_answered_perfectly() {
        let cfg = SynthConfig { domains: 3, entities: 2, fields: 8, filler_files: 3, filler_funcs: 4 };
        let repo = generate(&cfg);
        let root = std::env::temp_dir().join(format!("blaster-synth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        repo.write(&root).unwrap();
        let r = run_one(&root, &repo.files, &repo.truth, None, "mem", &cfg, 40);
        assert_eq!(r.unresolved, 0, "every reference resolves");
        assert!(r.truth.missing.is_empty(), "{:#?}", r.truth.missing);
        assert!(r.truth.leaks.is_empty(), "{:#?}", r.truth.leaks);
        assert_eq!(r.truth.heuristic_ok, r.truth.heuristic_expected);
        // 3 domains × 2 entities × 3 bridged languages × fields: bridges exist per domain only.
        assert!(r.bridges > 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
