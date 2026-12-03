//! Differential tests: `RelateStore` must be observationally identical to the
//! reference `MemStore` after every operation. Because every `RelateStore`
//! read is a Cypher query, this verifies what is actually stored in Relate.

use blaster_core::contract::link_contracts;
use blaster_core::demo::{self, edit_sequence, shopfront_fragments, synthetic_fragment};
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{Lang, NodeId, NodeKind};
use blaster_core::store::{FileFragment, GraphStore, MemStore};
use blaster_relate::RelateStore;

fn assert_same(mem: &MemStore, rel: &RelateStore, ctx: &str) {
    assert_eq!(rel.node_count(), mem.node_count(), "{ctx}: node count");
    assert_eq!(rel.edge_count(), mem.edge_count(), "{ctx}: edge count");
    assert_eq!(rel.pending_count(), mem.pending_count(), "{ctx}: pending count");
    for n in mem.all_nodes() {
        assert_eq!(rel.node(n.id).as_ref(), Some(&n), "{ctx}: node {}", n.qualified_name);
        assert_eq!(rel.incoming(n.id), mem.incoming(n.id), "{ctx}: incoming of {}", n.qualified_name);
        assert_eq!(rel.outgoing(n.id), mem.outgoing(n.id), "{ctx}: outgoing of {}", n.qualified_name);
    }
    for k in NodeKind::ALL {
        assert_eq!(rel.nodes_of_kind(k), mem.nodes_of_kind(k), "{ctx}: nodes_of_kind {k:?}");
    }
}

fn both() -> (MemStore, RelateStore) {
    (MemStore::new(), RelateStore::open(":memory:").expect("open relate"))
}

fn apply(mem: &mut MemStore, rel: &mut RelateStore, f: FileFragment) {
    let a = mem.replace_file(f.clone());
    let b = rel.replace_file(f);
    assert_eq!(a, b, "replace stats must match");
}

fn seeds() -> Vec<NodeId> {
    vec![
        NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents"),
        NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.CustomerID"),
        NodeId::code(NodeKind::Function, Lang::Go, "orders-api", "internal/http.GetOrder"),
    ]
}

fn same_blast(mem: &MemStore, rel: &RelateStore, ctx: &str) {
    for s in seeds() {
        let a = blast_radius(mem, &[s], &ImpactPolicy::default());
        let b = blast_radius(rel, &[s], &ImpactPolicy::default());
        let key = |r: &blaster_core::impact::ImpactReport| {
            r.hits.iter().map(|h| (h.node.qualified_name.clone(), (h.confidence * 1e6).round() as i64, h.depth)).collect::<Vec<_>>()
        };
        assert_eq!(key(&b), key(&a), "{ctx}: blast radius of {s}");
    }
}

#[test]
fn shopfront_identical_including_blast_radius() {
    let (mut mem, mut rel) = both();
    for f in shopfront_fragments() {
        apply(&mut mem, &mut rel, f);
    }
    assert_same(&mem, &rel, "after index");
    assert_eq!(link_contracts(&mut rel), link_contracts(&mut mem));
    assert_same(&mem, &rel, "after link");
    same_blast(&mem, &rel, "after link");
}

#[test]
fn incremental_edits_stay_identical() {
    let (mut mem, mut rel) = both();
    for f in shopfront_fragments() {
        apply(&mut mem, &mut rel, f);
    }
    link_contracts(&mut mem);
    link_contracts(&mut rel);

    // 1. Stop reading total_cents in OrderSummary.
    let mut f = demo::ts_order_summary();
    let total = NodeId::code(NodeKind::Field, Lang::TypeScript, "web", "src/types/order#Order.total_cents");
    f.edges.retain(|e| e.dst != total);
    apply(&mut mem, &mut rel, f);
    assert!(rel.last_write().delta_ops <= 2, "one-line edit -> tiny delta: {:?}", rel.last_write());
    assert_same(&mem, &rel, "edit 1");

    // 2. Break the serde contract in the Rust worker, re-link.
    let mut f = demo::rs_events();
    for n in &mut f.nodes {
        if n.name == "amount_cents" {
            n.props.remove("wire");
        }
    }
    apply(&mut mem, &mut rel, f);
    assert_eq!(link_contracts(&mut rel), link_contracts(&mut mem));
    assert_same(&mem, &rel, "edit 2");

    // 3. Delete a file whose symbols are referenced elsewhere -> edges parked.
    assert_eq!(rel.remove_file("services/web/src/lib/money.ts"), mem.remove_file("services/web/src/lib/money.ts"));
    assert_same(&mem, &rel, "delete money.ts");

    // 4. Re-create it -> parked edges revive.
    apply(&mut mem, &mut rel, demo::ts_money());
    assert_same(&mem, &rel, "recreate money.ts");
    same_blast(&mem, &rel, "after edits");
}

#[test]
fn randomized_synthetic_edits_stay_identical() {
    let (files, funcs) = (60, 8);
    let (mut mem, mut rel) = both();
    // Index in reverse so most cross-file edges start pending.
    for fi in (0..files).rev() {
        apply(&mut mem, &mut rel, synthetic_fragment(fi, files, funcs, 0));
    }
    assert_same(&mem, &rel, "initial");
    for (k, fi) in edit_sequence(files, 150).into_iter().enumerate() {
        let f = if k % 17 == 0 {
            FileFragment { file: format!("pkg{fi}/f.go"), ..Default::default() }
        // delete file
        } else {
            synthetic_fragment(fi, files, funcs, k as u64 + 1)
        };
        apply(&mut mem, &mut rel, f);
        if k % 25 == 0 {
            assert_same(&mem, &rel, &format!("edit {k}"));
        }
    }
    assert_same(&mem, &rel, "final");
}

#[test]
fn single_file_store_survives_reopen() {
    let path = std::env::temp_dir().join(format!("blaster-test-{}.rl", std::process::id()));
    let uri = path.to_string_lossy().to_string();
    let _ = std::fs::remove_file(&path);

    let mut mem = MemStore::new();
    {
        let mut rel = RelateStore::open(&uri).expect("open file store");
        rel.replace_files(shopfront_fragments()).expect("bulk index");
        for f in shopfront_fragments() {
            mem.replace_file(f);
        }
        link_contracts(&mut rel);
        link_contracts(&mut mem);
        assert_same(&mem, &rel, "before close");
    }
    let mut rel = RelateStore::open(&uri).expect("reopen");
    assert_same(&mem, &rel, "after reopen");
    // The hydrated mirror must diff correctly: an identical re-index is a no-op.
    let st = rel.replace_file(demo::go_handlers());
    assert_eq!(st.writes(), 0, "{st:?}");
    // And a real edit after reopen still matches.
    let mut f = demo::go_handlers();
    f.edges.pop();
    apply(&mut mem, &mut rel, f);
    assert_same(&mem, &rel, "edit after reopen");
    drop(rel);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cypher_shortest_path_connects_go_to_typescript() {
    let mut rel = RelateStore::open(":memory:").unwrap();
    rel.replace_files(shopfront_fragments()).unwrap();
    link_contracts(&mut rel);
    let go = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
    let ts = NodeId::code(NodeKind::Function, Lang::TypeScript, "web", "src/components/OrderSummary#OrderSummary");
    let p = rel.shortest_path(go, ts, 6).unwrap().expect("path exists");
    assert_eq!(p.first().map(String::as_str), Some("internal/model.Order.TotalCents"));
    assert_eq!(p.last().map(String::as_str), Some("src/components/OrderSummary#OrderSummary"));
    assert!(p.len() <= 3, "{p:?}");
}

#[test]
fn vector_search_matches_brute_force() {
    let (mut mem, mut rel) = both();
    for f in shopfront_fragments() {
        apply(&mut mem, &mut rel, f);
    }
    for q in ["totalCents", "order total", "OrderSummary", "decide", "customer id", "orders.created"] {
        let a = mem.search(q, 5);
        let b = rel.search(q, 5);
        assert_eq!(b.first().map(|x| &x.0.qualified_name), a.first().map(|x| &x.0.qualified_name), "top hit for {q:?}");
        let names = |v: &[(blaster_core::model::Node, f64)]| v.iter().map(|x| x.0.qualified_name.clone()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names(&a), names(&b), "{q:?}");
        for (x, y) in a.iter().zip(b.iter()) {
            if x.0.id == y.0.id {
                assert!((x.1 - y.1).abs() < 1e-3, "{q:?}: score {} vs {}", x.1, y.1);
            }
        }
    }
    // The cross-language use case: one query finds the field in every language.
    let hits = rel.search("total_cents", 6);
    let langs: std::collections::BTreeSet<_> = hits.iter().filter(|(n, _)| n.kind == NodeKind::Field).map(|(n, _)| n.lang).collect();
    assert!(langs.len() >= 3, "{hits:?}");
}

/// The blast radius computed by Relate in plain Cypher over `:AFFECTS`
/// equals the Rust engine's answer: same symbols, same confidence, same hops.
#[test]
fn cypher_blast_radius_equals_engine() {
    let (mut mem, mut rel) = both();
    for f in shopfront_fragments() {
        apply(&mut mem, &mut rel, f);
    }
    link_contracts(&mut mem);
    link_contracts(&mut rel);
    let mut seeds = seeds();
    for (k, l, svc, q) in [
        (NodeKind::Type, Lang::Rust, "fulfillment-worker", "crate::reserve::Decision"),
        (NodeKind::Type, Lang::TypeScript, "web", "src/types/order#OrderStatus"),
        (NodeKind::Function, Lang::Python, "ml-pipeline", "pipeline.features.basket_value_usd"),
        (NodeKind::Type, Lang::Go, "orders-api", "internal/model.Order"),
    ] {
        seeds.push(NodeId::code(k, l, svc, q));
    }
    for (seed, min) in seeds.into_iter().flat_map(|s| [(s, 0.5), (s, 0.8)]) {
        let engine: Vec<(String, i64, i64)> = blast_radius(&mem, &[seed], &ImpactPolicy { min_confidence: min, ..Default::default() })
            .hits
            .iter()
            .map(|h| (h.node.qualified_name.clone(), (h.confidence * 1e6).round() as i64, h.depth as i64))
            .collect();
        let rows = rel
            .run(
                blaster_relate::CYPHER_BLAST_RADIUS,
                std::collections::BTreeMap::from([
                    ("id".to_string(), relate::Value::String(format!("{:016x}", seed.0).into())),
                    ("min".to_string(), relate::Value::Float(min)),
                ]),
            )
            .expect("cypher blast radius");
        let mut cypher: Vec<(String, i64, i64)> = rows
            .iter()
            .map(|r| {
                let q = match &r[1] {
                    relate::Value::String(s) => s.to_string(),
                    v => panic!("{v:?}"),
                };
                let c = match &r[2] {
                    relate::Value::Float(f) => *f,
                    v => panic!("{v:?}"),
                };
                let h = match &r[3] {
                    relate::Value::Int(i) => *i,
                    v => panic!("{v:?}"),
                };
                (q, (c * 1e6).round() as i64, h)
            })
            .collect();
        let mut e = engine.clone();
        e.sort();
        cypher.sort();
        assert_eq!(cypher, e, "seed {seed} min {min}");
        assert!(min > 0.5 || !engine.is_empty(), "seed {seed} should have hits");
    }
    // Every propagating code edge has its :AFFECTS twin(s); none dangle.
    let expected: usize = mem
        .all_edges()
        .iter()
        .map(|e| {
            let p = e.kind.propagation();
            usize::from(p.to_src) + usize::from(p.to_dst)
        })
        .sum();
    assert_eq!(rel.affects_count(), expected);

    // Edits keep them in step.
    let mut f = demo::rs_events();
    for n in &mut f.nodes {
        if n.name == "amount_cents" {
            n.props.remove("wire");
        }
    }
    apply(&mut mem, &mut rel, f);
    link_contracts(&mut mem);
    link_contracts(&mut rel);
    let expected: usize = mem
        .all_edges()
        .iter()
        .map(|e| {
            let p = e.kind.propagation();
            usize::from(p.to_src) + usize::from(p.to_dst)
        })
        .sum();
    assert_eq!(rel.affects_count(), expected, "after a contract edit");
}

#[test]
fn read_only_cypher_refuses_writes_and_returns_json() {
    let mut rel = RelateStore::open(":memory:").unwrap();
    rel.replace_files(shopfront_fragments()).unwrap();
    let before = rel.node_count();
    for q in ["CREATE (:Symbol {id: 'x'})", "MATCH (n:Symbol) DETACH DELETE n", "MATCH (n:Symbol) SET n.name = 'pwned'", "MERGE (a:Evil) RETURN a"] {
        assert!(rel.query_read_only(q, Default::default(), 10).is_err(), "write must be refused: {q}");
    }
    assert_eq!(rel.node_count(), before, "graph untouched");
    let r = rel.query_read_only("MATCH (n:Symbol {kind: 'Field'}) RETURN n, n.qname AS q ORDER BY q LIMIT 3", Default::default(), 2).unwrap();
    assert_eq!(r.columns, ["n", "q"]);
    assert_eq!(r.rows.len(), 2);
    assert!(r.truncated);
    assert!(r.rows[0][0]["labels"].as_array().unwrap().iter().any(|l| l == "Field"));
    assert!(r.rows[0][0]["properties"].get("emb").is_none(), "embeddings are not dumped");
}

#[test]
fn large_initial_load_is_committed_in_chunks_and_equals_memstore() {
    // ~60k nodes + edges: several bounded transactions. Files reference the
    // next file, so cross-chunk edges must resolve exactly as in one load.
    let files = 3000;
    let frags: Vec<FileFragment> = (0..files).map(|fi| synthetic_fragment(fi, files, 10, 0)).collect();
    let mut mem = MemStore::new();
    for f in frags.iter().cloned() {
        mem.replace_file(f);
    }
    let mut rel = RelateStore::open(":memory:").unwrap();
    rel.replace_files(frags).unwrap();
    assert!(mem.node_count() + mem.edge_count() > 40_000, "test must span several chunks");
    assert_eq!((rel.node_count(), rel.edge_count(), rel.pending_count()), (mem.node_count(), mem.edge_count(), mem.pending_count()));
    // An edge from the last file into the first one crosses every chunk boundary.
    let last = NodeId::code(NodeKind::Function, Lang::Go, "svc", &format!("pkg{}.F9", files - 1));
    assert_eq!(rel.outgoing(last), mem.outgoing(last));
}

#[test]
fn write_behind_answers_from_memory_and_persists_everything_in_order() {
    let path = std::env::temp_dir().join(format!("blaster-wb-{}.rl", std::process::id()));
    let uri = path.to_string_lossy().to_string();
    let _ = std::fs::remove_file(&path);
    let files = 2000;
    let frags: Vec<FileFragment> = (0..files).map(|fi| synthetic_fragment(fi, files, 10, 0)).collect();
    let mut mem = MemStore::new();
    for f in frags.iter().cloned() {
        mem.replace_file(f);
    }
    {
        let mut rel = RelateStore::open(&uri).unwrap();
        rel.defer_writes(true);
        rel.replace_files(frags).unwrap();
        rel.defer_writes(false);
        let queued = rel.backlog();
        assert!(queued > 20_000, "first index is queued: {queued}");
        // Reads are complete while the durable store is behind.
        assert_same(&mem, &rel, "behind");
        // Edits made meanwhile queue behind the backlog and keep their order.
        for i in 0..5 {
            let f = synthetic_fragment(i * 7, files, 10, 1);
            mem.replace_file(f.clone());
            rel.replace_file(f);
        }
        assert!(rel.backlog() > queued);
        assert_same(&mem, &rel, "edits while behind");
        // Persist half, then the rest.
        let mut steps = 0;
        while rel.write_step().unwrap() > queued / 2 {
            steps += 1;
        }
        assert!(steps >= 1);
        rel.write_all().unwrap();
        assert_eq!(rel.backlog(), 0);
        assert_same(&mem, &rel, "persisted (reads now go to Cypher)");
    }
    let rel = RelateStore::open(&uri).unwrap();
    assert_same(&mem, &rel, "after reopen");
    drop(rel);
    let _ = std::fs::remove_file(&path);
}
