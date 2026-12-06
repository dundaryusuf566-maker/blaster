//! `blaster` CLI.
//!
//!   blaster diff [BASE] [--repo DIR] [--format md|json] [--fail-on-untouched]
//!                                               impact report for a git change set (PR mode)
//!   blaster index <REPO> [--store graph.rl]     index once, print a report, exit (the store
//!                                               can then be served with `relate serve`)
//!   blaster contracts <REPO> [--format md|tsv] [--sample N] [--seed S]
//!                                               every cross-service link with both locations
//!                                               and its evidence (for review / audits)
//!   blaster ui <REPO> [--store graph.rl] [--port 7878] [--poll-ms 200]
//!                                               live web UI (graph + blast radius)
//!   blaster serve <REPO> [--store graph.rl] [--poll-ms 200]
//!                                               MCP server over stdio, graph kept live
//!   blaster watch <REPO> [--store graph.rl] [--symbol Q] [--poll-ms 200]
//!                                               print every incremental update (and the
//!                                               blast radius of Q after each one)
//!
//!   blaster analyze <REPO> [QUALIFIED_NAME] [--min 0.2] [--store graph.rl]
//!                                               parse a polyglot repo with tree-sitter and
//!                                               print the blast radius of a symbol
//!
//!   blaster demo [QUALIFIED_NAME] [--min 0.2]   blast radius on the shopfront demo graph
//!   blaster bench [--files N] [--funcs M] [--edits K]
//!                                               synthetic incremental-update benchmark

use blaster_core::contract::link_contracts;
use blaster_core::demo::{edit_sequence, shopfront_fragments, synthetic_fragment};
use blaster_core::impact::{blast_radius, render_path, ImpactPolicy};
use blaster_core::model::{Lang, NodeId, NodeKind};
use blaster_core::store::{GraphStore, MemStore};
use std::time::Instant;

mod diff;
mod e2e;
mod engine;
mod review;
mod serve;
mod synth;
mod ui;

/// Windows consoles default to an OEM code page, which shows Blaster's
/// UTF-8 output (`──`, `µs`, `…`) as mojibake. Switch the console to UTF-8
/// for the life of the process and put the previous code page back after.
#[cfg(windows)]
mod console {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleOutputCP() -> u32;
        fn SetConsoleOutputCP(code_page: u32) -> i32;
    }

    pub struct Utf8 {
        previous: u32,
    }

    impl Utf8 {
        pub fn enable() -> Utf8 {
            // SAFETY: plain kernel32 calls without pointers; failure (no
            // console attached) leaves the code page as it was.
            let previous = unsafe { GetConsoleOutputCP() };
            if previous != 0 && previous != 65001 {
                unsafe { SetConsoleOutputCP(65001) };
            }
            Utf8 { previous }
        }
    }

    impl Drop for Utf8 {
        fn drop(&mut self) {
            if self.previous != 0 && self.previous != 65001 {
                unsafe { SetConsoleOutputCP(self.previous) };
            }
        }
    }
}

fn main() {
    #[cfg(windows)]
    let _utf8 = console::Utf8::enable();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => println!("blaster {}", env!("CARGO_PKG_VERSION")),
        Some("analyze") => analyze(&args[1..]),
        Some("serve") => serve_cmd(&args[1..]),
        Some("bench-e2e") => e2e::main(&args[1..]),
        Some("index") => index_cmd(&args[1..]),
        Some("contracts") => review::main(&args[1..]),
        Some("diff") => diff::main(&args[1..]),
        Some("synth") => {
            let pos = positional(&args[1..]);
            let Some(out) = pos.first() else {
                eprintln!("usage: blaster synth <OUT_DIR> [--domains 12]");
                std::process::exit(2);
            };
            let domains = flag(&args[1..], "--domains").and_then(|s| s.parse().ok()).unwrap_or(12);
            let cfg = synth::SynthConfig { domains, ..Default::default() };
            let repo = synth::generate(&cfg);
            repo.write(std::path::Path::new(out)).expect("write");
            let st = repo.stats(&cfg);
            println!("wrote {} services, {} source files, {} lines to {out}", st.services, st.files, st.lines);
        }
        Some("ui") => {
            let poll: u64 = flag(&args[1..], "--poll-ms").and_then(|s| s.parse().ok()).unwrap_or(200);
            let port: u16 = flag(&args[1..], "--port").and_then(|s| s.parse().ok()).unwrap_or(7878);
            let (eng, watcher) = open_engine_deferred(&args[1..]);
            ui::run(eng, watcher, port, poll);
        }
        Some("watch") => watch_cmd(&args[1..]),
        Some("demo") => demo(&args[1..]),
        Some("bench") => bench(&args[1..]),
        _ => {
            eprintln!("usage:\n  blaster diff [BASE] [--repo DIR] [--format md|json] [--out FILE] [--fail-on-untouched]\n  blaster index <REPO> [--store graph.rl]\n  blaster contracts <REPO> [--store graph.rl] [--format md|tsv] [--sample N] [--seed S] [--only links|bridges]\n  blaster bench-e2e [--domains 12] [--edits 300] [--stores mem,relate,relate-file]\n  blaster synth <OUT_DIR> [--domains 12]\n  blaster ui <REPO> [--store graph.rl] [--port 7878] [--poll-ms 200]\n  blaster serve <REPO> [--store graph.rl] [--poll-ms 200]\n  blaster watch <REPO> [--store graph.rl] [--symbol Q] [--poll-ms 200]\n  blaster analyze <REPO> [QUALIFIED_NAME] [--min 0.2] [--store graph.rl]\n  blaster demo [QUALIFIED_NAME] [--min 0.2]\n  blaster bench [--files 2000] [--funcs 20] [--edits 500]");
            std::process::exit(2);
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a.starts_with("--") {
            skip = true;
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// Open the engine together with its watcher. The watcher's baseline
/// snapshot is taken *before* indexing, so an edit made while (or right
/// after) the repo is being indexed is always seen as a change – never
/// silently absorbed into the baseline. Re-applying an already indexed file
/// is idempotent (0 graph writes).
fn open_engine(args: &[String]) -> (engine::Engine, engine::Watcher) {
    open_engine_with(args, false)
}

/// For the long-running commands: a first index into an empty durable
/// store is written behind (answers come from memory meanwhile).
fn open_engine_deferred(args: &[String]) -> (engine::Engine, engine::Watcher) {
    open_engine_with(args, true)
}

fn open_engine_with(args: &[String], deferred: bool) -> (engine::Engine, engine::Watcher) {
    let pos = positional(args);
    let Some(repo) = pos.first() else {
        eprintln!("missing <REPO>");
        std::process::exit(2);
    };
    let root = std::path::Path::new(repo);
    let watcher = engine::Watcher::new(root);
    let store = flag(args, "--store");
    let open = if deferred { engine::Engine::open_deferred } else { engine::Engine::open };
    let eng = open(root, store.as_deref()).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    });
    (eng, watcher)
}

fn index_cmd(args: &[String]) {
    let (eng, _) = open_engine(args);
    let i = &eng.initial;
    println!("Blaster {} indexed {}", env!("CARGO_PKG_VERSION"), eng.root.display());
    println!();
    println!("services:   {}", eng.ix.services.iter().map(|s| format!("{} ({})", s.name, s.lang.as_str())).collect::<Vec<_>>().join(", "));
    println!("files:      {} indexed, {} skipped", i.fragments, eng.ix.skipped().len());
    println!(
        "graph:      {} symbols, {} edges, {} cross-language bridges, {} unresolved references",
        eng.store.node_count(),
        eng.store.edge_count(),
        eng.bridge_count(),
        eng.store.pending_count()
    );
    if let engine::Backend::Relate(r) = &eng.store {
        println!("cypher:     {} derived :AFFECTS relationships", r.affects_count());
    }
    println!("time:       parse {:.0} ms, store {:.0} ms, link {:.0} ms", i.parse_us as f64 / 1000.0, i.store_us as f64 / 1000.0, i.link_us as f64 / 1000.0);
    println!("store:      {}{}", eng.store.describe(), eng.store_path.as_deref().map(|p| format!(" at {p}")).unwrap_or_default());
    if !eng.ix.skipped().is_empty() {
        println!();
        println!("skipped files:");
        for (f, why) in eng.ix.skipped().iter().take(50) {
            println!("  {f}: {why}");
        }
        if eng.ix.skipped().len() > 50 {
            println!("  … and {} more", eng.ix.skipped().len() - 50);
        }
    }
    if let Some(p) = &eng.store_path {
        println!();
        println!("Open it in Neo4j Browser (see docs/NEO4J.md):");
        println!("  relate serve --bolt 7687 --database {p} --read-only --auth none --ws-allow-origin https://browser.neo4j.io");
    }
}

fn serve_cmd(args: &[String]) {
    let poll: u64 = flag(args, "--poll-ms").and_then(|s| s.parse().ok()).unwrap_or(200);
    let (eng, watcher) = open_engine_deferred(args);
    serve::run(eng, watcher, poll);
}

fn watch_cmd(args: &[String]) {
    let poll: u64 = flag(args, "--poll-ms").and_then(|s| s.parse().ok()).unwrap_or(200);
    let symbol = flag(args, "--symbol");
    let (mut eng, mut w) = open_engine_deferred(args);
    let i = &eng.initial;
    println!(
        "indexed {} files from {} services in {:.1} ms -> {} nodes, {} edges, {} cross-language bridges [{}]",
        i.fragments,
        eng.ix.services.len(),
        i.total_us() as f64 / 1000.0,
        eng.store.node_count(),
        eng.store.edge_count(),
        eng.bridge_count(),
        eng.store.describe()
    );
    let show = |eng: &engine::Engine| {
        if let Some(sym) = &symbol {
            let seeds = eng.store.find_by_name(sym);
            let r = blast_radius(&eng.store, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &ImpactPolicy::default());
            let precise: Vec<String> = r.hits.iter().filter(|h| h.confidence >= 0.8).map(|h| format!("{}:{}", h.node.service, h.node.name)).collect();
            println!("   blast radius of {sym}: {} hits, {} PRECISE: {}", r.hits.len(), precise.len(), precise.join(", "));
        }
    };
    show(&eng);
    println!("watching for changes with {} (Ctrl+C to stop)...", w.mode());
    loop {
        std::thread::sleep(std::time::Duration::from_millis(poll));
        engine::persist_in_background(&mut eng);
        let changes = w.poll();
        if changes.is_empty() {
            continue;
        }
        let r = eng.apply(changes);
        println!("{}", serve::describe_update(&r));
        show(&eng);
    }
}

fn analyze(args: &[String]) {
    let pos = positional(args);
    let Some(repo) = pos.first() else {
        eprintln!("usage: blaster analyze <REPO> [QUALIFIED_NAME] [--min 0.2] [--store graph.rl]");
        std::process::exit(2);
    };
    let target = pos.get(1).cloned().unwrap_or_else(|| "internal/model.Order.TotalCents".to_string());
    let min: f64 = flag(args, "--min").and_then(|s| s.parse().ok()).unwrap_or(0.2);

    let t0 = Instant::now();
    let ix = blaster_extract::Indexer::scan(std::path::Path::new(repo)).unwrap_or_else(|e| {
        eprintln!("cannot scan {repo}: {e}");
        std::process::exit(1)
    });
    let frags = ix.extract_all();
    let parse = t0.elapsed();
    println!(
        "parsed {} files in {} services ({}) in {:?}",
        frags.len(),
        ix.services.len(),
        ix.services.iter().map(|s| format!("{}:{}", s.name, s.lang.as_str())).collect::<Vec<_>>().join(", "),
        parse
    );

    match flag(args, "--store") {
        Some(path) => {
            let mut g = blaster_relate::RelateStore::open(&path).unwrap_or_else(|e| {
                eprintln!("cannot open relate store {path}: {e}");
                std::process::exit(1)
            });
            let t = Instant::now();
            g.replace_files(frags).expect("write");
            let link = link_contracts(&mut g);
            println!(
                "relate store {path}: {} nodes, {} edges, {} bridges, written in {:?}",
                g.node_count(),
                g.edge_count(),
                link.edges_added + link.edges_unchanged,
                t.elapsed()
            );
            report(&g, &target, min);
        }
        None => {
            let mut g = MemStore::new();
            for f in frags {
                g.replace_file(f);
            }
            let link = link_contracts(&mut g);
            println!(
                "graph: {} nodes, {} edges, {} cross-language bridges, {} unresolved",
                g.node_count(),
                g.edge_count(),
                link.edges_added,
                g.pending_count()
            );
            report(&g, &target, min);
        }
    }
}

fn report<S: GraphStore>(g: &S, target: &str, min: f64) {
    let seeds = g.find_by_name(target);
    if seeds.is_empty() {
        eprintln!("no symbol named `{target}`");
        std::process::exit(1);
    }
    for s in &seeds {
        println!("seed:  {} [{} {}]", s.label(), s.lang.as_str(), s.kind.label());
    }
    let policy = ImpactPolicy { min_confidence: min, ..Default::default() };
    let t1 = Instant::now();
    let r = blast_radius(g, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &policy);
    println!("blast radius: {} nodes in {:?}\n", r.hits.len(), t1.elapsed());
    for (svc, hits) in r.by_service() {
        println!("── {svc}");
        for h in hits {
            let tier = if h.confidence >= 0.8 { "PRECISE" } else { "coarse " };
            let loc = match (&h.node.file, h.node.span) {
                (Some(f), Some(s)) => format!("  ({f}:{})", s.start_line),
                _ => String::new(),
            };
            println!("   {tier} {:.2}  {:<9} {}{loc}", h.confidence, h.node.kind.label(), h.node.qualified_name);
            println!("            via {}", render_path(g, &h.path));
        }
    }
}

fn demo(args: &[String]) {
    let mut g = MemStore::new();
    let t0 = Instant::now();
    for f in shopfront_fragments() {
        g.replace_file(f);
    }
    let link = link_contracts(&mut g);
    let build = t0.elapsed();

    let target = args
        .iter()
        .find(|a| !a.starts_with("--") && flag(args, "--min").as_deref() != Some(a.as_str()))
        .cloned()
        .unwrap_or_else(|| "internal/model.Order.TotalCents".to_string());
    let min: f64 = flag(args, "--min").and_then(|s| s.parse().ok()).unwrap_or(0.2);

    let seeds = g.find_by_name(&target);
    if seeds.is_empty() {
        eprintln!("no symbol named `{target}`");
        std::process::exit(1);
    }
    println!("graph: {} nodes, {} edges, {} cross-language bridges (built in {:?})", g.node_count(), g.edge_count(), link.edges_added, build);
    for s in &seeds {
        println!("seed:  {} [{} {}]", s.label(), s.lang.as_str(), s.kind.label());
    }

    let policy = ImpactPolicy { min_confidence: min, ..Default::default() };
    let t1 = Instant::now();
    let r = blast_radius(&g, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &policy);
    let q = t1.elapsed();
    println!("blast radius: {} nodes in {:?}\n", r.hits.len(), q);

    for (svc, hits) in r.by_service() {
        println!("── {svc}");
        for h in hits {
            let tier = if h.confidence >= 0.8 { "PRECISE" } else { "coarse " };
            println!("   {tier} {:.2}  {:<9} {}", h.confidence, h.node.kind.label(), h.node.qualified_name);
            println!("            via {}", render_path(&g, &h.path));
        }
    }
}

/// Synthetic workload: `files` files with `funcs` functions each; every
/// function calls the next one and a function in the next file. Then `edits`
/// random single-file re-indexes that change one function body and one call.
fn bench(args: &[String]) {
    let files: usize = flag(args, "--files").and_then(|s| s.parse().ok()).unwrap_or(2000);
    let funcs: usize = flag(args, "--funcs").and_then(|s| s.parse().ok()).unwrap_or(20);
    let edits: usize = flag(args, "--edits").and_then(|s| s.parse().ok()).unwrap_or(500);

    let mut g = MemStore::new();
    let t0 = Instant::now();
    for fi in 0..files {
        g.replace_file(synthetic_fragment(fi, files, funcs, 0));
    }
    let initial = t0.elapsed();
    println!(
        "initial index: {} files, {} nodes, {} edges, {} pending in {:?} ({:.1} µs/file)",
        files,
        g.node_count(),
        g.edge_count(),
        g.pending_count(),
        initial,
        initial.as_secs_f64() * 1e6 / files as f64
    );

    let mut lat = Vec::with_capacity(edits);
    let mut writes = 0;
    for (k, fi) in edit_sequence(files, edits).into_iter().enumerate() {
        let t = Instant::now();
        let st = g.replace_file(synthetic_fragment(fi, files, funcs, k as u64 + 1));
        lat.push(t.elapsed().as_secs_f64() * 1e6);
        writes += st.writes();
    }
    lat.sort_by(f64::total_cmp);
    let pct = |p: f64| lat[((lat.len() as f64 - 1.0) * p).round() as usize];
    println!(
        "incremental re-index of 1 file ({} edits): p50 {:.1} µs, p95 {:.1} µs, p99 {:.1} µs, max {:.1} µs; avg {:.1} graph writes/edit",
        edits,
        pct(0.5),
        pct(0.95),
        pct(0.99),
        lat[lat.len() - 1],
        writes as f64 / edits as f64
    );

    let seed = NodeId::code(NodeKind::Function, Lang::Go, "svc", "pkg0.F0");
    let t = Instant::now();
    let r = blast_radius(&g, &[seed], &ImpactPolicy { max_depth: 6, ..Default::default() });
    println!("blast radius from pkg0.F0 (depth ≤ 6): {} hits in {:?}", r.hits.len(), t.elapsed());
}
