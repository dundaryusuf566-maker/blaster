//! `blaster ui`: a dependency-free local web UI (std HTTP/1.1 + Server-Sent
//! Events) showing the live graph and blast radius. The page is embedded in
//! the binary; nothing is fetched from the network.

use crate::engine::{guarded, lock, Engine, UpdateReport, Watcher};
use blaster_core::impact::{blast_radius, ImpactPolicy};
use blaster_core::model::{EdgeKind, Node, NodeId, NodeKind};
use blaster_core::store::GraphStore;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const INDEX_HTML: &str = include_str!("../ui/index.html");

type Subscribers = Arc<Mutex<Vec<Sender<String>>>>;

pub fn run(engine: Engine, mut watcher: Watcher, port: u16, poll_ms: u64) {
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| {
        eprintln!("cannot listen on 127.0.0.1:{port}: {e}");
        std::process::exit(1)
    });
    let addr = listener.local_addr().expect("local addr");
    let init = engine.initial.clone();
    println!("Blaster UI: http://{addr}");
    eprintln!(
        "[blaster] indexed {} files in {:.1} ms, store: {}, changes: {}",
        init.fragments,
        init.total_us() as f64 / 1000.0,
        engine.store.describe(),
        watcher.mode()
    );
    let _ = std::io::stdout().flush();

    let shared = Arc::new(Mutex::new(engine));
    let subs: Subscribers = Arc::new(Mutex::new(Vec::new()));

    {
        let shared = Arc::clone(&shared);
        let subs = Arc::clone(&subs);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(poll_ms));
            crate::engine::persist_in_background(&mut lock(&shared));
            let changes = watcher.poll();
            if changes.is_empty() {
                continue;
            }
            let (r, version) = {
                let mut eng = lock(&shared);
                match guarded("file update", || eng.apply(changes)) {
                    Ok(r) => (r, eng.updates),
                    Err(_) => continue,
                }
            };
            eprintln!("[blaster] {}", crate::serve::describe_update(&r));
            let msg = update_event(&r, version).to_string();
            lock(&subs).retain(|tx| tx.send(msg.clone()).is_ok());
        });
    }

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        let subs = Arc::clone(&subs);
        std::thread::spawn(move || {
            let _ = guarded("http request", || handle_conn(stream, &shared, &subs));
        });
    }
}

fn update_event(r: &UpdateReport, version: u64) -> Value {
    json!({
        "version": version,
        "files": r.files,
        "graph_writes": r.graph_writes,
        "bridge_writes": r.bridge_writes,
        "total_ms": (r.total_us() as f64 / 10.0).round() / 100.0,
    })
}

struct Request {
    path: String,
    query: Vec<(String, String)>,
}

impl Request {
    fn q(&self, k: &str) -> Option<&str> {
        self.query.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 3;
                }
                Err(_) => {
                    out.push(b'%');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method != "GET" {
        return None;
    }
    // Drain headers.
    let mut total = 0;
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h).ok()?;
        total += n;
        if n == 0 || h == "\r\n" || h == "\n" || total > 16 * 1024 {
            break;
        }
    }
    let (path, qs) = target.split_once('?').unwrap_or((target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    Some(Request { path: percent_decode(path), query })
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len())?;
    stream.write_all(body)?;
    stream.flush()
}

fn json_resp(stream: &mut TcpStream, v: &Value) -> std::io::Result<()> {
    respond(stream, "200 OK", "application/json; charset=utf-8", v.to_string().as_bytes())
}

fn handle_conn(mut stream: TcpStream, shared: &Arc<Mutex<Engine>>, subs: &Subscribers) -> std::io::Result<()> {
    let Some(req) = read_request(&mut stream) else {
        return respond(&mut stream, "400 Bad Request", "text/plain", b"bad request");
    };
    match req.path.as_str() {
        "/" | "/index.html" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes()),
        "/api/graph" => {
            let v = graph_json(&lock(shared));
            json_resp(&mut stream, &v)
        }
        "/api/blast" => {
            let eng = lock(shared);
            let seeds: Vec<Node> = if let Some(id) = req.q("id").and_then(|h| u64::from_str_radix(h, 16).ok()) {
                eng.store.node(NodeId(id)).into_iter().collect()
            } else if let Some(s) = req.q("symbol") {
                eng.store.find_by_name(s)
            } else {
                vec![]
            };
            if seeds.is_empty() {
                return json_resp(&mut stream, &json!({"error": "Unknown symbol. Search for it first, then pick a match."}));
            }
            let min = req.q("min").and_then(|m| m.parse().ok()).unwrap_or(0.2f64);
            let r = blast_radius(&eng.store, &seeds.iter().map(|n| n.id).collect::<Vec<_>>(), &ImpactPolicy { min_confidence: min, ..Default::default() });
            let hits: Vec<Value> = r
                .hits
                .iter()
                .map(|h| {
                    let mut j = node_json(&h.node);
                    j["confidence"] = json!((h.confidence * 1000.0).round() / 1000.0);
                    j["depth"] = json!(h.depth);
                    j["path"] = json!(h
                        .path
                        .iter()
                        .map(|p| json!({"src": hex(p.edge.src), "dst": hex(p.edge.dst), "kind": p.edge.kind.rel_type(), "forward": p.forward, "confidence": p.edge.confidence.as_str()}))
                        .collect::<Vec<_>>());
                    j
                })
                .collect();
            json_resp(&mut stream, &json!({"version": eng.updates, "seeds": seeds.iter().map(node_json).collect::<Vec<_>>(), "hits": hits}))
        }
        "/api/search" => {
            let eng = lock(shared);
            let q = req.q("q").unwrap_or("");
            let v: Vec<Value> = eng
                .store
                .search(q, 8)
                .into_iter()
                .map(|(n, s)| {
                    let mut j = node_json(&n);
                    j["score"] = json!((s * 1000.0).round() / 1000.0);
                    j
                })
                .collect();
            json_resp(&mut stream, &json!({"query": q, "matches": v}))
        }
        "/api/events" => {
            let (tx, rx) = channel::<String>();
            lock(subs).push(tx);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n: connected\n\n")?;
            stream.flush()?;
            loop {
                match rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(msg) => stream.write_all(format!("event: update\ndata: {msg}\n\n").as_bytes())?,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => stream.write_all(b": keep-alive\n\n")?,
                    Err(_) => return Ok(()),
                }
                stream.flush()?;
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

fn hex(id: NodeId) -> String {
    format!("{:016x}", id.0)
}

fn node_json(n: &Node) -> Value {
    json!({
        "id": hex(n.id),
        "kind": n.kind.label(),
        "lang": n.lang.as_str(),
        "service": n.service,
        "name": n.name,
        "qname": n.qualified_name,
        "file": n.file,
        "line": n.span.map(|s| s.start_line),
        "end": n.span.map(|s| s.end_line),
        "wire": n.props.get("wire"),
    })
}

fn graph_json(eng: &Engine) -> Value {
    let nodes: Vec<Node> = NodeKind::ALL.into_iter().flat_map(|k| eng.store.nodes_of_kind(k)).collect();
    let mut edges = Vec::new();
    for n in &nodes {
        for e in eng.store.outgoing(n.id) {
            if e.kind == EdgeKind::Contains {
                continue;
            }
            edges.push(json!({"src": hex(e.src), "dst": hex(e.dst), "kind": e.kind.rel_type(), "confidence": e.confidence.as_str()}));
        }
    }
    let last = eng.last.as_ref().map(|r| update_event(r, eng.updates));
    json!({
        "version": eng.updates,
        "store": eng.store.describe(),
        "services": eng.ix.services.iter().map(|s| json!({"name": s.name, "lang": s.lang.as_str(), "root": s.root})).collect::<Vec<_>>(),
        "nodes": nodes.iter().map(node_json).collect::<Vec<_>>(),
        "edges": edges,
        "stats": {
            "nodes": nodes.len(),
            "edges": eng.store.edge_count(),
            "bridges": eng.bridge_count(),
            "unresolved": eng.store.pending_count(),
            "initial_ms": (eng.initial.total_us() as f64 / 10.0).round() / 100.0,
        },
        "last_update": last,
    })
}

#[cfg(test)]
mod tests {
    use super::percent_decode;

    #[test]
    fn decodes_queries() {
        assert_eq!(percent_decode("crate%3A%3Areserve%3A%3Adecide"), "crate::reserve::decide");
        assert_eq!(percent_decode("order+total"), "order total");
        assert_eq!(percent_decode("src%2Fapi%2Forders%23fetchOrder"), "src/api/orders#fetchOrder");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }
}
