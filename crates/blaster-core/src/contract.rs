//! Contract normalisation and the cross-language linker.
//!
//! Services written in different languages never call each other directly;
//! they share *contracts*: an HTTP route, a topic name, and the field names of
//! the payload on the wire. Extractors emit language-neutral `Endpoint` and
//! `Topic` nodes keyed by a normalised contract string, plus `PAYLOAD` edges to
//! the language-native type each side uses. The linker then pairs the fields of
//! those types by wire name and emits `MAPS_TO` edges – the bridges that let a
//! change in a Go struct field reach a TypeScript component.

use crate::model::{Confidence, Edge, EdgeKey, EdgeKind, Lang, Node, NodeId, NodeKind};
use crate::store::{in_of_kind, out_of_kind, GraphStore, ReplaceStats};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub const LINKER_OWNER: &str = "pass:contract-linker";

/// Normalise an HTTP route so that every framework's placeholder syntax
/// (`:id`, `{id}`, `${id}`, `<id>`, `<int:id>`) collapses to `{}`, the method
/// is upper-cased, trailing slashes and query strings are dropped.
///
/// ```
/// use blaster_core::contract::endpoint_key;
/// assert_eq!(endpoint_key("get", "/api/orders/:id/"), "GET /api/orders/{}");
/// assert_eq!(endpoint_key("GET", "/api/orders/${orderId}?full=1"), "GET /api/orders/{}");
/// ```
pub fn endpoint_key(method: &str, path: &str) -> String {
    let path = path.split('?').next().unwrap_or("");
    let segs: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let is_param = s.starts_with(':')
                || (s.starts_with('[') && s.ends_with(']')) // Next.js [id], [...slug]
                || (s.starts_with('{') && s.ends_with('}'))
                || (s.starts_with("${") && s.ends_with('}'))
                || (s.starts_with('<') && s.ends_with('>'));
            if is_param {
                "{}".to_string()
            } else {
                s.to_string()
            }
        })
        .collect();
    format!("{} /{}", method.trim().to_ascii_uppercase(), segs.join("/"))
}

/// Topic names are case-insensitive in practice and often namespaced with
/// either `.` or `/`; normalise to lower-case dotted form.
pub fn topic_key(name: &str) -> String {
    name.trim().trim_matches('/').replace('/', ".").to_ascii_lowercase()
}

/// Fold a field name to a convention-free key: `totalCents`, `total_cents`,
/// `Total-Cents` all become `totalcents`.
pub fn fold_name(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// Decide whether two payload fields refer to the same wire field.
pub fn match_fields(a: &Node, b: &Node) -> Option<(Confidence, String)> {
    if !a.on_wire() || !b.on_wire() {
        return None;
    }
    let (wa, wb) = (a.wire_name(), b.wire_name());
    if wa == wb {
        return Some((Confidence::Contract, format!("wire name `{wa}`")));
    }
    if fold_name(wa) == fold_name(wb) && !fold_name(wa).is_empty() {
        // Protobuf code generators map `user_id` to `userId` / `UserId`
        // deterministically: that is the contract, not a guess.
        if a.lang == Lang::Proto || b.lang == Lang::Proto || (generated(a) && generated(b)) {
            return Some((Confidence::Contract, format!("protobuf field `{wa}` ~ `{wb}`")));
        }
        return Some((Confidence::Heuristic, format!("`{wa}` ~ `{wb}` (naming convention)")));
    }
    None
}

/// Code emitted by a protobuf generator (marked by the extractor).
fn generated(n: &Node) -> bool {
    n.props.contains_key("generated")
}

/// Re-derive every `MAPS_TO` bridge from the current graph and atomically swap
/// them in. Runs in O(Σ fields² per contract), which is tiny in practice
/// (payloads have tens of fields) and only needs to run when a file that
/// touches a contract changed.
pub fn link_contracts<S: GraphStore + ?Sized>(store: &mut S) -> ReplaceStats {
    let edges = derive_bridges(&*store);
    store.replace_owned_edges(LINKER_OWNER, edges)
}

pub fn derive_bridges<S: GraphStore + ?Sized>(store: &S) -> Vec<Edge> {
    let contracts = store.nodes_of_kind(NodeKind::Endpoint).into_iter().chain(store.nodes_of_kind(NodeKind::Topic));
    merge(contracts.flat_map(|c| bridges_for(store, &c)))
}

/// How deep bridges follow nested payload types (`order.address.zip_code`).
const NESTED_DEPTH: usize = 3;

/// Bridges contributed by one contract: fields of every pair of payload types
/// (from different services or languages) matched by wire name, and then the
/// fields of the types those matched fields carry (nested objects, list
/// elements), down to [`NESTED_DEPTH`].
fn bridges_for<S: GraphStore + ?Sized>(store: &S, c: &Node) -> Vec<Edge> {
    let mut out = Vec::new();
    // Every type carried by this contract, from any service/language.
    // Keep the edge confidence: a bridge is never more certain than the
    // weakest evidence that both types really travel on this contract.
    let mut payloads: Vec<(Node, Confidence)> =
        out_of_kind(store, c.id, EdgeKind::Payload).into_iter().filter_map(|e| store.node(e.dst).map(|n| (n, e.confidence))).collect();
    payloads.sort_by_key(|(n, c)| (n.id, *c));
    payloads.dedup_by_key(|(n, _)| n.id);
    let mut seen: HashSet<(NodeId, NodeId)> = HashSet::new();
    for i in 0..payloads.len() {
        for j in (i + 1)..payloads.len() {
            let ((ta, ca), (tb, cb)) = (&payloads[i], &payloads[j]);
            match_types(store, c, ta, tb, (*ca).max(*cb), "", 0, &mut seen, &mut out);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn match_types<S: GraphStore + ?Sized>(
    store: &S,
    c: &Node,
    ta: &Node,
    tb: &Node,
    outer: Confidence,
    path: &str,
    depth: usize,
    seen: &mut HashSet<(NodeId, NodeId)>,
    out: &mut Vec<Edge>,
) {
    // Same language + same service = same type seen twice; not a bridge.
    if ta.id == tb.id || (ta.lang == tb.lang && ta.service == tb.service) {
        return;
    }
    let key = if ta.id < tb.id { (ta.id, tb.id) } else { (tb.id, ta.id) };
    if !seen.insert(key) {
        return;
    }
    let fb = fields_of(store, tb);
    for a in fields_of(store, ta) {
        // Prefer an exact wire match over a heuristic one.
        let best = fb.iter().filter_map(|b| match_fields(&a, b).map(|(c, why)| (c, why, b))).min_by_key(|(c, _, _)| *c);
        let Some((field_conf, why, b)) = best else { continue };
        // Ord on Confidence: Exact < Contract < ... ; max = weakest.
        let conf = field_conf.max(outer);
        let (s, d) = if a.id < b.id { (&a, b) } else { (b, &a) };
        let evidence = if path.is_empty() { format!("{why} via {}", c.qualified_name) } else { format!("{why} in `{path}` via {}", c.qualified_name) };
        out.push(Edge::new(s.id, d.id, EdgeKind::MapsTo, conf, LINKER_OWNER).with_evidence(evidence));
        if depth + 1 < NESTED_DEPTH {
            let inner = if path.is_empty() { a.wire_name().to_string() } else { format!("{path}.{}", a.wire_name()) };
            for xa in field_types(store, &a) {
                for xb in field_types(store, b) {
                    match_types(store, c, &xa, &xb, conf, &inner, depth + 1, seen, out);
                }
            }
        }
    }
}

/// Types with fields that a field carries (its type or element type).
fn field_types<S: GraphStore + ?Sized>(store: &S, f: &Node) -> Vec<Node> {
    out_of_kind(store, f.id, EdgeKind::UsesType)
        .into_iter()
        .filter_map(|e| store.node(e.dst).map(|n| (n.id, n)))
        .filter(|(_, t)| t.kind == NodeKind::Type && !out_of_kind(store, t.id, EdgeKind::HasField).is_empty())
        .collect::<BTreeMap<NodeId, Node>>()
        .into_values()
        .collect()
}

/// Which of several bridges for the same field pair is reported: the
/// strongest confidence, then a direct match over one found inside a nested
/// payload, then the smallest evidence text (so the result never depends on
/// contract order).
fn rank(e: &Edge) -> (Confidence, bool, &Option<String>) {
    (e.confidence, e.evidence.as_deref().is_some_and(|ev| ev.contains(" in `")), &e.evidence)
}

/// One bridge per field pair: the strongest evidence wins, ties go to the
/// smallest evidence text, so the result does not depend on contract order.
fn merge(edges: impl IntoIterator<Item = Edge>) -> Vec<Edge> {
    let mut out: BTreeMap<(u64, u64), Edge> = BTreeMap::new();
    for e in edges {
        let key = (e.src.0, e.dst.0);
        match out.get(&key) {
            Some(old) if rank(old) <= rank(&e) => {}
            _ => {
                out.insert(key, e);
            }
        }
    }
    out.into_values().collect()
}

/// Incremental linker: remembers each contract's bridges and which contracts
/// propose each field pair, so a change re-derives only the contracts it can
/// affect (see [`Linker::affected`]) and returns only the bridges that changed.
/// The resulting set is identical to [`derive_bridges`] on the same graph.
#[derive(Debug, Default)]
pub struct Linker {
    per_contract: HashMap<NodeId, HashMap<(u64, u64), Edge>>,
    /// field pair -> contracts proposing a bridge for it
    by_pair: HashMap<(u64, u64), BTreeSet<NodeId>>,
    /// current winner per field pair
    merged: HashMap<(u64, u64), Edge>,
}

impl Linker {
    /// Derive every contract from scratch; returns the full bridge set.
    pub fn rebuild<S: GraphStore + ?Sized>(&mut self, store: &S) -> Vec<Edge> {
        *self = Linker::default();
        let all: BTreeSet<NodeId> = store.nodes_of_kind(NodeKind::Endpoint).into_iter().chain(store.nodes_of_kind(NodeKind::Topic)).map(|c| c.id).collect();
        self.update(store, &all);
        let mut v: Vec<Edge> = self.merged.values().cloned().collect();
        v.sort_by_key(|e| (e.src.0, e.dst.0));
        v
    }

    /// Re-derive `contracts` (dropping ones that no longer exist). Returns the
    /// bridges to write and the bridges to delete.
    pub fn update<S: GraphStore + ?Sized>(&mut self, store: &S, contracts: &BTreeSet<NodeId>) -> (Vec<Edge>, Vec<EdgeKey>) {
        let mut dirty: BTreeSet<(u64, u64)> = BTreeSet::new();
        for id in contracts {
            if let Some(old) = self.per_contract.remove(id) {
                for k in old.keys() {
                    if let Some(set) = self.by_pair.get_mut(k) {
                        set.remove(id);
                        if set.is_empty() {
                            self.by_pair.remove(k);
                        }
                    }
                    dirty.insert(*k);
                }
            }
            let Some(c) = store.node(*id).filter(|n| n.kind.is_contract()) else { continue };
            let mut mine: HashMap<(u64, u64), Edge> = HashMap::new();
            for e in bridges_for(store, &c) {
                let k = (e.src.0, e.dst.0);
                match mine.get(&k) {
                    Some(old) if rank(old) <= rank(&e) => {}
                    _ => {
                        mine.insert(k, e);
                    }
                }
            }
            for k in mine.keys() {
                self.by_pair.entry(*k).or_default().insert(*id);
                dirty.insert(*k);
            }
            self.per_contract.insert(*id, mine);
        }
        let (mut put, mut drop) = (Vec::new(), Vec::new());
        for k in dirty {
            let best = self
                .by_pair
                .get(&k)
                .and_then(|cs| cs.iter().filter_map(|c| self.per_contract.get(c).and_then(|m| m.get(&k))).min_by(|a, b| rank(a).cmp(&rank(b))));
            match (best.cloned(), self.merged.get(&k)) {
                (Some(e), Some(old)) if *old == e => {}
                (Some(e), _) => {
                    self.merged.insert(k, e.clone());
                    put.push(e);
                }
                (None, Some(old)) => {
                    drop.push(old.key());
                    self.merged.remove(&k);
                }
                (None, None) => {}
            }
        }
        (put, drop)
    }

    /// The current bridge set (sorted), as [`derive_bridges`] would return it.
    pub fn bridges(&self) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.merged.values().cloned().collect();
        v.sort_by_key(|e| (e.src.0, e.dst.0));
        v
    }

    /// Contracts whose bridges can depend on `nodes`: the nodes that are
    /// contracts, contracts carrying a node that is a type, and contracts
    /// carrying the type that owns a node that is a field. Call it on the
    /// graph before *and* after a change and re-derive the union.
    pub fn affected<S: GraphStore + ?Sized>(store: &S, nodes: impl IntoIterator<Item = NodeId>) -> BTreeSet<NodeId> {
        let mut out = BTreeSet::new();
        for id in nodes {
            let Some(n) = store.node(id) else { continue };
            match n.kind {
                k if k.is_contract() => {
                    out.insert(id);
                }
                NodeKind::Type => carriers(store, id, &mut out),
                NodeKind::Field => {
                    for owner in in_of_kind(store, id, EdgeKind::HasField) {
                        carriers(store, owner.src, &mut out);
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Contracts carrying type `t`, directly or nested inside another payload
/// type (up to [`NESTED_DEPTH`] levels of fields).
fn carriers<S: GraphStore + ?Sized>(store: &S, t: NodeId, out: &mut BTreeSet<NodeId>) {
    let mut level = vec![t];
    let mut seen: HashSet<NodeId> = HashSet::from([t]);
    for _ in 0..NESTED_DEPTH {
        let mut next = Vec::new();
        for ty in level {
            out.extend(in_of_kind(store, ty, EdgeKind::Payload).into_iter().map(|e| e.src));
            for user in in_of_kind(store, ty, EdgeKind::UsesType) {
                if store.node(user.src).is_some_and(|f| f.kind == NodeKind::Field) {
                    for owner in in_of_kind(store, user.src, EdgeKind::HasField) {
                        if seen.insert(owner.src) {
                            next.push(owner.src);
                        }
                    }
                }
            }
        }
        level = next;
    }
}

fn fields_of<S: GraphStore + ?Sized>(store: &S, t: &Node) -> Vec<Node> {
    out_of_kind(store, t.id, EdgeKind::HasField).into_iter().filter_map(|e| store.node(e.dst)).collect()
}

/// Contracts that a node participates in directly (for reporting).
pub fn contracts_of<S: GraphStore + ?Sized>(store: &S, n: &Node) -> Vec<Node> {
    let mut v: Vec<Node> = [EdgeKind::Exposes, EdgeKind::Requests, EdgeKind::Publishes, EdgeKind::Subscribes]
        .into_iter()
        .flat_map(|k| out_of_kind(store, n.id, k))
        .chain(in_of_kind(store, n.id, EdgeKind::Payload))
        .filter_map(|e| store.node(if e.kind == EdgeKind::Payload { e.src } else { e.dst }))
        .collect();
    v.sort_by_key(|n| n.id);
    v.dedup_by_key(|n| n.id);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Lang;

    #[test]
    fn route_shapes_converge() {
        let want = "POST /v1/users/{}/orders";
        for (m, p) in [
            ("post", "/v1/users/:uid/orders"),          // express, gin
            ("POST", "/v1/users/{user_id}/orders/"),    // fastapi, openapi, axum
            ("Post", "v1/users/${user.id}/orders"),     // template literal
            ("post", "/v1/users/<int:uid>/orders?x=1"), // flask
            ("POST", "/v1/users/[uid]/orders"),         // next.js
        ] {
            assert_eq!(endpoint_key(m, p), want, "{m} {p}");
        }
    }

    #[test]
    fn topics_normalise() {
        assert_eq!(topic_key("Orders/Created"), "orders.created");
        assert_eq!(topic_key(" orders.created "), "orders.created");
    }

    #[test]
    fn field_matching_levels() {
        let go = Node::code(NodeKind::Field, Lang::Go, "api", "Order.TotalCents", "o.go").with_prop("wire", "total_cents");
        let py = Node::code(NodeKind::Field, Lang::Python, "ml", "OrderEvent.total_cents", "e.py");
        let ts = Node::code(NodeKind::Field, Lang::TypeScript, "web", "Order.totalCents", "o.ts");
        let other = Node::code(NodeKind::Field, Lang::TypeScript, "web", "Order.currency", "o.ts");
        assert_eq!(match_fields(&go, &py).unwrap().0, Confidence::Contract);
        assert_eq!(match_fields(&go, &ts).unwrap().0, Confidence::Heuristic);
        assert!(match_fields(&go, &other).is_none());
    }
}
