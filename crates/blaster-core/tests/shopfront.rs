//! End-to-end ground truth for the `examples/shopfront` polyglot monorepo.
//!
//! Each scenario states, for one change, which symbols MUST be reported as
//! precise hits (confidence >= PRECISE), and which MUST NOT be reported at all
//! or only as coarse hits. These expectations were derived by hand from the
//! source files and are the acceptance criteria for every future extractor
//! and storage backend.

use blaster_core::contract::{link_contracts, LINKER_OWNER};
use blaster_core::demo::{self, shopfront_fragments};
use blaster_core::impact::{blast_radius, render_path, ImpactPolicy, ImpactReport};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::{GraphStore, MemStore};
use std::path::PathBuf;

const PRECISE: f64 = 0.8;

fn graph() -> MemStore {
    let mut g = MemStore::new();
    for f in shopfront_fragments() {
        g.replace_file(f);
    }
    link_contracts(&mut g);
    g
}

fn precise(r: &ImpactReport) -> Vec<String> {
    let mut v: Vec<String> = r.hits.iter().filter(|h| h.confidence >= PRECISE).map(|h| h.node.qualified_name.clone()).collect();
    v.sort();
    v
}

fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
    v.sort();
    v
}

fn run(seed: NodeId) -> (MemStore, ImpactReport) {
    let g = graph();
    assert!(g.node(seed).is_some(), "seed must exist");
    let r = blast_radius(&g, &[seed], &ImpactPolicy::default());
    (g, r)
}

#[test]
fn graph_is_fully_resolved() {
    let g = graph();
    assert_eq!(g.pending_count(), 0, "every cross-file reference in the demo must resolve");
    assert!(g.node_count() > 40);
}

#[test]
fn spans_point_at_the_declared_symbol() {
    // Golden fragments must agree with the real source files; this is what
    // tree-sitter extractors will be held to.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront");
    for frag in shopfront_fragments() {
        let src = std::fs::read_to_string(root.join(&frag.file)).unwrap_or_else(|e| panic!("{}: {e}", frag.file));
        let lines: Vec<&str> = src.lines().collect();
        for n in frag.nodes.iter().filter(|n| n.span.is_some()) {
            let s = n.span.unwrap();
            let line = lines.get(s.start_line as usize - 1).unwrap_or_else(|| panic!("{} line {} out of range", frag.file, s.start_line));
            let end = lines.get(s.end_line as usize - 1).unwrap();
            if n.kind == NodeKind::Field {
                // Annotated fields (Java) start at the annotation and end at the declaration.
                assert!(end.contains(&n.name), "{}:{} should declare `{}` but is `{}`", frag.file, s.end_line, n.name, end.trim());
                continue;
            }
            // Java / decorated declarations start at their annotations.
            let decl = lines[s.start_line as usize - 1..s.end_line as usize].iter().find(|l| !l.trim_start().starts_with('@')).unwrap_or(line);
            assert!(decl.contains(&n.name), "{}:{} should declare `{}` but is `{}`", frag.file, s.start_line, n.name, decl.trim());
            if s.end_line > s.start_line {
                assert!(
                    end.trim_start().starts_with('}') || n.lang == Lang::Python,
                    "{}:{} should close `{}` but is `{}`",
                    frag.file,
                    s.end_line,
                    n.name,
                    end.trim()
                );
            }
        }
    }
}

#[test]
fn linker_builds_expected_bridges() {
    let g = graph();
    let go = |f: &str| NodeId::code(NodeKind::Field, Lang::Go, "orders-api", &format!("internal/model.Order.{f}"));
    let ts = |f: &str| NodeId::code(NodeKind::Field, Lang::TypeScript, "web", &format!("src/types/order#Order.{f}"));
    let rs = |f: &str| NodeId::code(NodeKind::Field, Lang::Rust, "fulfillment-worker", &format!("crate::events::OrderCreated::{f}"));

    let bridge = |a: NodeId, b: NodeId| {
        g.outgoing(a).into_iter().chain(g.incoming(a)).find(|e| e.kind == EdgeKind::MapsTo && (e.src == b || e.dst == b)).map(|e| e.confidence)
    };
    assert_eq!(bridge(go("TotalCents"), ts("total_cents")), Some(Confidence::Contract));
    assert_eq!(bridge(go("CustomerID"), ts("customerId")), Some(Confidence::Heuristic), "camelCase drift");
    assert_eq!(bridge(go("TotalCents"), rs("amount_cents")), Some(Confidence::Contract), "serde rename honoured");
    assert_eq!(bridge(go("Currency"), rs("amount_cents")), None);
    // Rust has no currency field: nothing to bridge to.
    assert!(g.outgoing(go("Currency")).iter().chain(g.incoming(go("Currency")).iter()).filter(|e| e.kind == EdgeKind::MapsTo).all(|e| g
        .node(if e.src == go("Currency") { e.dst } else { e.src })
        .unwrap()
        .lang
        != Lang::Rust));
}

/// S1 – change the wire type/name of `Order.TotalCents` in Go.
#[test]
fn s1_go_field_total_cents() {
    let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
    let (g, r) = run(seed);
    assert_eq!(
        precise(&r),
        sorted(&[
            // orders-api: CreateOrder validates `o.TotalCents <= 0`; Routes registers it.
            "internal/http.CreateOrder",
            "internal/http.Routes",
            // POST /api/orders is served by CreateOrder. The TS createOrder() posts
            // `total_cents`; if the Go tag changes, Decode leaves TotalCents = 0 and
            // the server answers 422 -> a real cross-language break (missed in the
            // first hand-written oracle, found by the engine, verified by reading code).
            "POST /api/orders",
            "src/api/orders#createOrder",
            // web
            "src/types/order#Order.total_cents",
            "src/components/OrderSummary#OrderSummary",
            // ml-pipeline
            "pipeline.schemas.OrderEvent.total_cents",
            "pipeline.features.basket_value_usd",
            "pipeline.consumer.handle",
            "pipeline.consumer.run",
            // fulfillment-worker
            "crate::events::OrderCreated::amount_cents",
            "crate::reserve::decide",
            "crate::on_message",
            "crate::main",
            // billing-service (Java): the record component keeps the wire name via
            // @JsonProperty; issue() reads it, the Kafka listener and the REST
            // handler call issue(), and both publish / serve the result.
            "com.shopfront.billing.OrderPlaced.totalCents",
            "com.shopfront.billing.InvoiceService.issue",
            "com.shopfront.billing.InvoiceService.onOrderPlaced",
            "com.shopfront.billing.InvoiceController.forOrder",
            "invoices.issued",
            "GET /api/invoices/{}",
        ]),
        "\n{}",
        dump(&g, &r)
    );

    // Never reached: they do not depend on the field at all.
    for q in ["src/components/StatusBadge#StatusBadge", "src/lib/money#formatMoney", "src/types/order#OrderStatus"] {
        assert!(r.hit(q).is_none(), "{q} must not be impacted");
    }
    // Reached only through "the whole type changed" (coarse) hops.
    for q in ["src/components/CustomerLink#CustomerLink", "pipeline.features.customer_key", "internal/store.Find"] {
        let h = r.hit(q).unwrap_or_else(|| panic!("{q} should be a coarse hit"));
        assert!(h.confidence < PRECISE, "{q} at {}", h.confidence);
    }
    // Explanation for the Rust hit crosses the serde-renamed bridge.
    let p = render_path(&g, &r.hit("crate::reserve::decide").unwrap().path);
    assert!(p.contains("MAPS_TO") && p.contains("amount_cents"), "{p}");
}

/// S2 – rename `Order.CustomerID`: the TS side only matches heuristically.
#[test]
fn s2_go_field_customer_id() {
    let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.CustomerID");
    let (g, r) = run(seed);
    assert_eq!(
        precise(&r),
        sorted(&[
            "pipeline.schemas.OrderEvent.customer_id",
            "pipeline.features.customer_key",
            "pipeline.consumer.handle",
            "pipeline.consumer.run",
            // Java maps it by @JsonProperty("customer_id") but no billing code reads it.
            "com.shopfront.billing.OrderPlaced.customerId",
        ]),
        "\n{}",
        dump(&g, &r)
    );
    let link = r.hit("src/components/CustomerLink#CustomerLink").expect("heuristic hit");
    assert!((link.confidence - 0.6).abs() < 1e-9, "{}", link.confidence);
    assert!(r.hit("crate::reserve::decide").is_none_or(|h| h.confidence < PRECISE));
}

/// S3 – behaviour change inside the Go handler for GET /api/orders/{id}.
#[test]
fn s3_go_handler_get_order() {
    let seed = NodeId::code(NodeKind::Function, Lang::Go, "orders-api", "internal/http.GetOrder");
    let (g, r) = run(seed);
    assert_eq!(
        precise(&r),
        sorted(&[
            "GET /api/orders/{}",
            "internal/http.Routes",
            "src/api/orders#fetchOrder",
            "src/components/OrderSummary#OrderSummary",
            // billing-service fetches the order through RestClient and serves an invoice for it.
            "com.shopfront.billing.InvoiceController.forOrder",
            "GET /api/invoices/{}",
        ]),
        "\n{}",
        dump(&g, &r)
    );
    assert!(r.hits.iter().all(|h| h.node.service != "ml-pipeline" && h.node.service != "fulfillment-worker"));
}

/// Incremental: edit one TS file, the answer changes accordingly, nothing else is rewritten.
#[test]
fn incremental_edit_updates_answer() {
    let mut g = graph();
    let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
    let before = blast_radius(&g, &[seed], &ImpactPolicy::default());
    assert!(before.hit("src/components/OrderSummary#OrderSummary").unwrap().confidence >= PRECISE);

    // Developer stops rendering the total in OrderSummary.tsx.
    let mut frag = demo::ts_order_summary();
    let total_ts = NodeId::code(NodeKind::Field, Lang::TypeScript, "web", "src/types/order#Order.total_cents");
    frag.edges.retain(|e| e.dst != total_ts);
    let st = g.replace_file(frag);
    assert_eq!((st.edges_removed, st.edges_added, st.nodes_added, st.nodes_removed), (1, 0, 0, 0));
    assert_eq!(st.writes(), 1, "{st:?}");

    let after = blast_radius(&g, &[seed], &ImpactPolicy::default());
    let h = after.hit("src/components/OrderSummary#OrderSummary").unwrap();
    assert!(h.confidence < PRECISE, "now only a coarse (type-level) hit: {}", h.confidence);
}

#[test]
fn relinking_is_idempotent_and_reacts_to_contract_changes() {
    let mut g = graph();
    assert_eq!(link_contracts(&mut g).writes(), 0);

    // Rust worker drops its serde rename: wire name becomes `amount_cents`.
    let mut frag = demo::rs_events();
    for n in &mut frag.nodes {
        if n.name == "amount_cents" {
            n.props.remove("wire");
        }
    }
    g.replace_file(frag);
    let st = link_contracts(&mut g);
    assert!(st.edges_removed >= 1, "{st:?}");

    let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
    let r = blast_radius(&g, &[seed], &ImpactPolicy::default());
    assert!(r.hit("crate::reserve::decide").is_none_or(|h| h.confidence < PRECISE), "contract broken -> no precise bridge any more");
    let _ = LINKER_OWNER;
}

fn dump(g: &MemStore, r: &ImpactReport) -> String {
    r.hits.iter().map(|h| format!("{:.3} d{} {:<50} {}", h.confidence, h.depth, h.node.qualified_name, render_path(g, &h.path))).collect::<Vec<_>>().join("\n")
}

#[test]
fn incremental_linker_equals_full_relink_under_random_edits() {
    use blaster_core::contract::{derive_bridges, Linker};
    use blaster_core::demo::edit_sequence;
    use blaster_core::model::{EdgeKind, NodeId, NodeKind};
    use std::collections::BTreeSet;

    let original = shopfront_fragments();
    let mut store = MemStore::new();
    for f in original.iter().cloned() {
        store.replace_file(f);
    }
    let mut linker = Linker::default();
    let all = linker.rebuild(&store);
    assert_eq!(all, derive_bridges(&store));
    store.replace_owned_edges(LINKER_OWNER, all);

    let picks = edit_sequence(original.len(), 400);
    for (k, &i) in picks.iter().enumerate() {
        let mut f = original[i].clone();
        let fields: Vec<NodeId> = f.nodes.iter().filter(|n| n.kind == NodeKind::Field).map(|n| n.id).collect();
        match k % 5 {
            // a field disappears
            0 if !fields.is_empty() => {
                let gone = fields[k % fields.len()];
                f.nodes.retain(|n| n.id != gone);
                f.edges.retain(|e| e.src != gone && e.dst != gone);
            }
            // a wire name changes (to another field's name: creates and breaks matches)
            1 if !fields.is_empty() => {
                let names = ["id", "status", "total_cents", "customer_id", "currency", "renamed"];
                for n in f.nodes.iter_mut().filter(|n| n.kind == NodeKind::Field).take(1 + k % 3) {
                    *n = n.clone().with_prop("wire", names[(k / 5) % names.len()]);
                }
            }
            // the file stops carrying payloads
            2 => f.edges.retain(|e| e.kind != EdgeKind::Payload),
            // the file is deleted
            3 => {
                f.nodes.clear();
                f.edges.clear();
            }
            // back to the original
            _ => {}
        }
        let mut ids: Vec<NodeId> = store.file_touched_ids(&f.file);
        ids.extend(f.nodes.iter().map(|n| n.id));
        ids.extend(f.edges.iter().flat_map(|e| [e.src, e.dst]));
        let mut affected: BTreeSet<NodeId> = Linker::affected(&store, ids.iter().copied());
        store.replace_file(f);
        affected.extend(Linker::affected(&store, ids));
        let (put, drop) = linker.update(&store, &affected);
        assert_eq!(linker.bridges(), derive_bridges(&store), "edit {k} on file {i}");
        // The delta, applied to the store, gives the same edges as a full relink.
        store.patch_owned_edges(LINKER_OWNER, put, drop);
        let in_store: Vec<_> = store.all_edges().into_iter().filter(|e| e.kind == EdgeKind::MapsTo).map(|e| (e.src, e.dst, e.confidence, e.evidence)).collect();
        let expected: Vec<_> = derive_bridges(&store).into_iter().map(|e| (e.src, e.dst, e.confidence, e.evidence)).collect();
        let (mut a, mut b) = (in_store, expected);
        a.sort_by_key(|x| (x.0, x.1));
        b.sort_by_key(|x| (x.0, x.1));
        assert_eq!(a, b, "store after patch, edit {k}");
    }
}
