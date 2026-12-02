//! The tree-sitter pipeline must reproduce the hand-written golden graph of
//! `examples/shopfront` exactly (nodes incl. spans and wire names, edges incl.
//! kind, confidence and owner). Evidence strings and fingerprints are
//! free-form and therefore not compared.

use blaster_core::contract::link_contracts;
use blaster_core::demo::shopfront_fragments;
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{Edge, Lang, Node, NodeId, NodeKind};
use blaster_core::store::{FileFragment, GraphStore, MemStore};
use blaster_extract::{discover_services, Indexer};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront")
}

fn norm_nodes(f: &FileFragment) -> BTreeMap<NodeId, Node> {
    f.nodes.iter().map(|n| (n.id, Node { fingerprint: 0, ..n.clone() })).collect()
}

fn norm_edges(f: &FileFragment) -> BTreeMap<(NodeId, NodeId, String), (String, String)> {
    f.edges.iter().map(|e: &Edge| ((e.src, e.dst, e.kind.rel_type().to_string()), (e.confidence.as_str().to_string(), e.owner.clone()))).collect()
}

fn label(f: &FileFragment, id: NodeId) -> String {
    f.nodes.iter().find(|n| n.id == id).map(|n| n.qualified_name.clone()).unwrap_or_else(|| format!("{id}"))
}

#[test]
fn services_are_discovered() {
    let s = discover_services(&repo()).unwrap();
    let names: BTreeMap<String, Lang> = s.iter().map(|s| (s.name.clone(), s.lang)).collect();
    assert_eq!(names.len(), 5, "{s:?}");
    assert_eq!(names["orders-api"], Lang::Go);
    assert_eq!(names["web"], Lang::TypeScript);
    assert_eq!(names["ml-pipeline"], Lang::Python);
    assert_eq!(names["fulfillment-worker"], Lang::Rust);
    assert_eq!(names["billing-service"], Lang::Java);
    let go = s.iter().find(|s| s.name == "orders-api").unwrap();
    assert_eq!(go.go_module.as_deref(), Some("shopfront/orders-api"));
}

#[test]
fn every_file_matches_golden() {
    let ix = Indexer::scan(&repo()).unwrap();
    let mut failures = Vec::new();
    for golden in shopfront_fragments() {
        let Some(got) = ix.extract(&golden.file) else {
            failures.push(format!("{}: not indexed", golden.file));
            continue;
        };
        let (gn, en) = (norm_nodes(&got), norm_nodes(&golden));
        for (id, n) in &en {
            match gn.get(id) {
                None => failures.push(format!("{}: missing node {} {:?}", golden.file, n.qualified_name, n.kind)),
                Some(g) if g != n => failures.push(format!("{}: node differs\n   want {n:?}\n   got  {g:?}", golden.file)),
                _ => {}
            }
        }
        for (id, n) in &gn {
            if !en.contains_key(id) {
                failures.push(format!("{}: unexpected node {} {:?}", golden.file, n.qualified_name, n.kind));
            }
        }
        let (ge, ee) = (norm_edges(&got), norm_edges(&golden));
        for (k, v) in &ee {
            match ge.get(k) {
                None => failures.push(format!("{}: missing edge {} -[{}]-> {}", golden.file, label(&golden, k.0), k.2, label(&golden, k.1))),
                Some(g) if g != v => {
                    failures.push(format!("{}: edge {} -[{}]-> {} is {g:?}, want {v:?}", golden.file, label(&golden, k.0), k.2, label(&golden, k.1)))
                }
                _ => {}
            }
        }
        for k in ge.keys() {
            if !ee.contains_key(k) {
                failures.push(format!("{}: unexpected edge {} -[{}]-> {}", golden.file, label(&got, k.0), k.2, label(&got, k.1)));
            }
        }
    }
    let indexed: Vec<&String> = ix.files().collect();
    let golden_files: Vec<String> = shopfront_fragments().into_iter().map(|f| f.file).collect();
    for f in indexed {
        if !golden_files.contains(f) && !f.ends_with("__init__.py") {
            failures.push(format!("{f}: indexed but has no golden fragment"));
        }
    }
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn parsed_graph_gives_same_blast_radius_as_golden() {
    let ix = Indexer::scan(&repo()).unwrap();
    let mut parsed = MemStore::new();
    for f in ix.extract_all() {
        parsed.replace_file(f);
    }
    link_contracts(&mut parsed);
    let mut golden = MemStore::new();
    for f in shopfront_fragments() {
        golden.replace_file(f);
    }
    link_contracts(&mut golden);
    assert_eq!(parsed.pending_count(), 0);
    assert_eq!((parsed.node_count(), parsed.edge_count()), (golden.node_count(), golden.edge_count()));
    for seed in [
        NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents"),
        NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.CustomerID"),
        NodeId::code(NodeKind::Function, Lang::Go, "orders-api", "internal/http.GetOrder"),
    ] {
        let key = |g: &MemStore| {
            blast_radius(g, &[seed], &ImpactPolicy::default())
                .hits
                .iter()
                .map(|h| (h.node.qualified_name.clone(), (h.confidence * 1e6).round() as i64))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&parsed), key(&golden), "seed {seed}");
    }
}

#[test]
fn editing_a_file_reextracts_incrementally() {
    let root = std::env::temp_dir().join(format!("blaster-ix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    copy_dir(&repo(), &root);
    let mut ix = Indexer::scan(&root).unwrap();
    let mut g = MemStore::new();
    for f in ix.extract_all() {
        g.replace_file(f);
    }

    // Body-only edit: only that file is re-extracted, 1 node update, no edge churn.
    let file = "services/web/src/lib/money.ts";
    let src = std::fs::read_to_string(root.join(file)).unwrap().replace("cents / 100", "cents / 100.0");
    let frags = ix.update(file, Some(src));
    assert_eq!(frags.len(), 1);
    let st = g.replace_file(frags.into_iter().next().unwrap());
    assert_eq!((st.nodes_updated, st.edges_added, st.edges_removed), (1, 0, 0), "{st:?}");

    // Declaration edit (new field): whole service re-extracted, store diff stays small.
    let file = "services/web/src/types/order.ts";
    let src = std::fs::read_to_string(root.join(file)).unwrap().replace("  status: OrderStatus;", "  status: OrderStatus;\n  note?: string;");
    let frags = ix.update(file, Some(src));
    assert!(frags.len() > 1);
    let mut writes = 0;
    for f in frags {
        writes += g.replace_file(f).writes();
    }
    assert!(writes <= 4, "adding one field should cost a handful of writes, got {writes}");

    let _ = std::fs::remove_dir_all(&root);
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}
