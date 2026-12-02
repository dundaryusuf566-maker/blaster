//! End-to-end: start `blaster ui`, use its HTTP API like the page does, and
//! receive a live Server-Sent Event when a file is saved.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.path().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

fn get(addr: &str, path: &str) -> (String, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    let (head, body) = buf.split_once("\r\n\r\n").unwrap();
    (head.to_string(), body.to_string())
}

fn get_json(addr: &str, path: &str) -> Value {
    let (head, body) = get(addr, path);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    serde_json::from_str(&body).unwrap()
}

#[test]
fn ui_api_and_live_events() {
    let repo: PathBuf = std::env::temp_dir().join(format!("blaster-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&repo);
    copy_dir(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront"), &repo);

    let mut child = Command::new(env!("CARGO_BIN_EXE_blaster"))
        .args(["ui"])
        .arg(&repo)
        .args(["--port", "0", "--poll-ms", "50"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let addr = line.trim().rsplit("http://").next().unwrap().to_string();

    // Page is served and self-contained (no external URLs).
    let (head, html) = get(&addr, "/");
    assert!(head.contains("text/html"));
    assert!(html.contains("What breaks if this changes?"));
    assert!(!html.contains("https://"), "UI must work offline");

    let g = get_json(&addr, "/api/graph");
    assert_eq!(g["services"].as_array().unwrap().len(), 5);
    assert_eq!(g["stats"]["bridges"], 28);
    assert_eq!(g["nodes"].as_array().unwrap().len(), 70);

    let s = get_json(&addr, "/api/search?q=totl%20cents");
    assert!(s["matches"][0]["qname"].as_str().unwrap().contains("TotalCents") || s["matches"][0]["name"].as_str().unwrap().contains("total"));

    let b = get_json(&addr, "/api/blast?symbol=internal%2Fmodel.Order.TotalCents");
    let precise = |b: &Value| {
        b["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h["confidence"].as_f64().unwrap() >= 0.8)
            .map(|h| h["qname"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert!(precise(&b).contains(&"src/components/OrderSummary#OrderSummary".to_string()));
    assert!(b["hits"][0]["path"].as_array().is_some());
    let unknown = get_json(&addr, "/api/blast?symbol=Nope");
    assert!(unknown["error"].is_string());
    let (head, _) = get(&addr, "/nope");
    assert!(head.starts_with("HTTP/1.1 404"));

    // Subscribe to live events, then save a file.
    let mut sse = TcpStream::connect(&addr).unwrap();
    write!(sse, "GET /api/events HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut r = BufReader::new(sse);
    let mut l = String::new();
    while !l.starts_with(": connected") {
        l.clear();
        r.read_line(&mut l).unwrap();
    }
    let f = repo.join("services/web/src/components/OrderSummary.tsx");
    let src = std::fs::read_to_string(&f).unwrap();
    std::fs::write(&f, src.replace("formatMoney(order.total_cents, order.currency)", "order.currency")).unwrap();
    let data = loop {
        l.clear();
        r.read_line(&mut l).expect("SSE event within 10 s");
        if let Some(d) = l.strip_prefix("data: ") {
            break serde_json::from_str::<Value>(d.trim()).unwrap();
        }
    };
    assert_eq!(data["files"][0], "services/web/src/components/OrderSummary.tsx");
    assert!(data["graph_writes"].as_u64().unwrap() >= 1);

    let b2 = get_json(&addr, "/api/blast?symbol=internal%2Fmodel.Order.TotalCents");
    assert!(!precise(&b2).contains(&"src/components/OrderSummary#OrderSummary".to_string()));
    assert_eq!(b2["version"], 1);

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&repo);
}
