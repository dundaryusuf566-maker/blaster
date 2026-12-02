//! Contract normalisation and the cross-language linker.
//!
//! Services written in different languages never call each other directly;
//! they share *contracts*: an HTTP route, a topic name, and the field names of
//! the payload on the wire. Extractors emit language-neutral `Endpoint` and
//! `Topic` nodes keyed by a normalised contract string, plus `PAYLOAD` edges to
//! the language-native type each side uses. The linker then pairs the fields of
//! those types by wire name and emits `MAPS_TO` edges – the bridges that let a
//! change in a Go struct field reach a TypeScript component.

use crate::model::{Confidence, Edge, EdgeKind, Lang, Node, NodeKind};
use crate::store::{in_of_kind, out_of_kind, GraphStore, ReplaceStats};
use std::collections::BTreeMap;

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
    let (wa, wb) = (a.wire_name(), b.wire_name());
    if wa == wb {
        return Some((Confidence::Contract, format!("wire name `{wa}`")));
    }
    if fold_name(wa) == fold_name(wb) && !fold_name(wa).is_empty() {
        // Protobuf code generators map `user_id` to `userId` / `UserId`
        // deterministically: that is the contract, not a guess.
        if a.lang == Lang::Proto || b.lang == Lang::Proto {
            return Some((Confidence::Contract, format!("protobuf field `{wa}` ~ `{wb}`")));
        }
        return Some((Confidence::Heuristic, format!("`{wa}` ~ `{wb}` (naming convention)")));
    }
    None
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
    let mut out: BTreeMap<(u64, u64), Edge> = BTreeMap::new();
    let contracts = store.nodes_of_kind(NodeKind::Endpoint).into_iter().chain(store.nodes_of_kind(NodeKind::Topic));

    for c in contracts {
        // Every type carried by this contract, from any service/language.
        // Keep the edge confidence: a bridge is never more certain than the
        // weakest evidence that both types really travel on this contract.
        let mut payloads: Vec<(Node, Confidence)> =
            out_of_kind(store, c.id, EdgeKind::Payload).into_iter().filter_map(|e| store.node(e.dst).map(|n| (n, e.confidence))).collect();
        payloads.sort_by_key(|(n, c)| (n.id, *c));
        payloads.dedup_by_key(|(n, _)| n.id);

        for i in 0..payloads.len() {
            for j in (i + 1)..payloads.len() {
                let ((ta, ca), (tb, cb)) = (&payloads[i], &payloads[j]);
                let payload_conf = (*ca).max(*cb);
                // Same language + same service = same type seen twice; not a bridge.
                if ta.lang == tb.lang && ta.service == tb.service {
                    continue;
                }
                let fa = fields_of(store, ta);
                let fb = fields_of(store, tb);
                for a in &fa {
                    // Prefer an exact wire match over a heuristic one.
                    let best = fb.iter().filter_map(|b| match_fields(a, b).map(|(c, why)| (c, why, b))).min_by_key(|(c, _, _)| *c);
                    if let Some((field_conf, why, b)) = best {
                        // Ord on Confidence: Exact < Contract < ... ; max = weakest.
                        let conf = field_conf.max(payload_conf);
                        let (s, d) = if a.id < b.id { (a, b) } else { (b, a) };
                        let key = (s.id.0, d.id.0);
                        let e = Edge::new(s.id, d.id, EdgeKind::MapsTo, conf, LINKER_OWNER).with_evidence(format!("{} via {}", why, c.qualified_name));
                        // Keep the strongest evidence if several contracts agree.
                        match out.get(&key) {
                            Some(old) if old.confidence <= e.confidence => {}
                            _ => {
                                out.insert(key, e);
                            }
                        }
                    }
                }
            }
        }
    }
    out.into_values().collect()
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
