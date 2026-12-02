//! Blast-radius computation.
//!
//! Given one or more changed nodes ("seeds"), find every node whose behaviour
//! or compilation may be affected, together with *why* (the path) and *how
//! sure* we are (path confidence).
//!
//! Path confidence is the product of `edge.confidence.weight() ×
//! propagation.factor` along the path. Because every factor is in (0, 1],
//! confidence never increases along a path, so a max-product best-first search
//! (Dijkstra on `-ln(conf)`) yields, for every reachable node, the single most
//! credible explanation. Ties are broken by fewer hops, then by node id, which
//! makes the output fully deterministic – important for tests and for agents
//! that diff answers between runs.

use crate::model::{Edge, EdgeKind, Node, NodeId, NodeKind};
use crate::store::GraphStore;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

/// Path confidence from which a hit must change together with the seed
/// (an exact or contract-level chain); below it, a hit is worth a look.
pub const PRECISE: f64 = 0.8;

#[derive(Debug, Clone)]
pub struct ImpactPolicy {
    /// Stop expanding beyond this many hops.
    pub max_depth: usize,
    /// Do not report (or expand) nodes below this path confidence.
    pub min_confidence: f64,
    /// Report only these node kinds (empty = all). Traversal still passes
    /// through other kinds.
    pub report_kinds: Vec<NodeKind>,
}

impl Default for ImpactPolicy {
    fn default() -> Self {
        Self { max_depth: 12, min_confidence: 0.2, report_kinds: Vec::new() }
    }
}

#[derive(Debug, Clone)]
pub struct Hop {
    pub edge: Edge,
    /// `true` if impact travelled src -> dst, `false` if dst -> src.
    pub forward: bool,
}

#[derive(Debug, Clone)]
pub struct ImpactHit {
    pub node: Node,
    pub depth: usize,
    pub confidence: f64,
    /// Hops from a seed to `node`, in travel order.
    pub path: Vec<Hop>,
}

#[derive(Debug, Clone)]
pub struct ImpactReport {
    pub seeds: Vec<Node>,
    pub hits: Vec<ImpactHit>,
}

impl ImpactReport {
    /// Hits grouped by service, services sorted by their strongest hit.
    pub fn by_service(&self) -> Vec<(String, Vec<&ImpactHit>)> {
        let mut m: BTreeMap<String, Vec<&ImpactHit>> = BTreeMap::new();
        for h in &self.hits {
            let svc = if h.node.service.is_empty() { "<contracts>".to_string() } else { h.node.service.clone() };
            m.entry(svc).or_default().push(h);
        }
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by(|a, b| {
            let ma = a.1.iter().map(|h| h.confidence).fold(0.0, f64::max);
            let mb = b.1.iter().map(|h| h.confidence).fold(0.0, f64::max);
            mb.total_cmp(&ma).then(a.0.cmp(&b.0))
        });
        v
    }

    pub fn hit(&self, qualified_name: &str) -> Option<&ImpactHit> {
        self.hits.iter().find(|h| h.node.qualified_name == qualified_name)
    }
}

#[derive(Debug, Clone, Copy)]
struct Item {
    conf: f64,
    depth: usize,
    id: NodeId,
}

impl PartialEq for Item {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Item {
    // Max-heap: higher confidence first, then shallower, then smaller id.
    fn cmp(&self, o: &Self) -> Ordering {
        self.conf.total_cmp(&o.conf).then_with(|| o.depth.cmp(&self.depth)).then_with(|| o.id.cmp(&self.id))
    }
}

fn better(a: (f64, usize), b: (f64, usize)) -> bool {
    a.0 > b.0 + 1e-12 || ((a.0 - b.0).abs() <= 1e-12 && a.1 < b.1)
}

pub fn blast_radius<S: GraphStore + ?Sized>(store: &S, seeds: &[NodeId], policy: &ImpactPolicy) -> ImpactReport {
    let mut best: HashMap<NodeId, (f64, usize)> = HashMap::new();
    let mut pred: HashMap<NodeId, Hop> = HashMap::new();
    let mut heap = BinaryHeap::new();

    for &s in seeds {
        best.insert(s, (1.0, 0));
        heap.push(Item { conf: 1.0, depth: 0, id: s });
    }

    while let Some(Item { conf, depth, id }) = heap.pop() {
        match best.get(&id) {
            Some(&b) if better(b, (conf, depth)) => continue, // stale entry
            _ => {}
        }
        if depth >= policy.max_depth {
            continue;
        }
        // Collect (neighbour, hop) pairs along which a change at `id` travels.
        let mut steps: Vec<(NodeId, Hop, f64)> = Vec::new();
        for e in store.incoming(id) {
            let p = e.kind.propagation();
            if p.to_src {
                let w = e.confidence.weight() * p.factor;
                steps.push((e.src, Hop { edge: e, forward: false }, w));
            }
        }
        for e in store.outgoing(id) {
            let p = e.kind.propagation();
            if p.to_dst {
                let w = e.confidence.weight() * p.factor;
                steps.push((e.dst, Hop { edge: e, forward: true }, w));
            }
        }
        for (next, hop, w) in steps {
            let nc = conf * w;
            let nd = depth + 1;
            if nc < policy.min_confidence {
                continue;
            }
            let improves = best.get(&next).is_none_or(|&b| better((nc, nd), b));
            if improves {
                best.insert(next, (nc, nd));
                pred.insert(next, hop);
                heap.push(Item { conf: nc, depth: nd, id: next });
            }
        }
    }

    let seed_set: std::collections::HashSet<NodeId> = seeds.iter().copied().collect();
    let mut hits: Vec<ImpactHit> = best
        .iter()
        .filter(|(id, _)| !seed_set.contains(id))
        .filter_map(|(&id, &(confidence, depth))| {
            let node = store.node(id)?;
            if !policy.report_kinds.is_empty() && !policy.report_kinds.contains(&node.kind) {
                return None;
            }
            Some(ImpactHit { path: reconstruct(&pred, id, &seed_set), node, depth, confidence })
        })
        .collect();
    hits.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then(a.depth.cmp(&b.depth))
            .then(a.node.qualified_name.cmp(&b.node.qualified_name))
            .then(a.node.id.cmp(&b.node.id))
    });

    ImpactReport { seeds: seeds.iter().filter_map(|&s| store.node(s)).collect(), hits }
}

fn reconstruct(pred: &HashMap<NodeId, Hop>, mut id: NodeId, seeds: &std::collections::HashSet<NodeId>) -> Vec<Hop> {
    let mut path = Vec::new();
    while !seeds.contains(&id) {
        let Some(h) = pred.get(&id) else { break };
        path.push(h.clone());
        id = if h.forward { h.edge.src } else { h.edge.dst };
        if path.len() > 10_000 {
            break; // defensive: corrupt predecessor chain
        }
    }
    path.reverse();
    path
}

/// Render a path as `A -CALLS-> B <-REQUESTS- C` for humans and agents.
pub fn render_path<S: GraphStore + ?Sized>(store: &S, path: &[Hop]) -> String {
    let name = |id| store.node(id).map(|n| n.label()).unwrap_or_else(|| format!("{id}"));
    let Some(first) = path.first() else { return String::new() };
    let mut s = name(if first.forward { first.edge.src } else { first.edge.dst });
    for h in path {
        let rel = h.edge.kind.rel_type();
        if h.forward {
            s.push_str(&format!(" -[{rel}]-> {}", name(h.edge.dst)));
        } else {
            s.push_str(&format!(" <-[{rel}]- {}", name(h.edge.src)));
        }
    }
    s
}

/// Edge kinds that can carry impact at all (for backend query generation).
pub fn propagating_kinds() -> Vec<EdgeKind> {
    EdgeKind::ALL
        .into_iter()
        .filter(|k| {
            let p = k.propagation();
            p.to_src || p.to_dst
        })
        .collect()
}
