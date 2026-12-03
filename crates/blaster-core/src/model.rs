//! Universal Code Property Graph (CPG) schema.
//!
//! The schema is deliberately small and language-agnostic. Every language
//! extractor maps its syntax onto these node and edge kinds; everything that is
//! language specific goes into `props`.
//!
//! ## Edge direction convention
//! `A -[K]-> B` reads "A *uses / depends on* B" for every kind except
//! `EXPOSES` and `PUBLISHES`, where the source *produces* the target. How a
//! change propagates along each kind is defined once in
//! [`EdgeKind::propagation`], so the traversal engine stays generic.

use crate::id::fnv1a;
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lang {
    Go,
    TypeScript,
    Python,
    Rust,
    Java,
    Kotlin,
    CSharp,
    Proto,
    /// Language-neutral contract nodes (endpoints, topics).
    Contract,
}

impl Lang {
    pub fn as_str(&self) -> &'static str {
        match self {
            Lang::Go => "go",
            Lang::TypeScript => "typescript",
            Lang::Python => "python",
            Lang::Rust => "rust",
            Lang::Java => "java",
            Lang::Kotlin => "kotlin",
            Lang::CSharp => "csharp",
            Lang::Proto => "proto",
            Lang::Contract => "contract",
        }
    }

    pub fn parse(s: &str) -> Option<Lang> {
        Some(match s {
            "go" => Lang::Go,
            "typescript" | "ts" | "tsx" => Lang::TypeScript,
            "python" | "py" => Lang::Python,
            "rust" | "rs" => Lang::Rust,
            "java" => Lang::Java,
            "kotlin" | "kt" => Lang::Kotlin,
            "csharp" | "cs" => Lang::CSharp,
            "proto" => Lang::Proto,
            "contract" => Lang::Contract,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeKind {
    Service,
    File,
    Function,
    Method,
    /// struct / class / interface / dataclass / message
    Type,
    Field,
    /// HTTP / RPC endpoint, shared between server and clients.
    Endpoint,
    /// Message channel (Kafka topic, queue, pub/sub subject).
    Topic,
}

impl NodeKind {
    pub const ALL: [NodeKind; 8] =
        [NodeKind::Service, NodeKind::File, NodeKind::Function, NodeKind::Method, NodeKind::Type, NodeKind::Field, NodeKind::Endpoint, NodeKind::Topic];

    pub fn from_label(s: &str) -> Option<NodeKind> {
        NodeKind::ALL.into_iter().find(|k| k.label() == s)
    }

    /// Graph label used by storage backends.
    pub fn label(&self) -> &'static str {
        match self {
            NodeKind::Service => "Service",
            NodeKind::File => "File",
            NodeKind::Function => "Function",
            NodeKind::Method => "Method",
            NodeKind::Type => "Type",
            NodeKind::Field => "Field",
            NodeKind::Endpoint => "Endpoint",
            NodeKind::Topic => "Topic",
        }
    }

    pub fn is_contract(&self) -> bool {
        matches!(self, NodeKind::Endpoint | NodeKind::Topic)
    }

    pub fn is_callable(&self) -> bool {
        matches!(self, NodeKind::Function | NodeKind::Method)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeKind {
    /// Structural containment (service ⊃ file ⊃ function). Never propagates impact.
    Contains,
    /// caller -> callee
    Calls,
    /// code -> field / variable it reads or writes
    References,
    /// code -> type it mentions (param, return, local, generic arg)
    UsesType,
    /// type -> its field
    HasField,
    /// handler -> endpoint it serves
    Exposes,
    /// client code -> endpoint it calls
    Requests,
    /// endpoint/topic -> payload type carried on the wire
    Payload,
    /// producer code -> topic
    Publishes,
    /// consumer code -> topic
    Subscribes,
    /// field <-> field that share a wire contract (cross-language bridge)
    MapsTo,
}

/// How a change on one endpoint of an edge reaches the other.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Propagation {
    /// A change to `dst` impacts `src`.
    pub to_src: bool,
    /// A change to `src` impacts `dst`.
    pub to_dst: bool,
    /// Multiplier applied on top of the edge confidence. Used to mark
    /// coarse-grained hops (e.g. "a field changed, so the whole owning type
    /// is suspect") as less certain than precise ones.
    pub factor: f64,
}

impl EdgeKind {
    pub const ALL: [EdgeKind; 11] = [
        EdgeKind::Contains,
        EdgeKind::Calls,
        EdgeKind::References,
        EdgeKind::UsesType,
        EdgeKind::HasField,
        EdgeKind::Exposes,
        EdgeKind::Requests,
        EdgeKind::Payload,
        EdgeKind::Publishes,
        EdgeKind::Subscribes,
        EdgeKind::MapsTo,
    ];

    pub fn from_rel_type(s: &str) -> Option<EdgeKind> {
        EdgeKind::ALL.into_iter().find(|k| k.rel_type() == s)
    }

    /// Relationship type used by storage backends.
    pub fn rel_type(&self) -> &'static str {
        match self {
            EdgeKind::Contains => "CONTAINS",
            EdgeKind::Calls => "CALLS",
            EdgeKind::References => "REFERENCES",
            EdgeKind::UsesType => "USES_TYPE",
            EdgeKind::HasField => "HAS_FIELD",
            EdgeKind::Exposes => "EXPOSES",
            EdgeKind::Requests => "REQUESTS",
            EdgeKind::Payload => "PAYLOAD",
            EdgeKind::Publishes => "PUBLISHES",
            EdgeKind::Subscribes => "SUBSCRIBES",
            EdgeKind::MapsTo => "MAPS_TO",
        }
    }

    /// Single source of truth for impact semantics.
    pub fn propagation(&self) -> Propagation {
        let p = |to_src, to_dst, factor| Propagation { to_src, to_dst, factor };
        match self {
            EdgeKind::Contains => p(false, false, 0.0),
            EdgeKind::Calls | EdgeKind::References | EdgeKind::UsesType => p(true, false, 1.0),
            // Changing a field makes the owning type suspect, but most users of
            // the type never touch that field: coarse hop, halved confidence.
            EdgeKind::HasField => p(true, false, 0.5),
            // Handler behaviour defines the endpoint; endpoint shape defines clients.
            EdgeKind::Exposes => p(false, true, 1.0),
            EdgeKind::Requests => p(true, false, 1.0),
            // Payload type changes the wire shape of the endpoint/topic (coarse).
            EdgeKind::Payload => p(true, false, 0.5),
            EdgeKind::Publishes => p(false, true, 1.0),
            EdgeKind::Subscribes => p(true, false, 1.0),
            EdgeKind::MapsTo => p(true, true, 1.0),
        }
    }
}

/// How sure we are that an edge exists at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Confidence {
    /// Resolved through imports / types within one language.
    Exact,
    /// Matched through an explicit wire contract (json tag, proto field, route).
    Contract,
    /// Matched by naming convention (snake_case vs camelCase, path shape).
    Heuristic,
    /// Suggested by embedding similarity only.
    Semantic,
}

impl Confidence {
    pub fn weight(&self) -> f64 {
        match self {
            Confidence::Exact => 1.0,
            Confidence::Contract => 0.9,
            Confidence::Heuristic => 0.6,
            Confidence::Semantic => 0.35,
        }
    }

    pub fn parse(s: &str) -> Option<Confidence> {
        [Confidence::Exact, Confidence::Contract, Confidence::Heuristic, Confidence::Semantic].into_iter().find(|c| c.as_str() == s)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Confidence::Exact => "exact",
            Confidence::Contract => "contract",
            Confidence::Heuristic => "heuristic",
            Confidence::Semantic => "semantic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u64);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl NodeId {
    /// Identity of a code entity. Deliberately excludes the file path so that a
    /// function moved between files of the same package keeps its ID and all
    /// incoming edges survive the move.
    pub fn code(kind: NodeKind, lang: Lang, service: &str, qualified_name: &str) -> NodeId {
        NodeId(fnv1a(&[kind.label(), lang.as_str(), service, qualified_name]))
    }

    /// Identity of a contract node. Shared by every service and language that
    /// speaks the contract, which is what makes cross-language linking possible.
    pub fn contract(kind: NodeKind, key: &str) -> NodeId {
        NodeId(fnv1a(&[kind.label(), "contract", key]))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Span {
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub lang: Lang,
    pub service: String,
    /// Short display name (`GetOrder`, `total_cents`).
    pub name: String,
    /// Fully qualified, language-native name (`orders.GetOrder`, `Order.total_cents`).
    pub qualified_name: String,
    /// Owning file (repo-relative). `None` for shared contract nodes.
    pub file: Option<String>,
    pub span: Option<Span>,
    /// Content hash of the node's source text; lets the store skip no-op writes.
    pub fingerprint: u64,
    pub props: BTreeMap<String, String>,
}

impl Node {
    pub fn code(kind: NodeKind, lang: Lang, service: &str, qualified_name: &str, file: &str) -> Node {
        Node {
            id: NodeId::code(kind, lang, service, qualified_name),
            kind,
            lang,
            service: service.to_string(),
            name: short_name(qualified_name).to_string(),
            qualified_name: qualified_name.to_string(),
            file: Some(file.to_string()),
            span: None,
            fingerprint: 0,
            props: BTreeMap::new(),
        }
    }

    pub fn contract(kind: NodeKind, key: &str) -> Node {
        debug_assert!(kind.is_contract());
        Node {
            id: NodeId::contract(kind, key),
            kind,
            lang: Lang::Contract,
            service: String::new(),
            name: key.to_string(),
            qualified_name: key.to_string(),
            file: None,
            span: None,
            fingerprint: 0,
            props: BTreeMap::new(),
        }
    }

    pub fn with_span(mut self, start_line: u32, end_line: u32) -> Node {
        self.span = Some(Span { start_line, end_line });
        self
    }

    pub fn with_prop(mut self, k: &str, v: &str) -> Node {
        self.props.insert(k.to_string(), v.to_string());
        self
    }

    pub fn with_fingerprint(mut self, source_text: &str) -> Node {
        self.fingerprint = fnv1a(&[source_text]);
        self
    }

    /// Name used on the wire (json tag, proto field name) if known.
    pub fn wire_name(&self) -> &str {
        self.props.get("wire").map(String::as_str).unwrap_or(&self.name)
    }

    /// Fields the serialiser skips (Go unexported / `json:"-"`, serde `skip`,
    /// Java `transient` / `@JsonIgnore`) carry an empty wire name.
    pub fn on_wire(&self) -> bool {
        !self.wire_name().is_empty()
    }

    /// `service:qualified_name` – compact human label.
    pub fn label(&self) -> String {
        if self.service.is_empty() {
            format!("{}:{}", self.kind.label(), self.qualified_name)
        } else {
            format!("{}:{}", self.service, self.qualified_name)
        }
    }
}

fn short_name(qn: &str) -> &str {
    qn.rsplit(['.', ':', '/', '#']).find(|s| !s.is_empty()).unwrap_or(qn)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EdgeKey {
    pub src: NodeId,
    pub dst: NodeId,
    pub kind: EdgeKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub src: NodeId,
    pub dst: NodeId,
    pub kind: EdgeKind,
    pub confidence: Confidence,
    /// Who produced this edge: a file path (extractor) or a pass name such as
    /// `linker`. Re-running the producer replaces exactly its own edges.
    pub owner: String,
    /// Free-text justification shown to agents ("json tag `total_cents`").
    pub evidence: Option<String>,
}

impl Edge {
    pub fn new(src: NodeId, dst: NodeId, kind: EdgeKind, confidence: Confidence, owner: &str) -> Edge {
        Edge { src, dst, kind, confidence, owner: owner.to_string(), evidence: None }
    }

    pub fn exact(src: NodeId, dst: NodeId, kind: EdgeKind, owner: &str) -> Edge {
        Edge::new(src, dst, kind, Confidence::Exact, owner)
    }

    pub fn with_evidence(mut self, e: impl Into<String>) -> Edge {
        self.evidence = Some(e.into());
        self
    }

    pub fn key(&self) -> EdgeKey {
        EdgeKey { src: self.src, dst: self.dst, kind: self.kind }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        assert_eq!(short_name("orders.GetOrder"), "GetOrder");
        assert_eq!(short_name("worker::billing::charge"), "charge");
        assert_eq!(short_name("src/api.ts#fetchOrder"), "fetchOrder");
        assert_eq!(short_name("plain"), "plain");
    }

    #[test]
    fn id_ignores_file_path() {
        let a = Node::code(NodeKind::Function, Lang::Go, "orders", "orders.GetOrder", "a.go");
        let b = Node::code(NodeKind::Function, Lang::Go, "orders", "orders.GetOrder", "b.go");
        assert_eq!(a.id, b.id);
    }

    #[test]
    fn id_separates_languages_and_services() {
        let go = NodeId::code(NodeKind::Type, Lang::Go, "orders", "Order");
        let ts = NodeId::code(NodeKind::Type, Lang::TypeScript, "orders", "Order");
        let other = NodeId::code(NodeKind::Type, Lang::Go, "billing", "Order");
        assert_ne!(go, ts);
        assert_ne!(go, other);
    }

    #[test]
    fn contract_ids_are_shared() {
        assert_eq!(NodeId::contract(NodeKind::Topic, "orders.created"), Node::contract(NodeKind::Topic, "orders.created").id);
    }

    #[test]
    fn contains_never_propagates() {
        let p = EdgeKind::Contains.propagation();
        assert!(!p.to_src && !p.to_dst);
    }

    #[test]
    fn every_edge_kind_has_rel_type() {
        for k in EdgeKind::ALL {
            assert!(k.rel_type().chars().all(|c| c.is_ascii_uppercase() || c == '_'));
        }
    }

    #[test]
    fn names_round_trip() {
        for k in NodeKind::ALL {
            assert_eq!(NodeKind::from_label(k.label()), Some(k));
        }
        for k in EdgeKind::ALL {
            assert_eq!(EdgeKind::from_rel_type(k.rel_type()), Some(k));
        }
        for c in [Confidence::Exact, Confidence::Contract, Confidence::Heuristic, Confidence::Semantic] {
            assert_eq!(Confidence::parse(c.as_str()), Some(c));
        }
        for l in ["go", "typescript", "python", "rust", "java", "csharp", "proto", "contract"] {
            assert_eq!(Lang::parse(l).unwrap().as_str(), l);
        }
    }
}
