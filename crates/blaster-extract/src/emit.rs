//! Collects nodes and edges for one file, de-duplicating as it goes.

use blaster_core::id::fnv1a;
use blaster_core::model::{Confidence, Edge, EdgeKey, EdgeKind, Lang, Node, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeMap, HashSet};

pub struct Emit {
    pub svc: String,
    pub lang: Lang,
    pub file: String,
    nodes: Vec<Node>,
    seen: HashSet<NodeId>,
    edges: BTreeMap<EdgeKey, Edge>,
}

impl Emit {
    pub fn new(svc: &str, lang: Lang, file: &str) -> Emit {
        Emit { svc: svc.to_string(), lang, file: file.to_string(), nodes: vec![], seen: HashSet::new(), edges: BTreeMap::new() }
    }

    pub fn id(&self, kind: NodeKind, qn: &str) -> NodeId {
        NodeId::code(kind, self.lang, &self.svc, qn)
    }

    /// Define a code node owned by this file. `body` feeds the change fingerprint.
    pub fn def(&mut self, kind: NodeKind, qn: &str, start: u32, end: u32, body: &str) -> NodeId {
        let n = Node::code(kind, self.lang, &self.svc, qn, &self.file).with_span(start, end);
        let mut n = n;
        n.fingerprint = fnv1a(&[body]);
        self.push(n)
    }

    pub fn field(&mut self, owner: NodeId, qn: &str, line: u32, wire: Option<&str>, body: &str) -> NodeId {
        self.field_span(owner, qn, line, line, wire, body)
    }

    /// A field whose declaration spans several lines (annotations above it).
    pub fn field_span(&mut self, owner: NodeId, qn: &str, start: u32, end: u32, wire: Option<&str>, body: &str) -> NodeId {
        let mut n = Node::code(NodeKind::Field, self.lang, &self.svc, qn, &self.file).with_span(start, end);
        n.fingerprint = fnv1a(&[body]);
        if let Some(w) = wire {
            n = n.with_prop("wire", w);
        }
        let id = self.push(n);
        self.edge(owner, id, EdgeKind::HasField);
        id
    }

    pub fn contract(&mut self, kind: NodeKind, key: &str) -> NodeId {
        self.push(Node::contract(kind, key))
    }

    /// Set a property on a node this file already defined.
    pub fn mark(&mut self, id: NodeId, key: &str, value: &str) {
        if let Some(n) = self.nodes.iter_mut().rev().find(|n| n.id == id) {
            n.props.insert(key.to_string(), value.to_string());
        }
    }

    fn push(&mut self, n: Node) -> NodeId {
        let id = n.id;
        if self.seen.insert(id) {
            self.nodes.push(n);
        }
        id
    }

    pub fn edge(&mut self, src: NodeId, dst: NodeId, kind: EdgeKind) {
        self.edge_c(src, dst, kind, Confidence::Exact, None);
    }

    /// Adds an edge; if it already exists the stronger confidence wins.
    pub fn edge_c(&mut self, src: NodeId, dst: NodeId, kind: EdgeKind, c: Confidence, evidence: Option<String>) {
        if src == dst {
            return;
        }
        let mut e = Edge::new(src, dst, kind, c, &self.file);
        e.evidence = evidence;
        match self.edges.get(&e.key()) {
            Some(old) if old.confidence <= c => {}
            _ => {
                self.edges.insert(e.key(), e);
            }
        }
    }

    /// Interface / virtual dispatch: a call to `Super.m` can run `Sub.m`, so
    /// `Super.m -> Sub.m`. Certain when `Sub.m` is the only implementation of
    /// an interface or abstract method; a guess otherwise.
    pub fn dispatch(&mut self, sub: NodeId, targets: &[crate::symbols::Dispatch]) {
        for d in targets {
            let from = self.id(NodeKind::Method, &d.from);
            let (c, why) = match (d.abstract_owner, d.implementations) {
                (true, 1) => (Confidence::Exact, format!("only implementation of {}", d.from)),
                (true, n) => (Confidence::Heuristic, format!("one of {n} implementations of {}", d.from)),
                (false, _) => (Confidence::Heuristic, format!("overrides {}", d.from)),
            };
            self.edge_c(from, sub, EdgeKind::Calls, c, Some(why));
        }
    }

    pub fn done(self) -> FileFragment {
        FileFragment { file: self.file, nodes: self.nodes, edges: self.edges.into_values().collect() }
    }
}
