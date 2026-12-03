//! # blaster-relate
//!
//! [`GraphStore`] backed by [Relate](https://relatedb.ai), Neo4j's embedded
//! in-process graph database.
//!
//! ## Design: diff in Rust, write the minimum to Relate
//! Every save must cost as few database writes as possible. `RelateStore`
//! keeps a [`MemStore`] *write mirror* that owns the per-file diff logic
//! (ownership, pending edges, self-healing). Each mutation records a journal
//! entry; the coalesced journal ([`Delta`]) is applied to Relate in **one
//! transaction** with `UNWIND` batches grouped by label / relationship type.
//!
//! **All reads go to Relate**, so the conformance tests that compare this
//! store with `MemStore` really verify the database contents, and agents can
//! query the same graph with Cypher (`relate serve` for MCP).
//!
//! ## Graph layout
//! - every node: label `:Symbol` + kind label (`:Function`, `:Field`, ...),
//!   unique `id` (16 hex chars), `kind`, `lang`, `service`, `name`, `qname`,
//!   `file`, `start_line`, `end_line`, `fp`, `props` (encoded)
//! - relationship type = `EdgeKind::rel_type()`; properties `confidence`,
//!   `owner`, `evidence`
//! - **derived `:AFFECTS` relationships** in the direction a change travels
//!   (`via` = the source edge's type, `weight` = confidence weight ×
//!   propagation factor). They make the blast radius a plain Cypher query —
//!   [`CYPHER_BLAST_RADIUS`], with the product of `weight`s as path
//!   confidence — for Neo4j Browser, Aura, drivers and agents. They are
//!   written in the same transaction as their source edge and never read back
//!   as code edges.

mod codec;

use blaster_core::embed;
use blaster_core::model::{Confidence, Edge, EdgeKey, EdgeKind, Node, NodeId, NodeKind};
use blaster_core::store::{coalesce, rank_search, Delta, FileFragment, GraphStore, MemStore, ReplaceStats};
use codec::*;
use relate::{Database, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};

/// Rows per `UNWIND` batch.
const BATCH: usize = 2_000;

const NODE_COLS: &str = "n.id, n.kind, n.lang, n.service, n.name, n.qname, n.file, n.start_line, n.end_line, n.fp, n.props";

#[derive(Debug)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StoreError {}

fn err<E: std::fmt::Debug>(ctx: &str) -> impl FnOnce(E) -> StoreError + '_ {
    move |e| StoreError(format!("{ctx}: {e:?}"))
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Result of [`RelateStore::query_read_only`], already JSON.
#[derive(Debug, Clone)]
pub struct ReadResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub truncated: bool,
}

/// Convert a Relate value to JSON. Nodes and relationships become their
/// properties (embeddings and internal fields omitted) plus labels / type.
pub fn to_json(v: &Value) -> serde_json::Value {
    use serde_json::{json, Map, Value as J};
    let props = |p: &relate::PropertyMap| -> J {
        let mut m = Map::new();
        for (k, v) in p.iter() {
            if k != "emb" && k != "props" {
                m.insert(k.clone(), to_json(v));
            }
        }
        J::Object(m)
    };
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int(i) => json!(i),
        Value::Float(f) => serde_json::Number::from_f64(*f).map(J::Number).unwrap_or(J::Null),
        Value::String(s) => J::String(s.to_string()),
        Value::List(l) => J::Array(l.iter().map(to_json).collect()),
        Value::Map(m) => J::Object(m.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
        Value::Node(n) => json!({"labels": n.labels.as_ref(), "properties": props(&n.properties)}),
        Value::Relationship(r) => json!({"type": r.rel_type, "properties": props(&r.properties)}),
        Value::Path(p) => json!({
            "nodes": p.nodes.iter().map(|n| json!({"labels": n.labels.as_ref(), "properties": props(&n.properties)})).collect::<Vec<_>>(),
            "relationships": p.rels.iter().map(|r| json!({"type": r.rel_type, "properties": props(&r.properties)})).collect::<Vec<_>>(),
        }),
        other => J::String(other.to_string()),
    }
}

/// JSON parameter -> Relate value (scalars, lists and maps).
pub fn from_json(v: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0))),
        J::String(s) => Value::String(s.as_str().into()),
        J::Array(a) => list(a.iter().map(from_json).collect()),
        J::Object(o) => map(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect()),
    }
}

/// Timing of the most recent write transaction (for benchmarks / telemetry).
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteTiming {
    pub delta_ops: usize,
    pub statements: usize,
    pub micros: u128,
}

pub struct RelateStore {
    _db: Database,
    conn: RefCell<relate::Connection>,
    /// Second connection in `AccessMode::Read`: Relate's plan gate refuses
    /// any statement that would write, before it runs. Used for untrusted
    /// (agent / user) Cypher.
    read_conn: RefCell<relate::Connection>,
    mirror: MemStore,
    last_write: Cell<WriteTiming>,
    /// Write-behind: while on, changes go to the mirror and queue here
    /// instead of being written (see [`RelateStore::defer_writes`]).
    defer: bool,
    /// Pieces of queued deltas, applied in order by [`RelateStore::write_step`].
    backlog: VecDeque<Delta>,
}

impl RelateStore {
    /// Open (or create) a store. `":memory:"`, a directory, or a `*.rl` single file.
    /// An existing store is hydrated into the write mirror.
    pub fn open(uri: &str) -> Result<Self> {
        let trace = std::env::var_os("BLASTER_TRACE").is_some();
        let t = std::time::Instant::now();
        let db = Database::open(uri).map_err(err("open"))?;
        if trace {
            eprintln!("[relate] Database::open {:?}", t.elapsed());
        }
        let conn = db.connect().map_err(err("connect"))?;
        let mut read_conn = db.connect().map_err(err("connect"))?;
        read_conn.set_access_mode(relate::AccessMode::Read);
        let mut s = RelateStore {
            _db: db,
            conn: RefCell::new(conn),
            read_conn: RefCell::new(read_conn),
            mirror: MemStore::new(),
            last_write: Cell::new(WriteTiming::default()),
            defer: false,
            backlog: VecDeque::new(),
        };
        let t = std::time::Instant::now();
        s.ensure_schema()?;
        if trace {
            eprintln!("[relate] schema {:?}", t.elapsed());
        }
        s.hydrate()?;
        let t = std::time::Instant::now();
        s.backfill_affects()?;
        if trace {
            eprintln!("[relate] affects check {:?}", t.elapsed());
        }
        s.mirror.enable_journal();
        Ok(s)
    }

    /// Read-only view of the write mirror. It is kept identical to what is
    /// stored in Relate (verified by the equivalence tests), so whole-graph
    /// passes such as the contract linker can read it at memory speed.
    pub fn mirror(&self) -> &MemStore {
        &self.mirror
    }

    pub fn last_write(&self) -> WriteTiming {
        self.last_write.get()
    }

    fn ensure_schema(&self) -> Result<()> {
        for q in [
            "CREATE CONSTRAINT symbol_id IF NOT EXISTS FOR (n:Symbol) REQUIRE n.id IS UNIQUE",
            "CREATE INDEX symbol_name IF NOT EXISTS FOR (n:Symbol) ON (n.name)",
            "CREATE INDEX symbol_qname IF NOT EXISTS FOR (n:Symbol) ON (n.qname)",
            "CREATE INDEX symbol_kind IF NOT EXISTS FOR (n:Symbol) ON (n.kind)",
            &format!(
                "CREATE VECTOR INDEX symbol_emb IF NOT EXISTS FOR (n:Symbol) ON (n.emb) \
                 OPTIONS {{indexConfig: {{`vector.dimensions`: {}, `vector.similarity_function`: 'cosine'}}}}",
                embed::DIM
            ),
        ] {
            self.run(q, BTreeMap::new())?;
        }
        Ok(())
    }

    /// Run one statement and return its rows.
    pub fn run(&self, cypher: &str, params: BTreeMap<String, Value>) -> Result<Vec<Vec<Value>>> {
        let mut c = self.conn.borrow_mut();
        let res = c.query_with_params(cypher, params).map_err(|e| StoreError(format!("{e:?}\n  in: {cypher}")))?;
        Ok(res.rows)
    }

    fn run1(&self, cypher: &str, k: &str, v: Value) -> Result<Vec<Vec<Value>>> {
        self.run(cypher, BTreeMap::from([(k.to_string(), v)]))
    }

    /// Rebuild the write mirror from what is persisted.
    fn hydrate(&mut self) -> Result<()> {
        let trace = std::env::var_os("BLASTER_TRACE").is_some();
        let t = std::time::Instant::now();
        let nodes: Vec<Node> =
            self.run(&format!("MATCH (n:Symbol) RETURN {NODE_COLS}"), BTreeMap::new())?.iter().map(|r| row_to_node(r)).collect::<Result<_>>()?;
        if nodes.is_empty() {
            return Ok(());
        }
        let edges = self.query_edges("MATCH (a:Symbol)-[e]->(b:Symbol)", BTreeMap::new())?;
        if trace {
            eprintln!("[relate] hydrate: read {} nodes, {} edges in {:?}", nodes.len(), edges.len(), t.elapsed());
        }
        let t = std::time::Instant::now();

        let mut contracts = Vec::new();
        let mut by_file: BTreeMap<String, FileFragment> = BTreeMap::new();
        for n in nodes {
            match n.file.clone() {
                Some(f) => by_file.entry(f.clone()).or_insert_with(|| FileFragment { file: f, ..Default::default() }).nodes.push(n),
                None => contracts.push(n),
            }
        }
        let mut passes: BTreeMap<String, Vec<Edge>> = BTreeMap::new();
        for e in edges {
            if e.owner.starts_with("pass:") {
                passes.entry(e.owner.clone()).or_default().push(e);
            } else {
                let o = e.owner.clone();
                by_file.entry(o.clone()).or_insert_with(|| FileFragment { file: o, ..Default::default() }).edges.push(e);
            }
        }
        self.mirror.replace_file(FileFragment { file: "<contracts>".into(), nodes: contracts, edges: vec![] });
        for (_, f) in by_file {
            self.mirror.replace_file(f);
        }
        for (o, es) in passes {
            self.mirror.replace_owned_edges(&o, es);
        }
        if trace {
            eprintln!("[relate] hydrate: mirror built in {:?}", t.elapsed());
        }
        Ok(())
    }

    /// Run untrusted Cypher on the read-only connection. Writes are refused by
    /// Relate before execution; results are capped at `max_rows`.
    pub fn query_read_only(&self, cypher: &str, params: BTreeMap<String, Value>, max_rows: usize) -> Result<ReadResult> {
        let mut c = self.read_conn.borrow_mut();
        let res = c.query_with_params(cypher, params).map_err(|e| StoreError(format!("{e}")))?;
        let truncated = res.rows.len() > max_rows;
        let rows = res.rows.iter().take(max_rows).map(|r| r.iter().map(to_json).collect()).collect();
        Ok(ReadResult { columns: res.header.columns.clone(), rows, truncated })
    }

    /// Stores written before `:AFFECTS` existed get them on open.
    fn backfill_affects(&self) -> Result<()> {
        let edges = self.mirror.all_edges();
        if edges.is_empty() || self.affects_count() > 0 {
            return Ok(());
        }
        let rows: Vec<Value> = edges.iter().flat_map(|e| affects_rows(e.src, e.dst, e.kind, Some(e.confidence))).collect();
        self.conn.borrow_mut().begin().map_err(err("begin"))?;
        match self.batched(PUT_AFFECTS, rows) {
            Ok(_) => self.conn.borrow_mut().commit().map(|_| ()).map_err(err("commit")),
            Err(e) => {
                let _ = self.conn.borrow_mut().rollback();
                Err(e)
            }
        }
    }

    /// Number of derived `:AFFECTS` relationships.
    pub fn affects_count(&self) -> usize {
        self.count("MATCH (:Symbol)-[x:AFFECTS]->(:Symbol) RETURN count(x)")
    }

    /// Re-index many files and persist them in a single transaction
    /// (initial indexing / branch switch).
    pub fn replace_files(&mut self, frags: Vec<FileFragment>) -> Result<ReplaceStats> {
        let mut total = ReplaceStats::default();
        let mut pending = 0usize;
        for f in frags {
            // Commit in bounded transactions: one write of a whole large repo
            // exceeds Relate's per-transaction WAL budget (256 MiB; a
            // 1M-line monorepo needs more, mostly embeddings). Each chunk is
            // the exact delta of the mirror so far, so applying them in order
            // equals one big transaction; a crash mid-load is repaired by the
            // reconcile pass on the next open.
            pending += f.nodes.len() + f.edges.len();
            let s = self.mirror.replace_file(f);
            total.nodes_added += s.nodes_added;
            total.nodes_updated += s.nodes_updated;
            total.nodes_unchanged += s.nodes_unchanged;
            total.nodes_removed += s.nodes_removed;
            total.edges_added += s.edges_added;
            total.edges_removed += s.edges_removed;
            total.edges_unchanged += s.edges_unchanged;
            total.edges_revived += s.edges_revived;
            total.edges_parked += s.edges_parked;
            if pending >= Self::CHUNK_ITEMS {
                self.flush()?;
                pending = 0;
            }
        }
        self.flush()?;
        Ok(total)
    }

    /// Nodes + edges per initial-load transaction (~20 MB of WAL).
    const CHUNK_ITEMS: usize = 20_000;

    fn flush(&mut self) -> Result<()> {
        let d = coalesce(self.mirror.take_journal());
        if self.defer || !self.backlog.is_empty() {
            // keep order: nothing may overtake what is already queued
            self.backlog.extend(split_delta(d, Self::CHUNK_ITEMS));
            return Ok(());
        }
        self.apply(&d)
    }

    /// Write-behind. With `true`, changes are applied to the in-memory mirror
    /// (which then answers every read) and queued; [`Self::write_step`]
    /// persists the queue in bounded transactions. This is how a large
    /// repository is indexed into an empty store: answers are available as
    /// soon as it is parsed, and the durable store fills behind them.
    /// Turning it off keeps the queue; later writes queue behind it.
    pub fn defer_writes(&mut self, on: bool) {
        self.defer = on;
    }

    /// Items queued but not yet in the durable store.
    pub fn backlog(&self) -> usize {
        self.backlog.iter().map(Delta::len).sum()
    }

    /// Persist the next queued piece (one transaction). Returns what is left.
    pub fn write_step(&mut self) -> Result<usize> {
        if let Some(d) = self.backlog.pop_front() {
            if let Err(e) = self.apply(&d) {
                self.backlog.push_front(d);
                return Err(e);
            }
        }
        Ok(self.backlog())
    }

    /// Persist everything queued.
    pub fn write_all(&mut self) -> Result<()> {
        while self.write_step()? > 0 {}
        Ok(())
    }

    /// While the durable store is behind the mirror, reads use the mirror.
    fn behind(&self) -> bool {
        !self.backlog.is_empty()
    }

    fn apply(&self, d: &Delta) -> Result<()> {
        let t0 = std::time::Instant::now();
        if d.is_empty() {
            self.last_write.set(WriteTiming::default());
            return Ok(());
        }
        let mut statements = 0usize;
        self.conn.borrow_mut().begin().map_err(err("begin"))?;
        let r = (|| -> Result<()> {
            // 1. drop edges, per relationship type
            for kind in EdgeKind::ALL {
                let rows: Vec<Value> = d.drop_edges.iter().filter(|k| k.kind == kind).map(edge_key_row).collect();
                let q = format!("UNWIND $rows AS r MATCH (:Symbol {{id: r.src}})-[e:{}]->(:Symbol {{id: r.dst}}) DELETE e", kind.rel_type());
                statements += self.batched(&q, rows)?;
            }
            let affects: Vec<Value> = d.drop_edges.iter().flat_map(|k| affects_rows(k.src, k.dst, k.kind, None)).collect();
            statements += self.batched(DROP_AFFECTS, affects)?;
            // 2. drop nodes
            let ids: Vec<Value> = d.drop_nodes.iter().map(|id| s(&hex(*id))).collect();
            statements += self.batched("UNWIND $rows AS id MATCH (n:Symbol {id: id}) DETACH DELETE n", ids)?;
            // 3. upsert nodes, per label
            for kind in NodeKind::ALL {
                let rows: Vec<Value> = d.put_nodes.iter().filter(|n| n.kind == kind).map(node_row).collect();
                let q = format!(
                    "UNWIND $rows AS r MERGE (n:Symbol {{id: r.id}}) SET n:{}, n.kind = r.kind, n.lang = r.lang, \
                     n.service = r.service, n.name = r.name, n.qname = r.qname, n.file = r.file, \
                     n.start_line = r.start_line, n.end_line = r.end_line, n.fp = r.fp, n.props = r.props, \
                     n.emb = vector(r.emb, {}, FLOAT32)",
                    kind.label(),
                    embed::DIM
                );
                statements += self.batched(&q, rows)?;
            }
            // 4. upsert edges, per relationship type
            for kind in EdgeKind::ALL {
                let rows: Vec<Value> = d.put_edges.iter().filter(|e| e.kind == kind).map(edge_row).collect();
                let q = format!(
                    "UNWIND $rows AS r MATCH (a:Symbol {{id: r.src}}), (b:Symbol {{id: r.dst}}) \
                     MERGE (a)-[e:{}]->(b) SET e.confidence = r.confidence, e.owner = r.owner, e.evidence = r.evidence",
                    kind.rel_type()
                );
                statements += self.batched(&q, rows)?;
            }
            let affects: Vec<Value> = d.put_edges.iter().flat_map(|e| affects_rows(e.src, e.dst, e.kind, Some(e.confidence))).collect();
            statements += self.batched(PUT_AFFECTS, affects)?;
            Ok(())
        })();
        match r {
            Ok(()) => {
                self.conn.borrow_mut().commit().map_err(err("commit"))?;
            }
            Err(e) => {
                let _ = self.conn.borrow_mut().rollback();
                return Err(e);
            }
        }
        self.last_write.set(WriteTiming { delta_ops: d.len(), statements, micros: t0.elapsed().as_micros() });
        Ok(())
    }

    fn batched(&self, cypher: &str, rows: Vec<Value>) -> Result<usize> {
        let mut n = 0;
        for chunk in rows.chunks(BATCH) {
            self.run1(cypher, "rows", list(chunk.to_vec()))?;
            n += 1;
        }
        Ok(n)
    }

    fn query_nodes(&self, cypher: &str, params: BTreeMap<String, Value>) -> Result<Vec<Node>> {
        self.run(cypher, params)?.iter().map(|r| row_to_node(r)).collect()
    }

    fn query_edges(&self, match_clause: &str, params: BTreeMap<String, Value>) -> Result<Vec<Edge>> {
        let q = format!(
            "{} RETURN a.id, b.id, type(e), e.confidence, e.owner, e.evidence",
            match_clause.replace("-[e]->", &format!("-[e:{}]->", code_rel_types()))
        );
        let mut v: Vec<Edge> = self.run(&q, params)?.iter().map(|r| row_to_edge(r)).collect::<Result<_>>()?;
        v.sort_by_key(|e| e.key());
        Ok(v)
    }

    fn count(&self, cypher: &str) -> usize {
        let rows = self.run(cypher, BTreeMap::new()).expect("count query");
        rows.first().and_then(|r| r.first()).and_then(as_int).unwrap_or(0) as usize
    }

    // ---------------------------------------------------------------- Cypher-native extras

    /// Shortest dependency path between two symbols, computed by Relate.
    /// Returns node qualified names along the path (ignoring propagation
    /// semantics – this is the "how are these connected at all" query).
    pub fn shortest_path(&self, from: NodeId, to: NodeId, max_hops: usize) -> Result<Option<Vec<String>>> {
        let q = format!(
            "MATCH p = shortestPath((a:Symbol {{id: $a}})-[*..{max_hops}]-(b:Symbol {{id: $b}})) \
             RETURN [n IN nodes(p) | n.qname]"
        );
        let rows = self.run(&q, BTreeMap::from([("a".into(), s(&hex(from))), ("b".into(), s(&hex(to)))]))?;
        Ok(rows.first().and_then(|r| r.first()).and_then(as_str_list))
    }
}

impl GraphStore for RelateStore {
    fn node(&self, id: NodeId) -> Option<Node> {
        if self.behind() {
            return self.mirror.node(id);
        }
        self.query_nodes(&format!("MATCH (n:Symbol {{id: $id}}) RETURN {NODE_COLS}"), BTreeMap::from([("id".into(), s(&hex(id)))]))
            .expect("node query")
            .into_iter()
            .next()
    }

    fn incoming(&self, id: NodeId) -> Vec<Edge> {
        if self.behind() {
            return self.mirror.incoming(id);
        }
        self.query_edges("MATCH (a:Symbol)-[e]->(b:Symbol {id: $id})", BTreeMap::from([("id".into(), s(&hex(id)))])).expect("incoming query")
    }

    fn outgoing(&self, id: NodeId) -> Vec<Edge> {
        if self.behind() {
            return self.mirror.outgoing(id);
        }
        self.query_edges("MATCH (a:Symbol {id: $id})-[e]->(b:Symbol)", BTreeMap::from([("id".into(), s(&hex(id)))])).expect("outgoing query")
    }

    fn nodes_of_kind(&self, kind: NodeKind) -> Vec<Node> {
        if self.behind() {
            return self.mirror.nodes_of_kind(kind);
        }
        let mut v = self
            .query_nodes(&format!("MATCH (n:Symbol {{kind: $k}}) RETURN {NODE_COLS}"), BTreeMap::from([("k".into(), s(kind.label()))]))
            .expect("nodes_of_kind query");
        v.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name).then(a.id.cmp(&b.id)));
        v
    }

    fn find_by_name(&self, name: &str) -> Vec<Node> {
        if self.behind() {
            return self.mirror.find_by_name(name);
        }
        let mut v = self
            .query_nodes(&format!("MATCH (n:Symbol) WHERE n.name = $q OR n.qname = $q RETURN {NODE_COLS}"), BTreeMap::from([("q".into(), s(name))]))
            .expect("find_by_name query");
        v.sort_by_key(|n| n.id);
        v
    }

    fn node_count(&self) -> usize {
        if self.behind() {
            return self.mirror.node_count();
        }
        self.count("MATCH (n:Symbol) RETURN count(n)")
    }

    fn edge_count(&self) -> usize {
        if self.behind() {
            return self.mirror.edge_count();
        }
        self.count(&format!("MATCH (:Symbol)-[e:{}]->(:Symbol) RETURN count(e)", code_rel_types()))
    }

    fn pending_count(&self) -> usize {
        self.mirror.pending_count()
    }

    /// Vector-index search (Relate `SEARCH … VECTOR INDEX`) plus exact-name hits.
    fn search(&self, query: &str, k: usize) -> Vec<(Node, f64)> {
        if self.behind() {
            return self.mirror.search(query, k);
        }
        let q = format!(
            "MATCH (n:Symbol) SEARCH n IN (VECTOR INDEX symbol_emb FOR vector($q, {}, FLOAT32) LIMIT {}) SCORE AS score \
             RETURN {NODE_COLS}, score",
            embed::DIM,
            k.max(1)
        );
        let rows = self.run(&q, BTreeMap::from([("q".into(), floats(&embed::embed(query)))])).expect("vector search");
        let mut v: Vec<(Node, f64)> = rows
            .iter()
            .filter_map(|r| {
                let n = row_to_node(r).ok()?;
                let score = r.last().and_then(as_float).unwrap_or(0.0);
                Some((n, score))
            })
            .collect();
        for n in self.find_by_name(query) {
            if !v.iter().any(|(x, _)| x.id == n.id) {
                v.push((n, 1.0));
            }
        }
        rank_search(&mut v, query, k);
        v
    }

    fn replace_file(&mut self, frag: FileFragment) -> ReplaceStats {
        let st = self.mirror.replace_file(frag);
        self.flush().expect("relate write");
        st
    }

    fn replace_owned_edges(&mut self, owner: &str, edges: Vec<Edge>) -> ReplaceStats {
        let st = self.mirror.replace_owned_edges(owner, edges);
        self.flush().expect("relate write");
        st
    }

    fn patch_owned_edges(&mut self, owner: &str, put: Vec<Edge>, drop: Vec<EdgeKey>) -> ReplaceStats {
        let st = self.mirror.patch_owned_edges(owner, put, drop);
        self.flush().expect("relate write");
        st
    }
}

// ---------------------------------------------------------------- derived :AFFECTS

/// `CALLS|REFERENCES|…`: every code relationship type (never `AFFECTS`).
fn code_rel_types() -> String {
    EdgeKind::ALL.iter().map(|k| k.rel_type()).collect::<Vec<_>>().join("|")
}

/// Blast radius as one Cypher statement over `:AFFECTS` (seed `$id`, floor
/// `$min`). Confidence of a path = product of its weights; per hit the most
/// credible path wins, ties broken by fewer hops – the same rule as the Rust
/// engine (tested equal for the same floor). `ACYCLIC` and the `allReduce`
/// floor prune while the path grows: a plain `[:AFFECTS*1..12]` enumerates
/// every trail through the cross-language MAPS_TO cliques and explodes.
/// Cheap for `$min >= 0.5`; the engine is the tool for the full 0.2 radius.
pub const CYPHER_BLAST_RADIUS: &str = "MATCH p = ACYCLIC (seed:Symbol {id: $id})(()-[rs:AFFECTS]->()){1,12}(hit:Symbol) \
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= $min) \
WITH hit, reduce(c = 1.0, r IN relationships(p) | c * r.weight) AS conf, length(p) AS hops \
ORDER BY conf DESC, hops ASC \
WITH hit, collect([conf, hops])[0] AS best \
RETURN hit.service AS service, hit.qname AS qname, best[0] AS confidence, best[1] AS hops \
ORDER BY confidence DESC, hops ASC, qname";

/// Split a delta into pieces of at most `max` items that are safe to apply
/// one after another: removals first, then nodes, then edges (whose
/// endpoints then exist).
fn split_delta(d: Delta, max: usize) -> Vec<Delta> {
    let mut out = Vec::new();
    if !d.drop_edges.is_empty() || !d.drop_nodes.is_empty() {
        out.push(Delta { drop_edges: d.drop_edges, drop_nodes: d.drop_nodes, ..Default::default() });
    }
    for c in d.put_nodes.chunks(max.max(1)) {
        out.push(Delta { put_nodes: c.to_vec(), ..Default::default() });
    }
    for c in d.put_edges.chunks(max.max(1)) {
        out.push(Delta { put_edges: c.to_vec(), ..Default::default() });
    }
    out
}

const PUT_AFFECTS: &str = "UNWIND $rows AS r MATCH (a:Symbol {id: r.from}), (b:Symbol {id: r.to}) \
     MERGE (a)-[x:AFFECTS {via: r.via}]->(b) SET x.weight = r.weight, x.confidence = r.confidence";
const DROP_AFFECTS: &str = "UNWIND $rows AS r MATCH (:Symbol {id: r.from})-[x:AFFECTS {via: r.via}]->(:Symbol {id: r.to}) DELETE x";

/// `:AFFECTS` rows for one code edge: one per direction a change travels.
/// `confidence = None` builds key-only rows for deletion.
fn affects_rows(src: NodeId, dst: NodeId, kind: EdgeKind, confidence: Option<Confidence>) -> Vec<Value> {
    let p = kind.propagation();
    let mut out = Vec::new();
    let mut push = |from: NodeId, to: NodeId| {
        let mut m = BTreeMap::new();
        m.insert("from".to_string(), s(&hex(from)));
        m.insert("to".to_string(), s(&hex(to)));
        m.insert("via".to_string(), s(kind.rel_type()));
        if let Some(c) = confidence {
            m.insert("weight".to_string(), Value::Float(c.weight() * p.factor));
            m.insert("confidence".to_string(), s(c.as_str()));
        }
        out.push(map(m));
    };
    if p.to_src {
        push(dst, src);
    }
    if p.to_dst {
        push(src, dst);
    }
    out
}

// ---------------------------------------------------------------- row mapping

fn row_to_node(r: &[Value]) -> Result<Node> {
    let g = |i: usize| r.get(i).and_then(as_string);
    let id = g(0).and_then(|h| unhex(&h)).ok_or_else(|| StoreError(format!("bad node id in {r:?}")))?;
    let kind = g(1).and_then(|k| NodeKind::from_label(&k)).ok_or_else(|| StoreError(format!("bad kind in {r:?}")))?;
    let lang = g(2).and_then(|l| blaster_core::model::Lang::parse(&l)).ok_or_else(|| StoreError(format!("bad lang in {r:?}")))?;
    let span = match (r.get(7).and_then(as_int), r.get(8).and_then(as_int)) {
        (Some(a), Some(b)) => Some(blaster_core::model::Span { start_line: a as u32, end_line: b as u32 }),
        _ => None,
    };
    Ok(Node {
        id,
        kind,
        lang,
        service: g(3).unwrap_or_default(),
        name: g(4).unwrap_or_default(),
        qualified_name: g(5).unwrap_or_default(),
        file: g(6),
        span,
        fingerprint: g(9).and_then(|h| unhex(&h)).map(|n| n.0).unwrap_or(0),
        props: decode_props(&g(10).unwrap_or_default()),
    })
}

fn row_to_edge(r: &[Value]) -> Result<Edge> {
    let g = |i: usize| r.get(i).and_then(as_string);
    let bad = || StoreError(format!("bad edge row {r:?}"));
    Ok(Edge {
        src: g(0).and_then(|h| unhex(&h)).ok_or_else(bad)?,
        dst: g(1).and_then(|h| unhex(&h)).ok_or_else(bad)?,
        kind: g(2).and_then(|t| EdgeKind::from_rel_type(&t)).ok_or_else(bad)?,
        confidence: g(3).and_then(|c| Confidence::parse(&c)).ok_or_else(bad)?,
        owner: g(4).unwrap_or_default(),
        evidence: g(5),
    })
}

fn node_row(n: &Node) -> Value {
    let mut m = BTreeMap::new();
    m.insert("id".to_string(), s(&hex(n.id)));
    m.insert("kind".to_string(), s(n.kind.label()));
    m.insert("lang".to_string(), s(n.lang.as_str()));
    m.insert("service".to_string(), s(&n.service));
    m.insert("name".to_string(), s(&n.name));
    m.insert("qname".to_string(), s(&n.qualified_name));
    m.insert("file".to_string(), n.file.as_deref().map(s).unwrap_or(Value::Null));
    m.insert("start_line".to_string(), n.span.map(|x| int(x.start_line as i64)).unwrap_or(Value::Null));
    m.insert("end_line".to_string(), n.span.map(|x| int(x.end_line as i64)).unwrap_or(Value::Null));
    m.insert("fp".to_string(), s(&format!("{:016x}", n.fingerprint)));
    m.insert("props".to_string(), s(&encode_props(&n.props)));
    m.insert("emb".to_string(), floats(&embed::embed_node(n)));
    map(m)
}

fn edge_row(e: &Edge) -> Value {
    let mut m = BTreeMap::new();
    m.insert("src".to_string(), s(&hex(e.src)));
    m.insert("dst".to_string(), s(&hex(e.dst)));
    m.insert("confidence".to_string(), s(e.confidence.as_str()));
    m.insert("owner".to_string(), s(&e.owner));
    m.insert("evidence".to_string(), e.evidence.as_deref().map(s).unwrap_or(Value::Null));
    map(m)
}

fn edge_key_row(k: &EdgeKey) -> Value {
    map(BTreeMap::from([("src".to_string(), s(&hex(k.src))), ("dst".to_string(), s(&hex(k.dst)))]))
}

fn hex(id: NodeId) -> String {
    format!("{:016x}", id.0)
}

fn unhex(h: &str) -> Option<NodeId> {
    u64::from_str_radix(h, 16).ok().map(NodeId)
}

fn encode_props(p: &BTreeMap<String, String>) -> String {
    // Unit/record separators never appear in identifiers or wire names.
    p.iter().map(|(k, v)| format!("{k}\u{1f}{v}")).collect::<Vec<_>>().join("\u{1e}")
}

fn decode_props(s: &str) -> BTreeMap<String, String> {
    s.split('\u{1e}').filter(|x| !x.is_empty()).filter_map(|kv| kv.split_once('\u{1f}').map(|(k, v)| (k.to_string(), v.to_string()))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn props_round_trip() {
        let p = BTreeMap::from([("wire".to_string(), "total_cents".to_string()), ("x".to_string(), "".to_string())]);
        assert_eq!(decode_props(&encode_props(&p)), p);
        assert!(decode_props("").is_empty());
    }

    #[test]
    fn hex_round_trip() {
        for v in [0u64, 1, u64::MAX, 0xdead_beef] {
            assert_eq!(unhex(&hex(NodeId(v))), Some(NodeId(v)));
        }
    }
}
