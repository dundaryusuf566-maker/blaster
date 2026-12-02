//! End-to-end: start the real `blaster serve` binary, talk MCP over stdio,
//! edit files on disk and observe the answers change – for both the
//! in-memory store and Relate (durable single-file store).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Client {
    fn start(repo: &Path, store: Option<&Path>) -> Client {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_blaster"));
        cmd.arg("serve").arg(repo).args(["--poll-ms", "50"]);
        if let Some(s) = store {
            cmd.arg("--store").arg(s);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("spawn blaster");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut c = Client { child, stdin, stdout, next: 1 };
        let init = c.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        c.notify("notifications/initialized");
        c
    }

    fn notify(&mut self, method: &str) {
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "method": method})).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "server closed stdout");
            let v: Value = serde_json::from_str(&line).expect("valid JSON-RPC line");
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        r["result"].clone()
    }

    fn precise(&mut self, symbol: &str) -> Vec<String> {
        let r = self.tool("blast_radius", json!({"symbol": symbol, "precise_only": true}));
        assert_eq!(r["isError"], false, "{r}");
        let mut v: Vec<String> = r["structuredContent"]["hits_by_service"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|hs| hs.as_array().unwrap().iter().map(|h| h["qualified_name"].as_str().unwrap().to_string()))
            .collect();
        v.sort();
        v
    }

    /// Wait until the watcher has applied at least `n` updates.
    fn wait_updates(&mut self, n: u64) -> Value {
        let t = Instant::now();
        loop {
            let s = self.tool("graph_stats", json!({}));
            if s["structuredContent"]["updates_since_start"].as_u64().unwrap() >= n {
                return s["structuredContent"]["last_update"].clone();
            }
            assert!(t.elapsed() < Duration::from_secs(10), "watcher did not pick up the change");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture(tag: &str) -> PathBuf {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront");
    let dst = std::env::temp_dir().join(format!("blaster-mcp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dst);
    copy_dir(&src, &dst);
    dst
}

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

fn edit(repo: &Path, file: &str, from: &str, to: &str) {
    let p = repo.join(file);
    let s = std::fs::read_to_string(&p).unwrap();
    assert!(s.contains(from), "{file} does not contain {from:?}");
    std::fs::write(&p, s.replace(from, to)).unwrap();
}

fn scenario(store: Option<&Path>, tag: &str) {
    let repo = fixture(tag);
    let mut c = Client::start(&repo, store);

    let tools = c.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["blast_radius", "impact_of_change", "find_symbol", "explain_path", "list_contracts", "cypher", "graph_stats"]);

    // 1. Initial answer: the Go field breaks things in all five services.
    let before = c.precise("internal/model.Order.TotalCents");
    for must in [
        "src/components/OrderSummary#OrderSummary",
        "pipeline.features.basket_value_usd",
        "crate::reserve::decide",
        "internal/http.CreateOrder",
        "com.shopfront.billing.InvoiceService.issue",
    ] {
        assert!(before.contains(&must.to_string()), "{must} missing from {before:?}");
    }

    // 2. Live edit #1 (TS): OrderSummary stops rendering the total.
    edit(&repo, "services/web/src/components/OrderSummary.tsx", "formatMoney(order.total_cents, order.currency)", "order.currency");
    let upd = c.wait_updates(1);
    assert!(upd["total_ms"].as_f64().unwrap() < 1000.0, "{upd}");
    let after = c.precise("internal/model.Order.TotalCents");
    assert!(!after.contains(&"src/components/OrderSummary#OrderSummary".to_string()), "{after:?}");
    assert!(after.contains(&"crate::reserve::decide".to_string()));

    // 3. Live edit #2 (Rust): the worker drops its serde rename -> the contract
    //    bridge disappears and the Rust hits leave the precise blast radius.
    edit(&repo, "services/fulfillment-worker/src/events.rs", "    #[serde(rename = \"total_cents\")]\n", "");
    let upd = c.wait_updates(2);
    assert!(upd["bridge_writes"].as_u64().unwrap() >= 1, "{upd}");
    let after = c.precise("internal/model.Order.TotalCents");
    assert!(!after.iter().any(|q| q.starts_with("crate::")), "{after:?}");

    // 4. impact_of_change on the lines of the Go struct field.
    let r = c.tool("impact_of_change", json!({"file": "services/orders-api/internal/model/order.go", "start_line": 8, "end_line": 8}));
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["seeds"][0]["qualified_name"], "internal/model.Order.TotalCents");

    // 5. find_symbol across languages, explain_path, list_contracts.
    let r = c.tool("find_symbol", json!({"query": "total_cents", "kind": "Field"}));
    let langs: std::collections::BTreeSet<&str> = r["structuredContent"]["matches"].as_array().unwrap().iter().map(|m| m["lang"].as_str().unwrap()).collect();
    assert!(langs.len() >= 4, "{r}");
    let r = c.tool("explain_path", json!({"from": "internal/http.GetOrder", "to": "src/components/OrderSummary#OrderSummary"}));
    assert_eq!(r["structuredContent"]["direction"], "forward", "{r}");
    let r = c.tool("list_contracts", json!({}));
    // GET /api/orders/{}, POST /api/orders, orders.created, GET /api/invoices/{}, invoices.issued
    assert_eq!(r["structuredContent"]["contracts"].as_array().unwrap().len(), 5);

    // 6. Read-only Cypher: answers on Relate, refuses writes, explains on MemStore.
    let r = c.tool(
        "cypher",
        json!({"query": "MATCH (s:Symbol {qname: $q})-[:AFFECTS]->(h) RETURN count(DISTINCT h) AS n", "params": {"q": "internal/model.Order.TotalCents"}}),
    );
    if store.is_some() {
        assert_eq!(r["isError"], false, "{r}");
        assert!(r["structuredContent"]["rows"][0][0].as_i64().unwrap() > 0, "{r}");
        let w = c.tool("cypher", json!({"query": "MATCH (n:Symbol) DETACH DELETE n"}));
        assert_eq!(w["isError"], true, "{w}");
        let s = c.tool("graph_stats", json!({}));
        assert!(s["structuredContent"]["nodes"].as_u64().unwrap() > 40, "write was refused, graph intact");
    } else {
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("--store"));
    }

    // 7. Errors are tool results, not protocol failures.
    let r = c.tool("blast_radius", json!({"symbol": "NoSuchThing"}));
    assert_eq!(r["isError"], true);
    let r = c.request("tools/call", json!({"name": "nope", "arguments": {}}));
    assert_eq!(r["error"]["code"], -32602);

    drop(c);
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn live_mcp_session_in_memory() {
    scenario(None, "mem");
}

#[test]
fn live_mcp_session_relate_store_and_restart() {
    let store = std::env::temp_dir().join(format!("blaster-mcp-{}.rl", std::process::id()));
    let _ = std::fs::remove_file(&store);
    scenario(Some(&store), "relate");

    // Restart on the persisted store with a fresh checkout: the reopened
    // graph is reconciled with disk (edits from the previous session are
    // undone because the fixture is pristine again).
    let repo = fixture("relate2");
    let mut c = Client::start(&repo, Some(&store));
    let p = c.precise("internal/model.Order.TotalCents");
    assert!(p.contains(&"src/components/OrderSummary#OrderSummary".to_string()), "{p:?}");
    assert!(p.contains(&"crate::reserve::decide".to_string()), "{p:?}");
    drop(c);
    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_file(&store);
}
