//! `blaster serve`: Model Context Protocol server over stdio (JSON-RPC 2.0,
//! one message per line). The graph is kept live by the watcher thread, so
//! every tool call answers against the code as it is on disk *now*.

use crate::engine::{guarded, innermost, lock, nodes_in_file, Engine, UpdateReport, Watcher};
use blaster_core::contract::contracts_of;
use blaster_core::impact::{blast_radius, render_path, ImpactPolicy, ImpactReport, PRECISE};
use blaster_core::model::{EdgeKind, Node, NodeKind};
use blaster_core::store::{in_of_kind, out_of_kind, GraphStore};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Blaster keeps a live, cross-language dependency graph of this repository \
(Go, TypeScript/TSX, Python, Rust) including the wire contracts between services: HTTP routes, \
message topics and JSON/serde field names. Call `blast_radius` (or `impact_of_change` with a file and \
line range) BEFORE editing a type, field, function, endpoint or topic to learn exactly which symbols \
in which services will break, with file:line, a confidence score and the dependency path that explains \
each hit. PRECISE (>= 0.8) hits must be updated together with your change; coarse hits deserve a look. \
Use `find_symbol` when you do not know the exact qualified name, `explain_path` to see how two symbols \
are connected, `list_contracts` for the service map. The graph re-indexes on every file save.";

pub fn run(engine: Engine, mut watcher: Watcher, poll_ms: u64) {
    let init = engine.initial.clone();
    eprintln!(
        "[blaster] indexed {} files in {:.1} ms ({} services, {} nodes, {} edges, {} bridges) – store: {}, changes: {}",
        init.fragments,
        init.total_us() as f64 / 1000.0,
        engine.ix.services.len(),
        engine.store.node_count(),
        engine.store.edge_count(),
        engine.bridge_count(),
        engine.store.describe(),
        watcher.mode()
    );
    let shared = Arc::new(Mutex::new(engine));

    // Watcher thread.
    {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(poll_ms));
            crate::engine::persist_in_background(&mut lock(&shared));
            let changes = watcher.poll();
            if changes.is_empty() {
                continue;
            }
            let mut eng = lock(&shared);
            if let Ok(r) = guarded("file update", || eng.apply(changes)) {
                eprintln!("[blaster] {}", describe_update(&r));
            }
        });
    }

    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}));
                let _ = out.flush();
                continue;
            }
        };
        let resp = {
            let mut eng = lock(&shared);
            guarded("request", || handle(&mut eng, &msg))
                .unwrap_or_else(|e| msg.get("id").cloned().map(|id| json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": e}})))
        };
        if let Some(r) = resp {
            let _ = writeln!(out, "{r}");
            let _ = out.flush();
        }
    }
}

pub fn describe_update(r: &UpdateReport) -> String {
    format!(
        "{} changed -> {} fragment(s), {} graph write(s), {} bridge write(s) in {:.2} ms (parse {:.2}, store {:.2}, link {:.2})",
        r.files.join(", "),
        r.fragments,
        r.graph_writes,
        r.bridge_writes,
        r.total_us() as f64 / 1000.0,
        r.parse_us as f64 / 1000.0,
        r.store_us as f64 / 1000.0,
        r.link_us as f64 / 1000.0
    )
}

/// Handle one JSON-RPC message. Returns `None` for notifications.
pub fn handle(eng: &mut Engine, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let id = id?; // notifications (initialized, cancelled, …) need no answer
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let v = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
            Ok(json!({
                "protocolVersion": v,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "blaster", "title": "Blaster – polyglot blast radius", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_list()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(eng, name, &args) {
                Ok((text, structured)) => Ok(json!({"content": [{"type": "text", "text": text}], "structuredContent": structured, "isError": false})),
                Err(ToolError::Unknown) => Err((-32602, format!("unknown tool `{name}`"))),
                Err(ToolError::Failed(text)) => Ok(json!({"content": [{"type": "text", "text": text}], "isError": true})),
            }
        }
        "resources/list" => Ok(json!({"resources": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
    })
}

fn tool_list() -> Value {
    json!([
        {
            "name": "blast_radius",
            "title": "Blast radius of a change",
            "description": "Which symbols, in which services and languages, are affected if SYMBOL changes. Each hit has file:line, confidence (PRECISE >= 0.8 must be updated with the change; coarse = type-level suspicion) and the dependency path that explains it. Accepts a qualified name (`internal/model.Order.TotalCents`), a short name (`TotalCents`) or `service:qualified_name`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": {"type": "string", "description": "Symbol to change"},
                    "min_confidence": {"type": "number", "minimum": 0, "maximum": 1, "default": 0.2},
                    "precise_only": {"type": "boolean", "default": false},
                    "max_depth": {"type": "integer", "minimum": 1, "default": 12}
                },
                "required": ["symbol"]
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "impact_of_change",
            "title": "Impact of editing a file region",
            "description": "Blast radius of every symbol declared in FILE (optionally only those overlapping START_LINE..END_LINE). Use it with the lines you are about to edit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file": {"type": "string", "description": "Repo-relative path, e.g. services/orders-api/internal/model/order.go"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1},
                    "min_confidence": {"type": "number", "default": 0.2}
                },
                "required": ["file"]
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "find_symbol",
            "title": "Find symbols",
            "description": "Fuzzy lookup of symbols by name across all languages (camelCase/snake_case-insensitive, vector index). Use it to get the exact qualified name for the other tools.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
                    "kind": {"type": "string", "enum": ["Function", "Method", "Type", "Field", "Endpoint", "Topic"]}
                },
                "required": ["query"]
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "explain_path",
            "title": "Explain how two symbols are connected",
            "description": "Does a change to FROM reach TO (or vice versa)? Returns the impact path with confidence, or the plain structural connection if no impact propagates.",
            "inputSchema": {
                "type": "object",
                "properties": {"from": {"type": "string"}, "to": {"type": "string"}},
                "required": ["from", "to"]
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "list_contracts",
            "title": "Service contract map",
            "description": "Every HTTP endpoint and message topic with who serves/publishes it, who calls/subscribes to it, and the payload type each side uses.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "cypher",
            "title": "Read-only Cypher over the code graph",
            "description": "Run a read-only Cypher query on the live graph (Relate store only; writes are refused by the database before they run). Model: (:Symbol {id, kind, lang, service, name, qname, file, start_line, end_line}) with extra labels :Function :Method :Type :Field :Endpoint :Topic; code relationships CALLS REFERENCES USES_TYPE HAS_FIELD EXPOSES REQUESTS PUBLISHES SUBSCRIBES PAYLOAD MAPS_TO {confidence}; derived (a)-[:AFFECTS {weight, via}]->(b) = a change to a reaches b, path confidence = product of weights. Example: MATCH p = ACYCLIC (s:Symbol {qname: $q})(()-[rs:AFFECTS]->()){1,12}(h) WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= 0.8) RETURN DISTINCT h.service, h.qname. Always bound AFFECTS paths with ACYCLIC and an allReduce floor; unbounded variable-length AFFECTS patterns explode. Prefer blast_radius for impact questions; use this for anything else (service maps, naming drift, unused code, counts).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "params": {"type": "object", "description": "Query parameters, e.g. {\"q\": \"internal/model.Order.TotalCents\"}"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 100}
                },
                "required": ["query"]
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "graph_stats",
            "title": "Graph status",
            "description": "Services, node/edge counts, unresolved references and the latency of the last incremental update.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        }
    ])
}

enum ToolError {
    Unknown,
    Failed(String),
}

fn arg_str<'a>(a: &'a Value, k: &str) -> Result<&'a str, ToolError> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| ToolError::Failed(format!("missing string argument `{k}`")))
}

fn call_tool(eng: &mut Engine, name: &str, a: &Value) -> Result<(String, Value), ToolError> {
    match name {
        "blast_radius" => {
            let sym = arg_str(a, "symbol")?;
            let seeds = resolve(eng, sym)?;
            let policy = policy_from(a);
            let r = blast_radius(&eng.store, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &policy);
            Ok(render_report(eng, &r, a.get("precise_only").and_then(Value::as_bool).unwrap_or(false)))
        }
        "impact_of_change" => {
            let file = arg_str(a, "file")?.replace('\\', "/");
            let (lo, hi) =
                (a.get("start_line").and_then(Value::as_u64).unwrap_or(0) as u32, a.get("end_line").and_then(Value::as_u64).unwrap_or(u32::MAX as u64) as u32);
            let in_file = nodes_in_file(&eng.store, &file);
            if in_file.is_empty() {
                return Err(ToolError::Failed(format!("`{file}` has no indexed symbols (is the path repo-relative and in a detected service?)")));
            }
            // Innermost symbols only: editing a field's line changes the field,
            // not (precisely) every user of the enclosing struct.
            let seeds = innermost(&in_file, &[(lo, hi)]);
            if seeds.is_empty() {
                let names: Vec<String> =
                    in_file.iter().filter_map(|n| n.span.map(|s| format!("{} ({}-{})", n.qualified_name, s.start_line, s.end_line))).collect();
                return Err(ToolError::Failed(format!("no symbol overlaps lines {lo}-{hi}; symbols in file: {}", names.join(", "))));
            }
            let r = blast_radius(&eng.store, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &policy_from(a));
            Ok(render_report(eng, &r, false))
        }
        "find_symbol" => {
            let q = arg_str(a, "query")?;
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(10).clamp(1, 50) as usize;
            let kind = a.get("kind").and_then(Value::as_str).and_then(NodeKind::from_label);
            let hits: Vec<(Node, f64)> = eng
                .store
                .search(q, if kind.is_some() { limit * 5 } else { limit })
                .into_iter()
                .filter(|(n, _)| kind.is_none_or(|k| n.kind == k))
                .take(limit)
                .collect();
            let mut text = format!("{} match(es) for {q:?}:\n", hits.len());
            let items: Vec<Value> = hits
                .iter()
                .map(|(n, s)| {
                    text.push_str(&format!("- {:.2} {} {} [{} {}]{}\n", s, n.kind.label(), n.qualified_name, n.service, n.lang.as_str(), loc(n)));
                    node_json(n, Some(*s))
                })
                .collect();
            Ok((text, json!({"query": q, "matches": items})))
        }
        "explain_path" => {
            let from = resolve(eng, arg_str(a, "from")?)?;
            let to = resolve(eng, arg_str(a, "to")?)?;
            let policy = ImpactPolicy { min_confidence: 0.0, max_depth: 64, ..Default::default() };
            for (dir, src, dst) in [("forward", &from, &to), ("reverse", &to, &from)] {
                let r = blast_radius(&eng.store, &src.iter().map(|n| n.id).collect::<Vec<_>>(), &policy);
                if let Some(h) = r.hits.iter().find(|h| dst.iter().any(|d| d.id == h.node.id)) {
                    let path = render_path(&eng.store, &h.path);
                    let text = if dir == "forward" {
                        format!("A change to {} reaches {} (confidence {:.2}, {} hops):\n{path}", src[0].label(), h.node.label(), h.confidence, h.depth)
                    } else {
                        format!(
                            "No impact flows from {} to {}, but the reverse does: a change to {} reaches {} (confidence {:.2}, {} hops):\n{path}",
                            dst[0].label(),
                            src[0].label(),
                            src[0].label(),
                            h.node.label(),
                            h.confidence,
                            h.depth
                        )
                    };
                    return Ok((text, json!({"direction": dir, "confidence": h.confidence, "hops": h.depth, "path": path})));
                }
            }
            match eng.store.connection(from[0].id, to[0].id, 12) {
                Some(p) => Ok((
                    format!(
                        "{} and {} are connected structurally, but no change impact propagates between them:\n{}",
                        from[0].label(),
                        to[0].label(),
                        p.join(" — ")
                    ),
                    json!({"direction": "none", "connection": p}),
                )),
                None => Ok((format!("{} and {} are not connected.", from[0].label(), to[0].label()), json!({"direction": "none", "connection": null}))),
            }
        }
        "list_contracts" => {
            let mut text = String::new();
            let mut items = Vec::new();
            for kind in [NodeKind::Endpoint, NodeKind::Topic] {
                for c in eng.store.nodes_of_kind(kind) {
                    let side = |k: EdgeKind| -> Vec<String> {
                        in_of_kind(&eng.store, c.id, k).iter().filter_map(|e| eng.store.node(e.src)).map(|n| n.label()).collect()
                    };
                    let (producers, consumers) = if kind == NodeKind::Endpoint {
                        (side(EdgeKind::Exposes), side(EdgeKind::Requests))
                    } else {
                        (side(EdgeKind::Publishes), side(EdgeKind::Subscribes))
                    };
                    let payloads: Vec<String> = out_of_kind(&eng.store, c.id, EdgeKind::Payload)
                        .iter()
                        .filter_map(|e| eng.store.node(e.dst).map(|n| format!("{} ({}, {})", n.label(), n.lang.as_str(), e.confidence.as_str())))
                        .collect();
                    text.push_str(&format!(
                        "{} {}\n  {}: {}\n  {}: {}\n  payload: {}\n",
                        kind.label(),
                        c.qualified_name,
                        if kind == NodeKind::Endpoint { "served by" } else { "published by" },
                        or_none(&producers),
                        if kind == NodeKind::Endpoint { "called by" } else { "consumed by" },
                        or_none(&consumers),
                        or_none(&payloads)
                    ));
                    items.push(json!({"kind": kind.label(), "key": c.qualified_name, "producers": producers, "consumers": consumers, "payloads": payloads}));
                }
            }
            Ok((text, json!({"contracts": items})))
        }
        "cypher" => {
            let q = arg_str(a, "query")?;
            let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(100).clamp(1, 1000) as usize;
            let params: std::collections::BTreeMap<String, relate::Value> = a
                .get("params")
                .and_then(Value::as_object)
                .map(|o| o.iter().map(|(k, v)| (k.clone(), blaster_relate::from_json(v))).collect())
                .unwrap_or_default();
            let crate::engine::Backend::Relate(rel) = &eng.store else {
                return Err(ToolError::Failed("Cypher needs the Relate store: start the server with `--store <file>.rl`.".into()));
            };
            let r = rel.query_read_only(q, params, limit).map_err(|e| ToolError::Failed(format!("Cypher error: {e}")))?;
            let behind = rel.backlog();
            let mut text = if behind > 0 {
                format!("note: the store is still being written ({behind} items left), so Cypher sees part of the graph; the other tools are complete.\n")
            } else {
                String::new()
            };
            text += &format!(
                "{} row(s){}\n{}\n",
                r.rows.len(),
                if r.truncated { format!(" (truncated to {limit})") } else { String::new() },
                r.columns.join(" | ")
            );
            for row in &r.rows {
                text.push_str(&row.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(" | "));
                text.push('\n');
            }
            Ok((text, json!({"columns": r.columns, "rows": r.rows, "truncated": r.truncated})))
        }
        "graph_stats" => {
            let counts: BTreeMap<&str, usize> =
                NodeKind::ALL.into_iter().map(|k| (k.label(), eng.store.nodes_of_kind(k).len())).filter(|(_, n)| *n > 0).collect();
            let services: Vec<Value> = eng
                .ix
                .services
                .iter()
                .enumerate()
                .map(|(i, s)| json!({"name": s.name, "lang": s.lang.as_str(), "root": s.root, "files": eng.ix.files().filter(|f| eng.ix.service_of(f) == Some(i)).count()}))
                .collect();
            let last = eng.last.as_ref().map(update_json);
            let v = json!({
                "repo": eng.root.display().to_string(),
                "store": eng.store.describe(),
                "store_path": eng.store_path,
                "services": services,
                "nodes": eng.store.node_count(),
                "edges": eng.store.edge_count(),
                "nodes_by_kind": counts,
                "cross_language_bridges": eng.bridge_count(),
                "unresolved_references": eng.store.pending_count(),
                "durable_store_backlog": eng.persist_backlog(),
                "updates_since_start": eng.updates,
                "initial_index": update_json(&eng.initial),
                "last_update": last
            });
            let text = format!(
                "{} services, {} nodes, {} edges, {} cross-language bridges, {} unresolved – store: {}\ninitial index: {}\nlast update: {}",
                eng.ix.services.len(),
                eng.store.node_count(),
                eng.store.edge_count(),
                eng.bridge_count(),
                eng.store.pending_count(),
                eng.store.describe(),
                describe_update(&eng.initial),
                eng.last.as_ref().map(describe_update).unwrap_or_else(|| "none yet".into())
            );
            Ok((text, v))
        }
        _ => Err(ToolError::Unknown),
    }
}

fn or_none(v: &[String]) -> String {
    if v.is_empty() {
        "–".into()
    } else {
        v.join(", ")
    }
}

fn update_json(r: &UpdateReport) -> Value {
    json!({
        "files": r.files.len(),
        "fragments": r.fragments,
        "graph_writes": r.graph_writes,
        "bridge_writes": r.bridge_writes,
        "parse_ms": r.parse_us as f64 / 1000.0,
        "store_ms": r.store_us as f64 / 1000.0,
        "link_ms": r.link_us as f64 / 1000.0,
        "total_ms": r.total_us() as f64 / 1000.0,
        "at_unix_ms": r.at_unix_ms as u64
    })
}

fn policy_from(a: &Value) -> ImpactPolicy {
    ImpactPolicy {
        min_confidence: a.get("min_confidence").and_then(Value::as_f64).unwrap_or(0.2).clamp(0.0, 1.0),
        max_depth: a.get("max_depth").and_then(Value::as_u64).unwrap_or(12).clamp(1, 64) as usize,
        ..Default::default()
    }
}

/// Qualified name, short name or `service:qualified_name`.
fn resolve(eng: &Engine, sym: &str) -> Result<Vec<Node>, ToolError> {
    let sym = sym.trim();
    let mut v = eng.store.find_by_name(sym);
    if v.is_empty() {
        if let Some((svc, rest)) = sym.split_once(':') {
            if !rest.starts_with(':') && eng.ix.services.iter().any(|s| s.name == svc) {
                v = eng.store.find_by_name(rest).into_iter().filter(|n| n.service == svc).collect();
            }
        }
    }
    if v.is_empty() {
        let sugg: Vec<String> = eng.store.search(sym, 5).into_iter().map(|(n, s)| format!("{} ({:.2})", n.label(), s)).collect();
        return Err(ToolError::Failed(if sugg.is_empty() {
            format!("no symbol named `{sym}`")
        } else {
            format!("no symbol named `{sym}`. Closest matches: {}", sugg.join(", "))
        }));
    }
    Ok(v)
}

fn loc(n: &Node) -> String {
    match (&n.file, n.span) {
        (Some(f), Some(s)) => format!(" {f}:{}", s.start_line),
        _ => String::new(),
    }
}

fn node_json(n: &Node, score: Option<f64>) -> Value {
    let mut v = json!({
        "qualified_name": n.qualified_name,
        "name": n.name,
        "kind": n.kind.label(),
        "lang": n.lang.as_str(),
        "service": if n.service.is_empty() { Value::Null } else { json!(n.service) },
        "file": n.file,
        "line": n.span.map(|s| s.start_line),
    });
    if let Some(s) = score {
        v["score"] = json!((s * 1000.0).round() / 1000.0);
    }
    v
}

fn render_report(eng: &Engine, r: &ImpactReport, precise_only: bool) -> (String, Value) {
    let hits: Vec<_> = r.hits.iter().filter(|h| !precise_only || h.confidence >= PRECISE).collect();
    let precise = hits.iter().filter(|h| h.confidence >= PRECISE).count();
    let services: BTreeSet<&str> = hits.iter().map(|h| h.node.service.as_str()).filter(|s| !s.is_empty()).collect();
    let seeds: Vec<String> = r.seeds.iter().map(|s| format!("{} [{} {}]", s.label(), s.lang.as_str(), s.kind.label())).collect();
    let mut text = format!(
        "Changing {} affects {} symbol(s) in {} service(s): {} PRECISE, {} coarse.\n",
        seeds.join(" + "),
        hits.len(),
        services.len(),
        precise,
        hits.len() - precise
    );
    let mut by_service: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (svc, group) in r.by_service() {
        let group: Vec<_> = group.into_iter().filter(|h| !precise_only || h.confidence >= PRECISE).collect();
        if group.is_empty() {
            continue;
        }
        text.push_str(&format!("\n## {svc}\n"));
        for h in group {
            let tier = if h.confidence >= PRECISE { "PRECISE" } else { "coarse" };
            let path = render_path(&eng.store, &h.path);
            text.push_str(&format!("- [{tier} {:.2}] {} {}{}\n    why: {path}\n", h.confidence, h.node.kind.label(), h.node.qualified_name, loc(&h.node)));
            let mut j = node_json(&h.node, None);
            j["confidence"] = json!((h.confidence * 1000.0).round() / 1000.0);
            j["tier"] = json!(tier);
            j["hops"] = json!(h.depth);
            j["path"] = json!(path);
            j["contracts"] = json!(contracts_of(&eng.store, &h.node).iter().map(|c| c.qualified_name.clone()).collect::<Vec<_>>());
            by_service.entry(svc.clone()).or_default().push(j);
        }
    }
    let v = json!({
        "seeds": r.seeds.iter().map(|n| node_json(n, None)).collect::<Vec<_>>(),
        "total": hits.len(),
        "precise": precise,
        "services": services.into_iter().collect::<Vec<_>>(),
        "hits_by_service": by_service
    });
    (text, v)
}
