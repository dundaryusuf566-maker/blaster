//! The live engine: indexer + graph store + contract linker, kept current by a
//! dependency-free polling file watcher. Shared by `blaster serve` (MCP) and
//! `blaster watch`.

use blaster_core::contract::{derive_bridges, link_contracts, LINKER_OWNER};
use blaster_core::model::{Edge, EdgeKind, Node, NodeId, NodeKind};
use blaster_core::store::{FileFragment, GraphStore, MemStore, ReplaceStats};
use blaster_extract::{list_source_files, read_source, Indexer};
use blaster_relate::RelateStore;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

// ---------------------------------------------------------------- backend

pub enum Backend {
    Mem(Box<MemStore>),
    Relate(Box<RelateStore>),
}

macro_rules! delegate {
    ($self:ident, $s:ident => $e:expr) => {
        match $self {
            Backend::Mem($s) => $e,
            Backend::Relate($s) => $e,
        }
    };
}

impl GraphStore for Backend {
    fn node(&self, id: NodeId) -> Option<Node> {
        delegate!(self, s => s.node(id))
    }
    fn incoming(&self, id: NodeId) -> Vec<Edge> {
        delegate!(self, s => s.incoming(id))
    }
    fn outgoing(&self, id: NodeId) -> Vec<Edge> {
        delegate!(self, s => s.outgoing(id))
    }
    fn nodes_of_kind(&self, kind: NodeKind) -> Vec<Node> {
        delegate!(self, s => s.nodes_of_kind(kind))
    }
    fn find_by_name(&self, name: &str) -> Vec<Node> {
        delegate!(self, s => s.find_by_name(name))
    }
    fn node_count(&self) -> usize {
        delegate!(self, s => s.node_count())
    }
    fn edge_count(&self) -> usize {
        delegate!(self, s => s.edge_count())
    }
    fn pending_count(&self) -> usize {
        delegate!(self, s => s.pending_count())
    }
    fn search(&self, query: &str, k: usize) -> Vec<(Node, f64)> {
        delegate!(self, s => s.search(query, k))
    }
    fn replace_file(&mut self, frag: FileFragment) -> ReplaceStats {
        delegate!(self, s => s.replace_file(frag))
    }
    fn replace_owned_edges(&mut self, owner: &str, edges: Vec<Edge>) -> ReplaceStats {
        delegate!(self, s => s.replace_owned_edges(owner, edges))
    }
}

impl Backend {
    /// Re-derive the cross-language bridges. For Relate the derivation reads
    /// the write mirror (memory speed) and only the resulting diff is written.
    pub fn relink(&mut self) -> ReplaceStats {
        match self {
            Backend::Mem(m) => link_contracts(m.as_mut()),
            Backend::Relate(r) => {
                let edges = derive_bridges(r.mirror());
                r.replace_owned_edges(LINKER_OWNER, edges)
            }
        }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            Backend::Mem(_) => "in-memory (MemStore)",
            Backend::Relate(_) => "Relate (embedded graph DB)",
        }
    }

    /// Shortest undirected connection, ignoring impact semantics.
    /// Relate: Cypher `shortestPath`; MemStore: BFS.
    pub fn connection(&self, a: NodeId, b: NodeId, max_hops: usize) -> Option<Vec<String>> {
        match self {
            Backend::Relate(r) => r.shortest_path(a, b, max_hops).ok().flatten(),
            Backend::Mem(m) => {
                let mut prev: HashMap<NodeId, NodeId> = HashMap::new();
                let mut q = VecDeque::from([(a, 0usize)]);
                let mut seen = BTreeSet::from([a]);
                while let Some((x, d)) = q.pop_front() {
                    if x == b {
                        let mut path = vec![b];
                        let mut cur = b;
                        while let Some(p) = prev.get(&cur) {
                            path.push(*p);
                            cur = *p;
                        }
                        path.reverse();
                        return Some(path.into_iter().filter_map(|id| m.node(id)).map(|n| n.qualified_name).collect());
                    }
                    if d >= max_hops {
                        continue;
                    }
                    for e in m.outgoing(x).into_iter().chain(m.incoming(x)) {
                        let y = if e.src == x { e.dst } else { e.src };
                        if seen.insert(y) {
                            prev.insert(y, x);
                            q.push_back((y, d + 1));
                        }
                    }
                }
                None
            }
        }
    }
}

// ---------------------------------------------------------------- engine

#[derive(Debug, Clone, Default)]
pub struct UpdateReport {
    pub files: Vec<String>,
    pub fragments: usize,
    pub parse_us: u128,
    pub store_us: u128,
    pub link_us: u128,
    pub graph_writes: usize,
    pub bridge_writes: usize,
    pub at_unix_ms: u128,
}

impl UpdateReport {
    pub fn total_us(&self) -> u128 {
        self.parse_us + self.store_us + self.link_us
    }
}

pub struct Engine {
    pub root: PathBuf,
    pub ix: Indexer,
    pub store: Backend,
    pub store_path: Option<String>,
    pub initial: UpdateReport,
    pub last: Option<UpdateReport>,
    pub updates: u64,
    /// Files whose current fragment can influence a bridge (fields, payloads,
    /// contracts). Only a change to one of these re-runs the linker.
    contract_files: HashSet<String>,
}

/// Can this fragment change a cross-language bridge?
fn touches_contracts(f: &FileFragment) -> bool {
    f.nodes.iter().any(|n| matches!(n.kind, NodeKind::Field | NodeKind::Endpoint | NodeKind::Topic))
        || f.edges.iter().any(|e| matches!(e.kind, EdgeKind::Payload | EdgeKind::HasField))
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

impl Engine {
    pub fn open(root: &Path, store_path: Option<&str>) -> Result<Engine, String> {
        let t = Instant::now();
        let ix = Indexer::scan(root).map_err(|e| format!("scan {}: {e}", root.display()))?;
        let frags = ix.extract_all();
        let parse_us = t.elapsed().as_micros();
        let files: Vec<String> = frags.iter().map(|f| f.file.clone()).collect();
        let contract_files: HashSet<String> = frags.iter().filter(|f| touches_contracts(f)).map(|f| f.file.clone()).collect();

        let t = Instant::now();
        let mut writes = 0;
        let store = match store_path {
            Some(p) => {
                let mut r = RelateStore::open(p).map_err(|e| format!("open relate store {p}: {e}"))?;
                // Drop files that disappeared while we were not running.
                let live: BTreeSet<&String> = files.iter().collect();
                let stale: BTreeSet<String> =
                    NodeKind::ALL.into_iter().flat_map(|k| r.nodes_of_kind(k)).filter_map(|n| n.file).filter(|f| !live.contains(f)).collect();
                for f in stale {
                    writes += r.remove_file(&f).writes();
                }
                writes += r.replace_files(frags).map_err(|e| e.to_string())?.writes();
                Backend::Relate(Box::new(r))
            }
            None => {
                let mut m = MemStore::new();
                for f in frags {
                    writes += m.replace_file(f).writes();
                }
                Backend::Mem(Box::new(m))
            }
        };
        let store_us = t.elapsed().as_micros();
        let mut engine = Engine {
            root: root.to_path_buf(),
            ix,
            store,
            store_path: store_path.map(str::to_string),
            initial: UpdateReport::default(),
            last: None,
            updates: 0,
            contract_files,
        };
        let t = Instant::now();
        let link = engine.store.relink();
        engine.initial = UpdateReport {
            fragments: files.len(),
            files,
            parse_us,
            store_us,
            link_us: t.elapsed().as_micros(),
            graph_writes: writes,
            bridge_writes: link.writes(),
            at_unix_ms: now_ms(),
        };
        Ok(engine)
    }

    /// Apply file changes (`Some(src)` = saved, `None` = deleted).
    pub fn apply(&mut self, changes: Vec<(String, Option<String>)>) -> UpdateReport {
        let files: Vec<String> = changes.iter().map(|(f, _)| f.clone()).collect();
        let t = Instant::now();
        let mut frags = Vec::new();
        for (f, src) in changes {
            frags.extend(self.ix.update(&f, src));
        }
        let parse_us = t.elapsed().as_micros();
        let t = Instant::now();
        let fragments = frags.len();
        let mut writes = 0;
        let mut relink = false;
        for f in frags {
            let touches = touches_contracts(&f);
            relink |= touches || self.contract_files.contains(&f.file);
            if touches {
                self.contract_files.insert(f.file.clone());
            } else {
                self.contract_files.remove(&f.file);
            }
            writes += self.store.replace_file(f).writes();
        }
        let store_us = t.elapsed().as_micros();
        let t = Instant::now();
        let link = if relink { self.store.relink() } else { ReplaceStats::default() };
        let r = UpdateReport {
            files,
            fragments,
            parse_us,
            store_us,
            link_us: t.elapsed().as_micros(),
            graph_writes: writes,
            bridge_writes: link.writes(),
            at_unix_ms: now_ms(),
        };
        self.updates += 1;
        self.last = Some(r.clone());
        r
    }

    pub fn bridge_count(&self) -> usize {
        self.store.nodes_of_kind(NodeKind::Field).iter().map(|n| self.store.outgoing(n.id).iter().filter(|e| e.kind == EdgeKind::MapsTo).count()).sum()
    }
}

// ---------------------------------------------------------------- symbols by line

/// Code symbols declared in `file` (repo-relative, `/`-separated).
pub fn nodes_in_file<S: GraphStore + ?Sized>(store: &S, file: &str) -> Vec<Node> {
    NodeKind::ALL.into_iter().flat_map(|k| store.nodes_of_kind(k)).filter(|n| n.file.as_deref() == Some(file)).collect()
}

/// The innermost of `nodes` overlapping any of the inclusive line `ranges`:
/// editing a field's line changes the field, not every user of its struct.
pub fn innermost(nodes: &[Node], ranges: &[(u32, u32)]) -> Vec<Node> {
    let overlapping: Vec<&Node> =
        nodes.iter().filter(|n| n.span.is_some_and(|s| ranges.iter().any(|&(lo, hi)| s.start_line <= hi && s.end_line >= lo))).collect();
    let contains = |outer: &Node, inner: &Node| match (outer.span, inner.span) {
        (Some(o), Some(i)) => {
            outer.id != inner.id && o.start_line <= i.start_line && o.end_line >= i.end_line && (o.start_line, o.end_line) != (i.start_line, i.end_line)
        }
        _ => false,
    };
    overlapping.iter().filter(|n| !overlapping.iter().any(|m| contains(n, m))).map(|n| (*n).clone()).collect()
}

// ---------------------------------------------------------------- resilience

/// Lock a mutex even if a previous holder panicked: the engine's state is
/// still usable (at worst one update is half-applied and the next save of
/// that file repairs it), and a long-running server must not die with it.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Run `f`, turning a panic into an error message.
pub fn guarded<R>(what: &str, f: impl FnOnce() -> R) -> Result<R, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown panic".into());
        eprintln!("[blaster] internal error in {what}: {msg}");
        format!("internal error in {what}: {msg}")
    })
}

// ---------------------------------------------------------------- watcher

/// Polling watcher: no OS-specific dependencies, works on Windows, macOS,
/// Linux, network drives and containers. Cost per tick = one directory walk
/// plus a `stat` per source file.
pub struct Watcher {
    root: PathBuf,
    seen: HashMap<String, (SystemTime, u64)>,
}

impl Watcher {
    pub fn new(root: &Path) -> Watcher {
        let mut w = Watcher { root: root.to_path_buf(), seen: HashMap::new() };
        w.seen = w.snapshot();
        w
    }

    fn snapshot(&self) -> HashMap<String, (SystemTime, u64)> {
        list_source_files(&self.root)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|f| {
                let md = std::fs::metadata(self.root.join(&f)).ok()?;
                Some((f, (md.modified().ok()?, md.len())))
            })
            .collect()
    }

    /// Files that changed since the last poll, with their new content.
    pub fn poll(&mut self) -> Vec<(String, Option<String>)> {
        let now = self.snapshot();
        let mut changes = Vec::new();
        for (f, meta) in &now {
            if self.seen.get(f) != Some(meta) {
                // A file that became unreadable / generated is treated as removed.
                changes.push((f.clone(), read_source(&self.root.join(f)).ok()));
            }
        }
        for f in self.seen.keys() {
            if !now.contains_key(f) {
                changes.push((f.clone(), None));
            }
        }
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        self.seen = now;
        changes
    }
}
