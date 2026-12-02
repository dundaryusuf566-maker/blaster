//! Every ```cypher read query in docs/CYPHER.md and docs/NEO4J.md runs against
//! the shopfront graph in Relate and returns rows; the documented blast-radius query returns exactly
//! the Rust engine's answer. Documentation that cannot rot.

use blaster_core::contract::link_contracts;
use blaster_core::demo::shopfront_fragments;
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{Lang, NodeId, NodeKind};
use blaster_core::store::{GraphStore, MemStore};
use blaster_relate::RelateStore;
use relate::Value;
use std::collections::BTreeMap;

fn blocks() -> Vec<String> {
    let doc = ["CYPHER.md", "NEO4J.md"]
        .iter()
        .map(|f| std::fs::read_to_string(format!("{}/../../docs/{f}", env!("CARGO_MANIFEST_DIR"))).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for line in doc.lines() {
        match (&mut cur, line.trim()) {
            (None, "```cypher") => cur = Some(String::new()),
            (Some(_), "```") => out.push(cur.take().unwrap()),
            (Some(b), _) => {
                b.push_str(line);
                b.push('\n');
            }
            _ => {}
        }
    }
    out
}

fn params() -> BTreeMap<String, Value> {
    let s = |v: &str| Value::String(v.into());
    BTreeMap::from([
        ("qname".to_string(), s("internal/model.Order.TotalCents")),
        ("from".to_string(), s("internal/model.Order.TotalCents")),
        ("to".to_string(), s("crate::reserve::decide")),
        ("min".to_string(), Value::Float(0.5)),
    ])
}

fn graph() -> (MemStore, RelateStore) {
    let mut mem = MemStore::new();
    let mut rel = RelateStore::open(":memory:").unwrap();
    for f in shopfront_fragments() {
        mem.replace_file(f.clone());
        rel.replace_file(f);
    }
    link_contracts(&mut mem);
    link_contracts(&mut rel);
    (mem, rel)
}

fn used_params(q: &str) -> BTreeMap<String, Value> {
    params().into_iter().filter(|(k, _)| q.contains(&format!("${k}"))).collect()
}

#[test]
fn every_documented_query_runs_and_returns_rows() {
    let (_, rel) = graph();
    let qs = blocks();
    assert!(qs.len() >= 8, "found {} cypher blocks", qs.len());
    // Schema statements (the Aura vector index) are not read queries.
    for q in qs.iter().filter(|q| !q.trim_start().starts_with("CREATE")) {
        let rows = rel.run(q, used_params(q)).unwrap_or_else(|e| panic!("query failed:\n{q}\n{e}"));
        assert!(!rows.is_empty(), "query returned no rows:\n{q}");
    }
}

#[test]
fn documented_blast_radius_equals_engine() {
    let (mem, rel) = graph();
    let q = blocks().into_iter().find(|b| b.contains("best[0] AS confidence")).expect("blast radius block");
    let rows = rel.run(&q, used_params(&q)).unwrap();
    let mut cypher: Vec<(String, i64)> = rows
        .iter()
        .map(|r| {
            let name = match &r[1] {
                Value::String(s) => s.to_string(),
                v => panic!("{v:?}"),
            };
            let c = match &r[4] {
                Value::Float(f) => *f,
                v => panic!("{v:?}"),
            };
            (name, (c * 1e6).round() as i64)
        })
        .collect();
    let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
    // Same floor as the documented `$min`.
    let mut engine: Vec<(String, i64)> = blast_radius(&mem, &[seed], &ImpactPolicy { min_confidence: 0.5, ..Default::default() })
        .hits
        .iter()
        .map(|h| (h.node.qualified_name.clone(), (h.confidence * 1e6).round() as i64))
        .collect();
    cypher.sort();
    engine.sort();
    assert_eq!(cypher, engine);
}

#[test]
fn naming_drift_query_finds_the_camel_case_field() {
    let (_, rel) = graph();
    let q = blocks().into_iter().find(|b| b.contains("'heuristic'")).unwrap();
    let rows = rel.run(&q, BTreeMap::new()).unwrap();
    let flat = format!("{rows:?}");
    assert!(flat.contains("customerId") && flat.contains("CustomerID"), "{flat}");
}
