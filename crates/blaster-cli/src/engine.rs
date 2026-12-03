//! The live engine: indexer + graph store + contract linker, kept current by a
//! dependency-free polling file watcher. Shared by `blaster serve` (MCP) and
//! `blaster watch`.

use blaster_core::contract::{Linker, LINKER_OWNER};
use blaster_core::model::{Edge, EdgeKey, EdgeKind, Node, NodeId, NodeKind};
use blaster_core::store::{FileFragment, GraphStore, MemStore, ReplaceStats};
use blaster_extract::{list_source_files, read_source, Indexer, SKIP_DIRS};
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
    fn patch_owned_edges(&mut self, owner: &str, put: Vec<Edge>, drop: Vec<EdgeKey>) -> ReplaceStats {
        delegate!(self, s => s.patch_owned_edges(owner, put, drop))
    }
}

impl Backend {
    /// Re-derive the cross-language bridges. For Relate the derivation reads
    /// the write mirror (memory speed) and only the resulting diff is written.
    /// The in-memory graph derivations read from (MemStore itself, or the
    /// Relate store's write mirror).
    pub fn graph(&self) -> &MemStore {
        match self {
            Backend::Mem(m) => m,
            Backend::Relate(r) => r.mirror(),
        }
    }

    /// Re-derive every bridge (initial index).
    pub fn relink_all(&mut self, linker: &mut Linker) -> ReplaceStats {
        let edges = linker.rebuild(self.graph());
        self.replace_owned_edges(LINKER_OWNER, edges)
    }

    /// Re-derive only the bridges of `contracts`.
    pub fn relink(&mut self, linker: &mut Linker, contracts: &BTreeSet<NodeId>) -> ReplaceStats {
        let t = Instant::now();
        let (put, drop) = linker.update(self.graph(), contracts);
        let derive = t.elapsed();
        let r = self.patch_owned_edges(LINKER_OWNER, put, drop);
        if std::env::var_os("BLASTER_TRACE").is_some() {
            eprintln!("[trace] relink {} contract(s): derive {:?}, store {:?}", contracts.len(), derive, t.elapsed() - derive);
        }
        r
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
            // while a first index is still being written, the mirror is complete
            Backend::Relate(r) if r.backlog() == 0 => r.shortest_path(a, b, max_hops).ok().flatten(),
            _ => {
                let m = self.graph();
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

/// One step of a written-behind first index, with progress on stderr.
/// Called by the long-running commands between requests / file events.
pub fn persist_in_background(eng: &mut Engine) {
    let before = eng.persist_backlog();
    if before == 0 {
        return;
    }
    let t = Instant::now();
    match eng.persist_step() {
        Ok(0) => {
            eng.initial.persist_us += t.elapsed().as_micros();
            eprintln!("[blaster] durable store complete ({:.1} s of background writes)", eng.initial.persist_us as f64 / 1e6);
        }
        Ok(left) => {
            eng.initial.persist_us += t.elapsed().as_micros();
            if (before / 100_000) != (left / 100_000) {
                eprintln!("[blaster] writing the durable store in the background: {left} items left");
            }
        }
        Err(e) => eprintln!("[blaster] background write failed (will retry): {e}"),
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
    /// writing a written-behind first index into the durable store
    pub persist_us: u128,
    pub graph_writes: usize,
    pub bridge_writes: usize,
    pub at_unix_ms: u128,
}

impl UpdateReport {
    pub fn total_us(&self) -> u128 {
        self.parse_us + self.store_us + self.link_us + self.persist_us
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
    /// Bridges per contract, so a save re-derives only the contracts it touches.
    linker: Linker,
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
        let mut e = Self::open_deferred(root, store_path)?;
        e.persist_all()?;
        Ok(e)
    }

    /// Like [`Engine::open`], but a first index into an empty durable store
    /// is written behind: the engine answers from memory as soon as the
    /// repository is parsed and linked, and [`Engine::persist_step`] fills
    /// the store in bounded transactions (the long-running commands call it
    /// between requests). Reopening an existing store is not deferred.
    pub fn open_deferred(root: &Path, store_path: Option<&str>) -> Result<Engine, String> {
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
                let t_open = Instant::now();
                let mut r = RelateStore::open(p).map_err(|e| format!("open relate store {p}: {e}"))?;
                if std::env::var_os("BLASTER_TRACE").is_some() {
                    eprintln!("[engine] relate open {:?}, parse before it {:.1} s", t_open.elapsed(), parse_us as f64 / 1e6);
                }
                // Drop files that disappeared while we were not running.
                let live: BTreeSet<&String> = files.iter().collect();
                // From the hydrated mirror: no query round trips.
                let stale: BTreeSet<String> = r.mirror().all_nodes().into_iter().filter_map(|n| n.file).filter(|f| !live.contains(f)).collect();
                for f in stale {
                    writes += r.remove_file(&f).writes();
                }
                // An empty store gets everything: write it behind (see open_deferred).
                if r.mirror().node_count() == 0 {
                    r.defer_writes(true);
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
            linker: Linker::default(),
        };
        let t = Instant::now();
        let link = engine.store.relink_all(&mut engine.linker);
        if let Backend::Relate(r) = &mut engine.store {
            r.defer_writes(false);
        }
        engine.initial = UpdateReport {
            fragments: files.len(),
            files,
            parse_us,
            store_us,
            link_us: t.elapsed().as_micros(),
            persist_us: 0,
            graph_writes: writes,
            bridge_writes: link.writes(),
            at_unix_ms: now_ms(),
        };
        Ok(engine)
    }

    /// Items of a written-behind first index not yet in the durable store.
    pub fn persist_backlog(&self) -> usize {
        match &self.store {
            Backend::Relate(r) => r.backlog(),
            Backend::Mem(_) => 0,
        }
    }

    /// Write the next piece of the backlog (one bounded transaction);
    /// returns what is left.
    pub fn persist_step(&mut self) -> Result<usize, String> {
        match &mut self.store {
            Backend::Relate(r) => r.write_step().map_err(|e| e.to_string()),
            Backend::Mem(_) => Ok(0),
        }
    }

    /// Write the whole backlog.
    pub fn persist_all(&mut self) -> Result<(), String> {
        let t = Instant::now();
        while self.persist_step()? > 0 {}
        if let Backend::Relate(_) = self.store {
            self.initial.persist_us += t.elapsed().as_micros();
        }
        Ok(())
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
        // Nodes whose bridges may change: what the files owned before and own now.
        let mut touched: Vec<NodeId> = Vec::new();
        let mut affected: BTreeSet<NodeId> = BTreeSet::new();
        for f in frags {
            let touches = touches_contracts(&f);
            let relevant = touches || self.contract_files.contains(&f.file);
            relink |= relevant;
            if touches {
                self.contract_files.insert(f.file.clone());
            } else {
                self.contract_files.remove(&f.file);
            }
            if relevant {
                let mut ids = self.store.graph().file_touched_ids(&f.file);
                ids.extend(f.nodes.iter().map(|n| n.id));
                ids.extend(f.edges.iter().flat_map(|e| [e.src, e.dst]));
                affected.extend(Linker::affected(self.store.graph(), ids.iter().copied()));
                touched.extend(ids);
            }
            writes += self.store.replace_file(f).writes();
        }
        let store_us = t.elapsed().as_micros();
        let t = Instant::now();
        let link = if relink {
            affected.extend(Linker::affected(self.store.graph(), touched));
            self.store.relink(&mut self.linker, &affected)
        } else {
            ReplaceStats::default()
        };
        let r = UpdateReport {
            files,
            fragments,
            parse_us,
            store_us,
            link_us: t.elapsed().as_micros(),
            persist_us: 0,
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

/// Detects saved / created / deleted source files.
///
/// Uses the operating system's file events (inotify, ReadDirectoryChangesW,
/// FSEvents via `notify`), so a tick costs nothing when nothing changed and
/// only the touched files are stat'ed. Falls back to polling metadata (one
/// directory walk + a `stat` per source file per tick) where events are not
/// available: some network drives and containers. Event bursts, overflows
/// and directory renames trigger one full rescan, so no change is lost.
pub struct Watcher {
    root: PathBuf,
    seen: HashMap<String, (SystemTime, u64)>,
    events: Option<(notify::RecommendedWatcher, std::sync::mpsc::Receiver<notify::Result<notify::Event>>)>,
}

impl Watcher {
    pub fn new(root: &Path) -> Watcher {
        let mut w = Watcher { root: root.to_path_buf(), seen: HashMap::new(), events: None };
        if std::env::var_os("BLASTER_POLL").is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            if let Ok(mut fsw) = notify::recommended_watcher(tx) {
                use notify::Watcher as _;
                if fsw.watch(root, notify::RecursiveMode::Recursive).is_ok() {
                    w.events = Some((fsw, rx));
                }
            }
        }
        // Baseline after the watch is armed: nothing saved in between is lost.
        w.seen = w.snapshot();
        w
    }

    /// `"os events"` or `"polling"`.
    pub fn mode(&self) -> &'static str {
        if self.events.is_some() {
            "os events"
        } else {
            "polling"
        }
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

    /// Repo-relative source path of an event path, if it is one we index.
    fn source_path(&self, p: &Path) -> Option<String> {
        let rel = p.strip_prefix(&self.root).ok()?.to_string_lossy().replace('\\', "/");
        let skipped = rel.split('/').rev().skip(1).any(|seg| seg.starts_with('.') || SKIP_DIRS.contains(&seg));
        (!skipped && blaster_extract::lang_of_path(&rel).is_some()).then_some(rel)
    }

    /// Files that changed since the last poll, with their new content.
    pub fn poll(&mut self) -> Vec<(String, Option<String>)> {
        let Some((_, rx)) = &self.events else { return self.full_scan() };
        let mut paths: BTreeSet<String> = BTreeSet::new();
        let mut rescan = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Ok(ev) if !ev.need_rescan() => {
                    for p in &ev.paths {
                        match self.source_path(p) {
                            Some(rel) => {
                                paths.insert(rel);
                            }
                            // A directory moved or vanished: its files may have too.
                            None if p.is_dir() || !p.exists() && p.extension().is_none() => rescan = true,
                            None => {}
                        }
                    }
                }
                _ => rescan = true,
            }
        }
        if rescan {
            return self.full_scan();
        }
        let mut changes = Vec::new();
        for rel in paths {
            let full = self.root.join(&rel);
            match std::fs::metadata(&full).ok().and_then(|md| Some((md.modified().ok()?, md.len()))) {
                Some(meta) => {
                    if self.seen.get(&rel) != Some(&meta) {
                        self.seen.insert(rel.clone(), meta);
                        changes.push((rel, read_source(&full).ok()));
                    }
                }
                None => {
                    if self.seen.remove(&rel).is_some() {
                        changes.push((rel, None));
                    }
                }
            }
        }
        changes
    }

    fn full_scan(&mut self) -> Vec<(String, Option<String>)> {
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
