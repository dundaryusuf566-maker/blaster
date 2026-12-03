//! `blaster contracts <REPO>`: every cross-service link Blaster made, with the
//! source location of both sides and the evidence, so a person can check it.
//!
//!   blaster contracts <REPO> [--store graph.rl] [--format md|tsv]
//!                            [--sample N] [--seed S] [--only links|bridges]
//!
//! Two kinds of claims are listed:
//! - **links**: code attached to a contract (serves / calls an endpoint or rpc,
//!   publishes / consumes a topic, carries a payload type);
//! - **bridges**: field ↔ field matches across services (`MAPS_TO`).
//!
//! `--sample N` picks N of each kind with a fixed seed, which is how the
//! precision audit in the README was drawn.

use blaster_core::model::{Edge, EdgeKind, Node, NodeKind};
use blaster_core::store::GraphStore;

use crate::{flag, open_engine};

pub struct Claim {
    pub kind: &'static str,
    pub confidence: &'static str,
    pub contract: String,
    pub a: String,
    pub b: String,
    pub evidence: String,
}

fn place(n: &Node) -> String {
    let at = match (&n.file, &n.span) {
        (Some(f), Some(s)) => format!("{f}:{}", s.start_line),
        (Some(f), None) => f.clone(),
        _ => "-".into(),
    };
    format!("{} {} `{}` ({at})", n.service, n.lang.as_str(), n.qualified_name)
}

fn role(k: EdgeKind) -> &'static str {
    match k {
        EdgeKind::Exposes => "serves",
        EdgeKind::Requests => "calls",
        EdgeKind::Publishes => "publishes",
        EdgeKind::Subscribes => "consumes",
        EdgeKind::Payload => "payload",
        _ => "other",
    }
}

/// All claims in a stable order: links by contract, then bridges.
pub fn claims<S: GraphStore + ?Sized>(store: &S) -> (Vec<Claim>, Vec<Claim>) {
    let mut links = Vec::new();
    let mut contracts = store.nodes_of_kind(NodeKind::Endpoint);
    contracts.extend(store.nodes_of_kind(NodeKind::Topic));
    contracts.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    for c in &contracts {
        let mut es: Vec<(Edge, Node)> = Vec::new();
        for e in store.incoming(c.id) {
            if matches!(e.kind, EdgeKind::Exposes | EdgeKind::Requests | EdgeKind::Publishes | EdgeKind::Subscribes) {
                if let Some(n) = store.node(e.src) {
                    es.push((e, n));
                }
            }
        }
        for e in store.outgoing(c.id) {
            if e.kind == EdgeKind::Payload {
                if let Some(n) = store.node(e.dst) {
                    es.push((e, n));
                }
            }
        }
        es.sort_by(|(x, a), (y, b)| (role(x.kind), &a.qualified_name, &a.service).cmp(&(role(y.kind), &b.qualified_name, &b.service)));
        for (e, n) in es {
            links.push(Claim {
                kind: role(e.kind),
                confidence: e.confidence.as_str(),
                contract: c.qualified_name.clone(),
                a: place(&n),
                b: String::new(),
                evidence: e.evidence.clone().unwrap_or_default(),
            });
        }
    }
    let mut bridges = Vec::new();
    let mut fields = store.nodes_of_kind(NodeKind::Field);
    fields.sort_by(|a, b| (&a.service, &a.qualified_name).cmp(&(&b.service, &b.qualified_name)));
    for f in &fields {
        for e in store.outgoing(f.id) {
            if e.kind != EdgeKind::MapsTo {
                continue;
            }
            let Some(g) = store.node(e.dst) else { continue };
            let ev = e.evidence.clone().unwrap_or_default();
            let contract = ev.rsplit(" via ").next().unwrap_or("").to_string();
            bridges.push(Claim { kind: "bridge", confidence: e.confidence.as_str(), contract, a: place(f), b: place(&g), evidence: ev });
        }
    }
    (links, bridges)
}

/// Deterministic sample without replacement (xorshift64*), order kept.
pub fn sample<T>(v: Vec<T>, n: usize, seed: u64) -> Vec<T> {
    if n >= v.len() {
        return v;
    }
    let mut idx: Vec<usize> = (0..v.len()).collect();
    let mut s = seed.max(1);
    for i in 0..n {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        let r = s.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let j = i + (r % (v.len() - i) as u64) as usize;
        idx.swap(i, j);
    }
    let mut keep: Vec<usize> = idx[..n].to_vec();
    keep.sort_unstable();
    let mut out = Vec::with_capacity(n);
    let mut it = keep.into_iter().peekable();
    for (i, x) in v.into_iter().enumerate() {
        if it.peek() == Some(&i) {
            out.push(x);
            it.next();
        }
    }
    out
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|")
}

pub fn render(links: &[Claim], bridges: &[Claim], tsv: bool) -> String {
    let mut out = String::new();
    if tsv {
        out.push_str("kind\tconfidence\tcontract\ta\tb\tevidence\n");
        for c in links.iter().chain(bridges) {
            out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\n", c.kind, c.confidence, c.contract, c.a, c.b, c.evidence));
        }
        return out;
    }
    if !links.is_empty() {
        out.push_str(&format!("## Contract links ({})\n\n| # | contract | role | code | confidence | evidence |\n|---|---|---|---|---|---|\n", links.len()));
        for (i, c) in links.iter().enumerate() {
            out.push_str(&format!(
                "| {} | `{}` | {} | {} | {} | {} |\n",
                i + 1,
                md_escape(&c.contract),
                c.kind,
                md_escape(&c.a),
                c.confidence,
                md_escape(&c.evidence)
            ));
        }
        out.push('\n');
    }
    if !bridges.is_empty() {
        out.push_str(&format!("## Field bridges ({})\n\n| # | field | ↔ field | confidence | evidence |\n|---|---|---|---|---|\n", bridges.len()));
        for (i, c) in bridges.iter().enumerate() {
            out.push_str(&format!("| {} | {} | {} | {} | {} |\n", i + 1, md_escape(&c.a), md_escape(&c.b), c.confidence, md_escape(&c.evidence)));
        }
    }
    out
}

pub fn main(args: &[String]) {
    let (eng, _) = open_engine(args);
    let (mut links, mut bridges) = claims(eng.store.graph());
    let total = (links.len(), bridges.len());
    match flag(args, "--only").as_deref() {
        Some("links") => bridges.clear(),
        Some("bridges") => links.clear(),
        _ => {}
    }
    if let Some(n) = flag(args, "--sample").and_then(|s| s.parse::<usize>().ok()) {
        let seed = flag(args, "--seed").and_then(|s| s.parse().ok()).unwrap_or(2026);
        links = sample(links, n, seed);
        bridges = sample(bridges, n, seed ^ 0x9E37_79B9_7F4A_7C15);
    }
    let tsv = flag(args, "--format").as_deref() == Some("tsv");
    if !tsv {
        println!("# Contracts in {}\n\n{} contract links, {} field bridges in total.\n", eng.root.display(), total.0, total.1);
    }
    print!("{}", render(&links, &bridges, tsv));
}

#[cfg(test)]
mod tests {
    use super::sample;

    #[test]
    fn sample_is_deterministic_and_without_replacement() {
        let v: Vec<u32> = (0..100).collect();
        let a = sample(v.clone(), 10, 7);
        let b = sample(v.clone(), 10, 7);
        assert_eq!(a, b);
        assert_eq!(a.len(), 10);
        let mut d = a.clone();
        d.dedup();
        assert_eq!(d.len(), 10);
        assert!(a.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(sample(v.clone(), 200, 7).len(), 100);
    }
}
