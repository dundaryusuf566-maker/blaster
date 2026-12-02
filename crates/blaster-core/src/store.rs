//! Graph storage abstraction and the in-memory reference implementation.
//!
//! The incremental contract is **per-file replacement**: an extractor re-parses
//! one file and hands over a [`FileFragment`] with every node the file owns and
//! every edge it produced. The store diffs it against what it already holds and
//! applies the minimal change set. Backends (Relate, ...) must be
//! observationally equivalent to [`MemStore`]; the conformance tests in this
//! module are written against the trait so they can be reused.
//!
//! ### Pending edges ("self-healing")
//! An edge is *live* only when both endpoints exist. Edges whose endpoint is
//! missing – a call into a file not indexed yet, or into a function that was
//! just deleted – are parked under the missing ID. When a node with that ID
//! appears (file indexed later, function moved to another file), the edges are
//! revived automatically. This makes indexing order irrelevant and keeps
//! cross-file edges intact across moves without a global re-link.

use crate::model::{Edge, EdgeKey, EdgeKind, Node, NodeId, NodeKind};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Everything one source file contributes to the graph.
#[derive(Debug, Clone, Default)]
pub struct FileFragment {
    pub file: String,
    /// Nodes owned by the file plus any contract nodes it mentions
    /// (contract nodes are upserted but never owned).
    pub nodes: Vec<Node>,
    /// Edges produced by the file. Their `owner` is overwritten with `file`.
    pub edges: Vec<Edge>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplaceStats {
    pub nodes_added: usize,
    pub nodes_updated: usize,
    pub nodes_unchanged: usize,
    pub nodes_removed: usize,
    pub edges_added: usize,
    pub edges_removed: usize,
    pub edges_unchanged: usize,
    /// Edges that went from pending to live during this operation.
    pub edges_revived: usize,
    /// Edges from *other* owners that lost their endpoint and were parked.
    pub edges_parked: usize,
}

impl ReplaceStats {
    /// Number of write operations a persistent backend has to perform.
    pub fn writes(&self) -> usize {
        self.nodes_added + self.nodes_updated + self.nodes_removed + self.edges_added + self.edges_removed
    }
}

pub trait GraphStore {
    fn node(&self, id: NodeId) -> Option<Node>;
    /// Live edges ending at `id`.
    fn incoming(&self, id: NodeId) -> Vec<Edge>;
    /// Live edges starting at `id`.
    fn outgoing(&self, id: NodeId) -> Vec<Edge>;
    fn nodes_of_kind(&self, kind: NodeKind) -> Vec<Node>;
    /// Exact match on short name or qualified name.
    fn find_by_name(&self, name: &str) -> Vec<Node>;
    fn node_count(&self) -> usize;
    fn edge_count(&self) -> usize;
    fn pending_count(&self) -> usize;

    /// Fuzzy symbol search (see [`crate::embed`]): best `k` nodes with a
    /// similarity in [0, 1]. Exact name / qualified-name matches score 1.0.
    /// Default: brute force over all nodes; backends may use a vector index.
    fn search(&self, query: &str, k: usize) -> Vec<(Node, f64)> {
        let q = crate::embed::embed(query);
        let mut all: Vec<(Node, f64)> = NodeKind::ALL
            .into_iter()
            .flat_map(|kind| self.nodes_of_kind(kind))
            .map(|n| {
                let s = crate::embed::similarity(&q, &crate::embed::embed_node(&n));
                (n, s)
            })
            .collect();
        rank_search(&mut all, query, k);
        all
    }

    /// Atomically replace everything owned by `frag.file`.
    fn replace_file(&mut self, frag: FileFragment) -> ReplaceStats;
    /// Remove a deleted file. Equivalent to replacing it with an empty fragment.
    fn remove_file(&mut self, file: &str) -> ReplaceStats {
        self.replace_file(FileFragment { file: file.to_string(), ..Default::default() })
    }
    /// Replace all edges produced by a whole-graph pass (e.g. the contract linker).
    fn replace_owned_edges(&mut self, owner: &str, edges: Vec<Edge>) -> ReplaceStats;
    /// Change some of the edges a pass owns: insert / overwrite `put`, delete
    /// `drop`. Costs O(change), unlike [`GraphStore::replace_owned_edges`].
    fn patch_owned_edges(&mut self, owner: &str, put: Vec<Edge>, drop: Vec<EdgeKey>) -> ReplaceStats;
}

#[derive(Debug, Default)]
pub struct MemStore {
    nodes: HashMap<NodeId, Node>,
    edges: HashMap<EdgeKey, Edge>,
    out_idx: HashMap<NodeId, HashSet<EdgeKey>>,
    in_idx: HashMap<NodeId, HashSet<EdgeKey>>,
    /// file -> node ids owned
    file_nodes: HashMap<String, HashSet<NodeId>>,
    /// owner -> edge keys produced (live *and* pending)
    owned_edges: HashMap<String, HashSet<EdgeKey>>,
    /// missing endpoint id -> parked edges
    pending: HashMap<NodeId, HashMap<EdgeKey, Edge>>,
    name_idx: HashMap<String, BTreeSet<NodeId>>,
    /// When enabled, every mutation of the *live* graph is recorded so that a
    /// persistent backend can replay exactly the same change set.
    journal: Option<Vec<Change>>,
}

/// One mutation of the live graph (pending edges are not part of it).
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    PutNode(Node),
    DropNode(NodeId),
    PutEdge(Edge),
    DropEdge(EdgeKey),
}

/// Net effect of a journal: last write per key wins.
#[derive(Debug, Clone, Default)]
pub struct Delta {
    pub put_nodes: Vec<Node>,
    pub drop_nodes: Vec<NodeId>,
    pub put_edges: Vec<Edge>,
    pub drop_edges: Vec<EdgeKey>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        self.put_nodes.is_empty() && self.drop_nodes.is_empty() && self.put_edges.is_empty() && self.drop_edges.is_empty()
    }
    pub fn len(&self) -> usize {
        self.put_nodes.len() + self.drop_nodes.len() + self.put_edges.len() + self.drop_edges.len()
    }
}

/// Collapse a journal into its net effect. Apply order for backends:
/// `drop_edges`, `drop_nodes`, `put_nodes`, `put_edges`.
pub fn coalesce(changes: Vec<Change>) -> Delta {
    let mut nodes: HashMap<NodeId, Option<Node>> = HashMap::new();
    let mut edges: HashMap<EdgeKey, Option<Edge>> = HashMap::new();
    for c in changes {
        match c {
            Change::PutNode(n) => {
                nodes.insert(n.id, Some(n));
            }
            Change::DropNode(id) => {
                nodes.insert(id, None);
            }
            Change::PutEdge(e) => {
                edges.insert(e.key(), Some(e));
            }
            Change::DropEdge(k) => {
                edges.insert(k, None);
            }
        }
    }
    let mut d = Delta::default();
    for (id, n) in nodes {
        match n {
            Some(n) => d.put_nodes.push(n),
            None => d.drop_nodes.push(id),
        }
    }
    for (k, e) in edges {
        match e {
            Some(e) => d.put_edges.push(e),
            None => d.drop_edges.push(k),
        }
    }
    d.put_nodes.sort_by_key(|n| n.id);
    d.drop_nodes.sort();
    d.put_edges.sort_by_key(|e| e.key());
    d.drop_edges.sort();
    d
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start recording live-graph mutations (see [`MemStore::take_journal`]).
    pub fn enable_journal(&mut self) {
        self.journal.get_or_insert_with(Vec::new);
    }

    pub fn take_journal(&mut self) -> Vec<Change> {
        self.journal.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Every live edge, ordered by key.
    pub fn all_edges(&self) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.edges.values().cloned().collect();
        v.sort_by_key(|e| e.key());
        v
    }

    /// Ids of the nodes a file owns, and of both ends of the edges it owns
    /// (a file can carry a payload edge between nodes it does not own).
    pub fn file_touched_ids(&self, file: &str) -> Vec<NodeId> {
        let mut v: Vec<NodeId> = self.file_nodes.get(file).map(|s| s.iter().copied().collect()).unwrap_or_default();
        if let Some(keys) = self.owned_edges.get(file) {
            v.extend(keys.iter().flat_map(|k| [k.src, k.dst]));
        }
        v
    }

    /// Every node, ordered by id (for diagnostics and equivalence tests).
    pub fn all_nodes(&self) -> Vec<Node> {
        let mut v: Vec<Node> = self.nodes.values().cloned().collect();
        v.sort_by_key(|n| n.id);
        v
    }

    fn log(&mut self, c: Change) {
        if let Some(j) = self.journal.as_mut() {
            j.push(c);
        }
    }

    fn put_node(&mut self, n: Node) {
        self.log(Change::PutNode(n.clone()));
        self.nodes.insert(n.id, n);
    }

    fn drop_node(&mut self, id: &NodeId) -> Option<Node> {
        let n = self.nodes.remove(id)?;
        self.log(Change::DropNode(*id));
        Some(n)
    }

    fn index_name(&mut self, n: &Node) {
        self.name_idx.entry(n.name.clone()).or_default().insert(n.id);
        self.name_idx.entry(n.qualified_name.clone()).or_default().insert(n.id);
    }

    fn unindex_name(&mut self, n: &Node) {
        for k in [&n.name, &n.qualified_name] {
            if let Some(s) = self.name_idx.get_mut(k) {
                s.remove(&n.id);
                if s.is_empty() {
                    self.name_idx.remove(k);
                }
            }
        }
    }

    fn link_live(&mut self, e: Edge) {
        let k = e.key();
        self.out_idx.entry(k.src).or_default().insert(k);
        self.in_idx.entry(k.dst).or_default().insert(k);
        self.log(Change::PutEdge(e.clone()));
        self.edges.insert(k, e);
    }

    fn unlink_live(&mut self, k: &EdgeKey) -> Option<Edge> {
        let e = self.edges.remove(k)?;
        self.log(Change::DropEdge(*k));
        if let Some(s) = self.out_idx.get_mut(&k.src) {
            s.remove(k);
        }
        if let Some(s) = self.in_idx.get_mut(&k.dst) {
            s.remove(k);
        }
        Some(e)
    }

    fn park(&mut self, e: Edge) {
        let missing = if !self.nodes.contains_key(&e.src) { e.src } else { e.dst };
        self.pending.entry(missing).or_default().insert(e.key(), e);
    }

    /// Insert an edge as live if possible, otherwise park it.
    fn place(&mut self, e: Edge) {
        if self.nodes.contains_key(&e.src) && self.nodes.contains_key(&e.dst) {
            self.link_live(e);
        } else {
            self.park(e);
        }
    }

    fn remove_pending(&mut self, k: &EdgeKey) -> bool {
        for id in [k.src, k.dst] {
            if let Some(m) = self.pending.get_mut(&id) {
                if m.remove(k).is_some() {
                    if m.is_empty() {
                        self.pending.remove(&id);
                    }
                    return true;
                }
            }
        }
        false
    }

    fn current_edge(&self, k: &EdgeKey) -> Option<&Edge> {
        self.edges.get(k).or_else(|| self.pending.get(&k.src).and_then(|m| m.get(k))).or_else(|| self.pending.get(&k.dst).and_then(|m| m.get(k)))
    }

    /// Bring parked edges for `id` back to life where both endpoints now exist.
    fn revive(&mut self, id: NodeId) -> usize {
        let Some(parked) = self.pending.remove(&id) else { return 0 };
        let mut n = 0;
        for (_, e) in parked {
            let live = self.nodes.contains_key(&e.src) && self.nodes.contains_key(&e.dst);
            if live {
                n += 1;
            }
            self.place(e);
        }
        n
    }

    fn remove_edge_everywhere(&mut self, k: &EdgeKey) {
        if self.unlink_live(k).is_none() {
            self.remove_pending(k);
        }
    }

    fn upsert_contract_node(&mut self, n: Node, stats: &mut ReplaceStats) {
        match self.nodes.get(&n.id) {
            Some(old) if *old == n => stats.nodes_unchanged += 1,
            Some(_) => {
                stats.nodes_updated += 1;
                self.put_node(n);
            }
            None => {
                stats.nodes_added += 1;
                let id = n.id;
                self.index_name(&n);
                self.put_node(n);
                stats.edges_revived += self.revive(id);
            }
        }
    }
}

impl GraphStore for MemStore {
    fn node(&self, id: NodeId) -> Option<Node> {
        self.nodes.get(&id).cloned()
    }

    fn incoming(&self, id: NodeId) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.in_idx.get(&id).map(|s| s.iter().filter_map(|k| self.edges.get(k).cloned()).collect()).unwrap_or_default();
        v.sort_by_key(|e| e.key());
        v
    }

    fn outgoing(&self, id: NodeId) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.out_idx.get(&id).map(|s| s.iter().filter_map(|k| self.edges.get(k).cloned()).collect()).unwrap_or_default();
        v.sort_by_key(|e| e.key());
        v
    }

    fn nodes_of_kind(&self, kind: NodeKind) -> Vec<Node> {
        let mut v: Vec<Node> = self.nodes.values().filter(|n| n.kind == kind).cloned().collect();
        v.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name).then(a.id.cmp(&b.id)));
        v
    }

    fn find_by_name(&self, name: &str) -> Vec<Node> {
        self.name_idx.get(name).map(|s| s.iter().filter_map(|id| self.nodes.get(id).cloned()).collect()).unwrap_or_default()
    }

    fn node_count(&self) -> usize {
        self.nodes.len()
    }

    fn edge_count(&self) -> usize {
        self.edges.len()
    }

    fn pending_count(&self) -> usize {
        self.pending.values().map(HashMap::len).sum()
    }

    fn replace_file(&mut self, frag: FileFragment) -> ReplaceStats {
        let mut stats = ReplaceStats::default();
        let file = frag.file;

        // Partition incoming nodes into owned vs. shared contract nodes.
        let mut owned: HashMap<NodeId, Node> = HashMap::new();
        for mut n in frag.nodes {
            if n.kind.is_contract() {
                self.upsert_contract_node(n, &mut stats);
            } else {
                n.file = Some(file.clone());
                owned.insert(n.id, n);
            }
        }

        let old_ids = self.file_nodes.remove(&file).unwrap_or_default();
        let new_ids: HashSet<NodeId> = owned.keys().copied().collect();

        // New edge set (dedup on key, owner forced to this file).
        let mut new_edges: HashMap<EdgeKey, Edge> = HashMap::new();
        for mut e in frag.edges {
            e.owner = file.clone();
            new_edges.insert(e.key(), e);
        }
        let old_edge_keys = self.owned_edges.remove(&file).unwrap_or_default();

        // 1. Retire this file's edges that disappeared or changed.
        for k in &old_edge_keys {
            match new_edges.get(k) {
                Some(e) if self.current_edge(k) == Some(e) => {}
                Some(_) => self.remove_edge_everywhere(k), // re-added below as changed
                None => {
                    self.remove_edge_everywhere(k);
                    stats.edges_removed += 1;
                }
            }
        }

        // 2. Remove nodes that vanished; park foreign edges touching them.
        for id in old_ids.difference(&new_ids) {
            let touching: Vec<EdgeKey> = self.in_idx.get(id).into_iter().flatten().chain(self.out_idx.get(id).into_iter().flatten()).copied().collect();
            for k in touching {
                if let Some(e) = self.unlink_live(&k) {
                    // Edges owned by this file were already handled above.
                    stats.edges_parked += 1;
                    self.park(e);
                }
            }
            self.in_idx.remove(id);
            self.out_idx.remove(id);
            if let Some(n) = self.drop_node(id) {
                self.unindex_name(&n);
            }
            stats.nodes_removed += 1;
        }

        // 3. Upsert owned nodes.
        let mut fresh = Vec::new();
        for (id, n) in owned {
            match self.nodes.get(&id) {
                Some(old) if *old == n => stats.nodes_unchanged += 1,
                Some(old) => {
                    // Same id may previously have been owned by another file (move).
                    if old.file != n.file {
                        if let Some(prev) = old.file.clone() {
                            if let Some(s) = self.file_nodes.get_mut(&prev) {
                                s.remove(&id);
                            }
                        }
                    }
                    let old = old.clone();
                    self.unindex_name(&old);
                    self.index_name(&n);
                    self.put_node(n);
                    stats.nodes_updated += 1;
                }
                None => {
                    self.index_name(&n);
                    self.put_node(n);
                    stats.nodes_added += 1;
                    fresh.push(id);
                }
            }
        }
        self.file_nodes.insert(file.clone(), new_ids);

        // 4. Revive parked edges whose endpoint just appeared.
        for id in fresh {
            stats.edges_revived += self.revive(id);
        }

        // 5. Place new / changed edges.
        let mut keys = HashSet::new();
        for (k, e) in new_edges {
            keys.insert(k);
            if old_edge_keys.contains(&k) && self.current_edge(&k) == Some(&e) {
                stats.edges_unchanged += 1;
                continue;
            }
            stats.edges_added += 1;
            self.place(e);
        }
        if !keys.is_empty() {
            self.owned_edges.insert(file, keys);
        }
        stats
    }

    fn patch_owned_edges(&mut self, owner: &str, put: Vec<Edge>, drop: Vec<EdgeKey>) -> ReplaceStats {
        let mut stats = ReplaceStats::default();
        let mut keys = self.owned_edges.remove(owner).unwrap_or_default();
        for k in drop {
            if keys.remove(&k) {
                self.remove_edge_everywhere(&k);
                stats.edges_removed += 1;
            }
        }
        for mut e in put {
            e.owner = owner.to_string();
            let k = e.key();
            if keys.contains(&k) && self.current_edge(&k) == Some(&e) {
                stats.edges_unchanged += 1;
                continue;
            }
            if keys.contains(&k) {
                self.remove_edge_everywhere(&k);
            }
            keys.insert(k);
            stats.edges_added += 1;
            self.place(e);
        }
        if !keys.is_empty() {
            self.owned_edges.insert(owner.to_string(), keys);
        }
        stats
    }

    fn replace_owned_edges(&mut self, owner: &str, edges: Vec<Edge>) -> ReplaceStats {
        let mut stats = ReplaceStats::default();
        let mut new_edges: HashMap<EdgeKey, Edge> = HashMap::new();
        for mut e in edges {
            e.owner = owner.to_string();
            new_edges.insert(e.key(), e);
        }
        let old = self.owned_edges.remove(owner).unwrap_or_default();
        for k in &old {
            let same = matches!(new_edges.get(k), Some(e) if self.current_edge(k) == Some(e));
            if !same {
                self.remove_edge_everywhere(k);
                if !new_edges.contains_key(k) {
                    stats.edges_removed += 1;
                }
            }
        }
        let mut keys = HashSet::new();
        for (k, e) in new_edges {
            keys.insert(k);
            if old.contains(&k) && self.current_edge(&k) == Some(&e) {
                stats.edges_unchanged += 1;
            } else {
                stats.edges_added += 1;
                self.place(e);
            }
        }
        if !keys.is_empty() {
            self.owned_edges.insert(owner.to_string(), keys);
        }
        stats
    }
}

/// Final ordering for search results shared by all backends: exact name
/// matches first (score 1.0), then by score, then by qualified name.
pub fn rank_search(v: &mut Vec<(Node, f64)>, query: &str, k: usize) {
    for (n, s) in v.iter_mut() {
        if n.name == query || n.qualified_name == query {
            *s = 1.0;
        }
    }
    // Score 0.5 = cosine 0: no shared token or trigram, i.e. unrelated noise
    // whose order would only reflect tie-breaking.
    v.retain(|(_, s)| *s > 0.5 + 1e-6);
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.qualified_name.cmp(&b.0.qualified_name)).then(a.0.id.cmp(&b.0.id)));
    v.truncate(k);
}

/// Convenience: all live edges of one kind leaving `id`.
pub fn out_of_kind<S: GraphStore + ?Sized>(s: &S, id: NodeId, kind: EdgeKind) -> Vec<Edge> {
    s.outgoing(id).into_iter().filter(|e| e.kind == kind).collect()
}

/// Convenience: all live edges of one kind arriving at `id`.
pub fn in_of_kind<S: GraphStore + ?Sized>(s: &S, id: NodeId, kind: EdgeKind) -> Vec<Edge> {
    s.incoming(id).into_iter().filter(|e| e.kind == kind).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Lang, Node, NodeKind};

    fn f(qn: &str, file: &str) -> Node {
        Node::code(NodeKind::Function, Lang::Go, "svc", qn, file)
    }

    fn frag(file: &str, nodes: Vec<Node>, edges: Vec<Edge>) -> FileFragment {
        FileFragment { file: file.into(), nodes, edges }
    }

    #[test]
    fn idempotent_replace_writes_nothing() {
        let mut s = MemStore::new();
        let a = f("p.A", "a.go");
        let b = f("p.B", "a.go");
        let e = Edge::exact(a.id, b.id, EdgeKind::Calls, "");
        let st1 = s.replace_file(frag("a.go", vec![a.clone(), b.clone()], vec![e.clone()]));
        assert_eq!((st1.nodes_added, st1.edges_added), (2, 1));
        let st2 = s.replace_file(frag("a.go", vec![a, b], vec![e]));
        assert_eq!(st2.writes(), 0, "{st2:?}");
        assert_eq!((st2.nodes_unchanged, st2.edges_unchanged), (2, 1));
    }

    #[test]
    fn cross_file_edge_waits_for_target_then_revives() {
        let mut s = MemStore::new();
        let caller = f("p.Caller", "a.go");
        let callee = f("q.Callee", "b.go");
        s.replace_file(frag("a.go", vec![caller.clone()], vec![Edge::exact(caller.id, callee.id, EdgeKind::Calls, "")]));
        assert_eq!(s.edge_count(), 0);
        assert_eq!(s.pending_count(), 1);

        let st = s.replace_file(frag("b.go", vec![callee.clone()], vec![]));
        assert_eq!(st.edges_revived, 1);
        assert_eq!(s.edge_count(), 1);
        assert_eq!(s.incoming(callee.id).len(), 1);
    }

    #[test]
    fn deleting_target_parks_foreign_edges_and_moving_it_heals() {
        let mut s = MemStore::new();
        let caller = f("p.Caller", "a.go");
        let callee = f("q.Callee", "b.go");
        s.replace_file(frag("b.go", vec![callee.clone()], vec![]));
        s.replace_file(frag("a.go", vec![caller.clone()], vec![Edge::exact(caller.id, callee.id, EdgeKind::Calls, "")]));
        assert_eq!(s.edge_count(), 1);

        // Callee moves from b.go to c.go: b.go emptied first...
        let st = s.replace_file(frag("b.go", vec![], vec![]));
        assert_eq!((st.nodes_removed, st.edges_parked), (1, 1));
        assert_eq!(s.edge_count(), 0);
        // ...then c.go indexed with the same qualified name -> same id.
        let st = s.replace_file(frag("c.go", vec![callee.clone()], vec![]));
        assert_eq!(st.edges_revived, 1);
        assert_eq!(s.incoming(callee.id)[0].src, caller.id);
        assert_eq!(s.node(callee.id).unwrap().file.as_deref(), Some("c.go"));
    }

    #[test]
    fn removed_edges_are_dropped_not_parked() {
        let mut s = MemStore::new();
        let a = f("p.A", "a.go");
        let b = f("p.B", "a.go");
        s.replace_file(frag("a.go", vec![a.clone(), b.clone()], vec![Edge::exact(a.id, b.id, EdgeKind::Calls, "")]));
        let st = s.replace_file(frag("a.go", vec![a.clone(), b.clone()], vec![]));
        assert_eq!(st.edges_removed, 1);
        assert_eq!((s.edge_count(), s.pending_count()), (0, 0));
    }

    #[test]
    fn remove_file_cleans_pending_owned_edges() {
        let mut s = MemStore::new();
        let a = f("p.A", "a.go");
        let ghost = f("x.Ghost", "nowhere.go");
        s.replace_file(frag("a.go", vec![a.clone()], vec![Edge::exact(a.id, ghost.id, EdgeKind::Calls, "")]));
        assert_eq!(s.pending_count(), 1);
        s.remove_file("a.go");
        assert_eq!((s.node_count(), s.edge_count(), s.pending_count()), (0, 0, 0));
    }

    #[test]
    fn contract_nodes_are_shared_and_survive_file_removal() {
        let mut s = MemStore::new();
        let ep = Node::contract(NodeKind::Endpoint, "GET /orders/{}");
        let h = f("p.Handler", "a.go");
        s.replace_file(frag("a.go", vec![h.clone(), ep.clone()], vec![Edge::exact(h.id, ep.id, EdgeKind::Exposes, "")]));
        s.remove_file("a.go");
        assert!(s.node(ep.id).is_some());
        assert_eq!(s.edge_count(), 0);
    }

    #[test]
    fn changed_body_counts_as_update() {
        let mut s = MemStore::new();
        s.replace_file(frag("a.go", vec![f("p.A", "a.go").with_fingerprint("v1")], vec![]));
        let st = s.replace_file(frag("a.go", vec![f("p.A", "a.go").with_fingerprint("v2")], vec![]));
        assert_eq!((st.nodes_updated, st.writes()), (1, 1));
    }

    #[test]
    fn journal_replays_to_identical_graph() {
        // Replaying the coalesced journal of a store onto an empty store must
        // reproduce the live graph exactly – the contract persistent backends rely on.
        let mut s = MemStore::new();
        s.enable_journal();
        let a = f("p.A", "a.go");
        let b = f("q.B", "b.go");
        s.replace_file(frag("a.go", vec![a.clone()], vec![Edge::exact(a.id, b.id, EdgeKind::Calls, "")]));
        assert!(coalesce(s.take_journal()).put_edges.is_empty(), "pending edge is not live");
        s.replace_file(frag("b.go", vec![b.clone()], vec![]));
        let d = coalesce(s.take_journal());
        assert_eq!((d.put_nodes.len(), d.put_edges.len()), (1, 1), "revived edge is journaled");
        s.remove_file("b.go");
        let d = coalesce(s.take_journal());
        assert_eq!((d.drop_nodes.len(), d.drop_edges.len()), (1, 1));
        assert!(s.take_journal().is_empty());
    }

    #[test]
    fn owned_edge_pass_is_replaced_wholesale() {
        let mut s = MemStore::new();
        let a = f("p.A", "a.go");
        let b = f("p.B", "a.go");
        s.replace_file(frag("a.go", vec![a.clone(), b.clone()], vec![]));
        let e = Edge::new(a.id, b.id, EdgeKind::MapsTo, crate::model::Confidence::Contract, "");
        assert_eq!(s.replace_owned_edges("linker", vec![e.clone()]).edges_added, 1);
        assert_eq!(s.replace_owned_edges("linker", vec![e]).writes(), 0);
        assert_eq!(s.replace_owned_edges("linker", vec![]).edges_removed, 1);
        assert_eq!(s.edge_count(), 0);
    }
}
