//! Golden extractor output for `examples/shopfront`.
//!
//! This is what the tree-sitter extractors are expected to emit for the demo
//! monorepo, written by hand and checked against the source files (line spans
//! included). It serves two purposes:
//!  1. lets the engine, store and MCP layer be built and tested before the
//!     parsers exist, and
//!  2. becomes the conformance oracle for those parsers: each extractor's
//!     output for a file must equal the fragment below.
//!
//! Naming conventions for `qualified_name`:
//! - Go:         `<module-relative package path>.<Type>[.<Member>]`
//! - TypeScript: `<path without extension>#<Symbol>[.<Member>]`
//! - Python:     `<dotted.module>.<Symbol>[.<member>]`
//! - Rust:       `crate::<path>::<Symbol>[::<member>]`
//! - Java:       `<package>.<Type>[.<member>]`, constructors `<Type>.<Type>`

use crate::contract::{endpoint_key, topic_key};
use crate::model::{Confidence, Edge, EdgeKind, Lang, Node, NodeId, NodeKind};
use crate::store::FileFragment;

struct F {
    svc: &'static str,
    lang: Lang,
    file: &'static str,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

impl F {
    fn new(svc: &'static str, lang: Lang, file: &'static str) -> F {
        F { svc, lang, file, nodes: vec![], edges: vec![] }
    }
    /// ID of a code node in the same service/language (possibly another file).
    fn id(&self, kind: NodeKind, qn: &str) -> NodeId {
        NodeId::code(kind, self.lang, self.svc, qn)
    }
    fn def(&mut self, kind: NodeKind, qn: &str, lines: (u32, u32)) -> NodeId {
        let n = Node::code(kind, self.lang, self.svc, qn, self.file).with_span(lines.0, lines.1);
        let id = n.id;
        self.nodes.push(n);
        id
    }
    fn field(&mut self, owner: NodeId, qn: &str, line: u32, wire: Option<&str>) -> NodeId {
        self.field_span(owner, qn, (line, line), wire)
    }
    fn field_span(&mut self, owner: NodeId, qn: &str, lines: (u32, u32), wire: Option<&str>) -> NodeId {
        let mut n = Node::code(NodeKind::Field, self.lang, self.svc, qn, self.file).with_span(lines.0, lines.1);
        if let Some(w) = wire {
            n = n.with_prop("wire", w);
        }
        let id = n.id;
        self.nodes.push(n);
        self.edges.push(Edge::exact(owner, id, EdgeKind::HasField, self.file));
        id
    }
    fn contract(&mut self, kind: NodeKind, key: &str) -> NodeId {
        let n = Node::contract(kind, key);
        let id = n.id;
        self.nodes.push(n);
        id
    }
    fn e(&mut self, src: NodeId, dst: NodeId, kind: EdgeKind) -> &mut Self {
        self.edges.push(Edge::exact(src, dst, kind, self.file));
        self
    }
    fn ec(&mut self, src: NodeId, dst: NodeId, kind: EdgeKind, c: Confidence, why: &str) -> &mut Self {
        self.edges.push(Edge::new(src, dst, kind, c, self.file).with_evidence(why));
        self
    }
    fn done(self) -> FileFragment {
        FileFragment { file: self.file.to_string(), nodes: self.nodes, edges: self.edges }
    }
}

use EdgeKind::*;
use NodeKind::{Field as Fld, Function as Func, Method as Meth, Type as Ty};

const GO: &str = "orders-api";
const WEB: &str = "web";
const ML: &str = "ml-pipeline";
const RS: &str = "fulfillment-worker";
const JV: &str = "billing-service";

pub fn shopfront_fragments() -> Vec<FileFragment> {
    vec![
        go_order(),
        go_store(),
        go_publisher(),
        go_handlers(),
        ts_types(),
        ts_api(),
        ts_money(),
        ts_order_summary(),
        ts_status_badge(),
        ts_customer_link(),
        py_schemas(),
        py_features(),
        py_consumer(),
        rs_events(),
        rs_reserve(),
        rs_main(),
        java_order_placed(),
        java_invoice(),
        java_invoice_service(),
        java_invoice_controller(),
    ]
}

// ---------------------------------------------------------------- orders-api (Go)

pub fn go_order() -> FileFragment {
    let mut f = F::new(GO, Lang::Go, "services/orders-api/internal/model/order.go");
    let t = f.def(Ty, "internal/model.Order", (5, 11));
    f.field(t, "internal/model.Order.ID", 6, Some("id"));
    f.field(t, "internal/model.Order.CustomerID", 7, Some("customer_id"));
    f.field(t, "internal/model.Order.TotalCents", 8, Some("total_cents"));
    f.field(t, "internal/model.Order.Currency", 9, Some("currency"));
    f.field(t, "internal/model.Order.Status", 10, Some("status"));
    f.done()
}

pub fn go_store() -> FileFragment {
    let mut f = F::new(GO, Lang::Go, "services/orders-api/internal/store/store.go");
    let order = f.id(Ty, "internal/model.Order");
    let order_id = f.id(Fld, "internal/model.Order.ID");
    let find = f.def(Func, "internal/store.Find", (17, 25));
    let save = f.def(Func, "internal/store.Save", (27, 31));
    f.e(find, order, UsesType).e(save, order, UsesType).e(save, order_id, References);
    f.done()
}

pub fn go_publisher() -> FileFragment {
    let mut f = F::new(GO, Lang::Go, "services/orders-api/internal/events/publisher.go");
    let order = f.id(Ty, "internal/model.Order");
    f.def(Ty, "internal/events.Producer", (12, 14));
    // interface methods are nodes: calls through the interface resolve to them
    f.def(Meth, "internal/events.Producer.Send", (13, 13));
    let publish = f.def(Func, "internal/events.PublishOrderCreated", (18, 24));
    let topic = f.contract(NodeKind::Topic, &topic_key("orders.created"));
    f.e(publish, order, UsesType).e(publish, topic, Publishes);
    f.ec(topic, order, Payload, Confidence::Contract, "json.Marshal(model.Order) sent to TopicOrderCreated");
    f.done()
}

pub fn go_handlers() -> FileFragment {
    let mut f = F::new(GO, Lang::Go, "services/orders-api/internal/http/handlers.go");
    let order = f.id(Ty, "internal/model.Order");
    let total = f.id(Fld, "internal/model.Order.TotalCents");
    let find = f.id(Func, "internal/store.Find");
    let save = f.id(Func, "internal/store.Save");
    let publish = f.id(Func, "internal/events.PublishOrderCreated");
    let routes = f.def(Func, "internal/http.Routes", (14, 17));
    let get = f.def(Func, "internal/http.GetOrder", (19, 26));
    let create = f.def(Func, "internal/http.CreateOrder", (28, 42));
    let ep_get = f.contract(NodeKind::Endpoint, &endpoint_key("GET", "/api/orders/{id}"));
    let ep_post = f.contract(NodeKind::Endpoint, &endpoint_key("POST", "/api/orders"));
    f.e(routes, get, References).e(routes, create, References);
    f.e(get, find, Calls).e(get, ep_get, Exposes);
    f.ec(ep_get, order, Payload, Confidence::Contract, "Encode(o) where o: model.Order");
    f.e(create, order, UsesType).e(create, total, References).e(create, save, Calls).e(create, publish, Calls);
    f.e(create, ep_post, Exposes);
    f.ec(ep_post, order, Payload, Confidence::Contract, "Decode(&o) / Encode(o) where o: model.Order");
    f.done()
}

// ---------------------------------------------------------------- web (TypeScript)

pub fn ts_types() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/types/order.ts");
    let status_t = f.def(Ty, "src/types/order#OrderStatus", (1, 1));
    let t = f.def(Ty, "src/types/order#Order", (5, 11));
    f.field(t, "src/types/order#Order.id", 6, None);
    f.field(t, "src/types/order#Order.customerId", 7, None);
    f.field(t, "src/types/order#Order.total_cents", 8, None);
    f.field(t, "src/types/order#Order.currency", 9, None);
    let st = f.field(t, "src/types/order#Order.status", 10, None);
    f.e(st, status_t, UsesType);
    f.done()
}

pub fn ts_api() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/api/orders.ts");
    let order = f.id(Ty, "src/types/order#Order");
    let fetch_order = f.def(Func, "src/api/orders#fetchOrder", (3, 7));
    let create = f.def(Func, "src/api/orders#createOrder", (9, 16));
    let ep_get = f.contract(NodeKind::Endpoint, &endpoint_key("GET", "/api/orders/${id}"));
    let ep_post = f.contract(NodeKind::Endpoint, &endpoint_key("POST", "/api/orders"));
    f.e(fetch_order, order, UsesType).e(fetch_order, ep_get, Requests);
    f.ec(ep_get, order, Payload, Confidence::Exact, "fetchOrder(): Promise<Order>");
    f.e(create, order, UsesType).e(create, ep_post, Requests);
    f.ec(ep_post, order, Payload, Confidence::Exact, "createOrder(): Promise<Order>");
    f.done()
}

pub fn ts_money() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/lib/money.ts");
    f.def(Func, "src/lib/money#formatMoney", (1, 3));
    f.done()
}

pub fn ts_order_summary() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/components/OrderSummary.tsx");
    let order = f.id(Ty, "src/types/order#Order");
    let fetch_order = f.id(Func, "src/api/orders#fetchOrder");
    let fmt = f.id(Func, "src/lib/money#formatMoney");
    let badge = f.id(Func, "src/components/StatusBadge#StatusBadge");
    let c = f.def(Func, "src/components/OrderSummary#OrderSummary", (7, 21));
    f.e(c, fetch_order, Calls).e(c, fmt, Calls).e(c, badge, Calls).e(c, order, UsesType);
    for m in ["id", "total_cents", "currency", "status"] {
        let fid = f.id(Fld, &format!("src/types/order#Order.{m}"));
        f.e(c, fid, References);
    }
    f.done()
}

pub fn ts_status_badge() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/components/StatusBadge.tsx");
    let st = f.id(Ty, "src/types/order#OrderStatus");
    let c = f.def(Func, "src/components/StatusBadge#StatusBadge", (10, 12));
    f.e(c, st, UsesType);
    f.done()
}

pub fn ts_customer_link() -> FileFragment {
    let mut f = F::new(WEB, Lang::TypeScript, "services/web/src/components/CustomerLink.tsx");
    let order = f.id(Ty, "src/types/order#Order");
    let cid = f.id(Fld, "src/types/order#Order.customerId");
    let c = f.def(Func, "src/components/CustomerLink#CustomerLink", (3, 5));
    f.e(c, order, UsesType).e(c, cid, References);
    f.done()
}

// ---------------------------------------------------------------- ml-pipeline (Python)

pub fn py_schemas() -> FileFragment {
    let mut f = F::new(ML, Lang::Python, "services/ml-pipeline/pipeline/schemas.py");
    let t = f.def(Ty, "pipeline.schemas.OrderEvent", (5, 11));
    for (m, l) in [("id", 8), ("customer_id", 9), ("total_cents", 10), ("currency", 11)] {
        f.field(t, &format!("pipeline.schemas.OrderEvent.{m}"), l, None);
    }
    f.done()
}

pub fn py_features() -> FileFragment {
    let mut f = F::new(ML, Lang::Python, "services/ml-pipeline/pipeline/features.py");
    let t = f.id(Ty, "pipeline.schemas.OrderEvent");
    let fld = |f: &F, m: &str| f.id(Fld, &format!("pipeline.schemas.OrderEvent.{m}"));
    let (total, cur, cust) = (fld(&f, "total_cents"), fld(&f, "currency"), fld(&f, "customer_id"));
    let basket = f.def(Func, "pipeline.features.basket_value_usd", (6, 7));
    let key = f.def(Func, "pipeline.features.customer_key", (10, 11));
    f.e(basket, t, UsesType).e(basket, total, References).e(basket, cur, References);
    f.e(key, t, UsesType).e(key, cust, References);
    f.done()
}

pub fn py_consumer() -> FileFragment {
    let mut f = F::new(ML, Lang::Python, "services/ml-pipeline/pipeline/consumer.py");
    let t = f.id(Ty, "pipeline.schemas.OrderEvent");
    let basket = f.id(Func, "pipeline.features.basket_value_usd");
    let key = f.id(Func, "pipeline.features.customer_key");
    let handle = f.def(Func, "pipeline.consumer.handle", (9, 11));
    let run = f.def(Func, "pipeline.consumer.run", (14, 17));
    let topic = f.contract(NodeKind::Topic, &topic_key("orders.created"));
    f.e(handle, t, UsesType).e(handle, key, Calls).e(handle, basket, Calls);
    f.e(run, handle, Calls).e(run, topic, Subscribes);
    f.ec(topic, t, Payload, Confidence::Contract, "OrderEvent(**json.loads(raw)) in subscriber handle()");
    f.done()
}

// ---------------------------------------------------------------- fulfillment-worker (Rust)

pub fn rs_events() -> FileFragment {
    let mut f = F::new(RS, Lang::Rust, "services/fulfillment-worker/src/events.rs");
    let t = f.def(Ty, "crate::events::OrderCreated", (8, 13));
    f.field(t, "crate::events::OrderCreated::id", 9, None);
    f.field(t, "crate::events::OrderCreated::amount_cents", 11, Some("total_cents"));
    f.field(t, "crate::events::OrderCreated::status", 12, None);
    f.done()
}

pub fn rs_reserve() -> FileFragment {
    let mut f = F::new(RS, Lang::Rust, "services/fulfillment-worker/src/reserve.rs");
    let t = f.id(Ty, "crate::events::OrderCreated");
    let amount = f.id(Fld, "crate::events::OrderCreated::amount_cents");
    let decision = f.def(Ty, "crate::reserve::Decision", (5, 8));
    let decide = f.def(Func, "crate::reserve::decide", (10, 16));
    f.e(decide, t, UsesType).e(decide, amount, References).e(decide, decision, UsesType);
    f.done()
}

pub fn rs_main() -> FileFragment {
    let mut f = F::new(RS, Lang::Rust, "services/fulfillment-worker/src/main.rs");
    let t = f.id(Ty, "crate::events::OrderCreated");
    let id = f.id(Fld, "crate::events::OrderCreated::id");
    let decide = f.id(Func, "crate::reserve::decide");
    let decision = f.id(Ty, "crate::reserve::Decision");
    let on_msg = f.def(Func, "crate::on_message", (6, 13));
    let main = f.def(Func, "crate::main", (15, 18));
    let topic = f.contract(NodeKind::Topic, &topic_key("orders.created"));
    f.e(on_msg, t, UsesType).e(on_msg, decide, Calls).e(on_msg, id, References).e(on_msg, decision, UsesType);
    f.e(main, on_msg, References).e(main, topic, Subscribes);
    f.ec(topic, t, Payload, Confidence::Contract, "serde_json::from_slice::<OrderCreated> in subscriber callback");
    f.done()
}

// ---------------------------------------------------------------- billing-service (Java, Spring)

fn java(file: &'static str) -> F {
    F::new(JV, Lang::Java, file)
}

pub fn java_order_placed() -> FileFragment {
    let mut f = java("services/billing-service/src/main/java/com/shopfront/billing/OrderPlaced.java");
    let t = f.def(Ty, "com.shopfront.billing.OrderPlaced", (6, 11));
    f.field(t, "com.shopfront.billing.OrderPlaced.id", 7, None);
    f.field(t, "com.shopfront.billing.OrderPlaced.customerId", 8, Some("customer_id"));
    f.field(t, "com.shopfront.billing.OrderPlaced.totalCents", 9, Some("total_cents"));
    f.field(t, "com.shopfront.billing.OrderPlaced.currency", 10, None);
    f.done()
}

pub fn java_invoice() -> FileFragment {
    let mut f = java("services/billing-service/src/main/java/com/shopfront/billing/Invoice.java");
    let t = f.def(Ty, "com.shopfront.billing.Invoice", (5, 26));
    let inv = f.field_span(t, "com.shopfront.billing.Invoice.invoiceId", (6, 7), Some("invoice_id"));
    let order = f.field_span(t, "com.shopfront.billing.Invoice.orderId", (8, 9), Some("order_id"));
    let amount = f.field_span(t, "com.shopfront.billing.Invoice.amountCents", (10, 11), Some("amount_cents"));
    let ctor = f.def(Meth, "com.shopfront.billing.Invoice.Invoice", (13, 17));
    let get_id = f.def(Meth, "com.shopfront.billing.Invoice.getInvoiceId", (19, 21));
    let get_amount = f.def(Meth, "com.shopfront.billing.Invoice.getAmountCents", (23, 25));
    f.e(ctor, inv, References).e(ctor, order, References).e(ctor, amount, References);
    f.e(get_id, inv, References).e(get_amount, amount, References);
    f.done()
}

pub fn java_invoice_service() -> FileFragment {
    let mut f = java("services/billing-service/src/main/java/com/shopfront/billing/InvoiceService.java");
    let placed = f.id(Ty, "com.shopfront.billing.OrderPlaced");
    let invoice = f.id(Ty, "com.shopfront.billing.Invoice");
    let ctor_invoice = f.id(Meth, "com.shopfront.billing.Invoice.Invoice");
    let total = f.id(Fld, "com.shopfront.billing.OrderPlaced.totalCents");
    let id = f.id(Fld, "com.shopfront.billing.OrderPlaced.id");
    let t = f.def(Ty, "com.shopfront.billing.InvoiceService", (7, 28));
    let kafka = f.field(t, "com.shopfront.billing.InvoiceService.kafka", 12, None);
    let ctor = f.def(Meth, "com.shopfront.billing.InvoiceService.InvoiceService", (14, 16));
    let on = f.def(Meth, "com.shopfront.billing.InvoiceService.onOrderPlaced", (18, 22));
    let created = f.contract(NodeKind::Topic, &topic_key("orders.created"));
    let issued = f.contract(NodeKind::Topic, &topic_key("invoices.issued"));
    let issue = f.def(Meth, "com.shopfront.billing.InvoiceService.issue", (24, 27));
    // KafkaTemplate<String, Invoice> in the constructor signature.
    f.e(ctor, kafka, References).e(ctor, invoice, UsesType);
    f.e(on, created, Subscribes).e(on, placed, UsesType).e(on, invoice, UsesType).e(on, issue, Calls).e(on, kafka, References).e(on, issued, Publishes);
    f.ec(created, placed, Payload, Confidence::Contract, "@KafkaListener onOrderPlaced(OrderPlaced)");
    f.ec(issued, invoice, Payload, Confidence::Contract, "send(invoices.issued, Invoice)");
    f.e(issue, placed, UsesType).e(issue, invoice, UsesType).e(issue, total, References).e(issue, id, References).e(issue, ctor_invoice, Calls);
    f.done()
}

pub fn java_invoice_controller() -> FileFragment {
    let mut f = java("services/billing-service/src/main/java/com/shopfront/billing/InvoiceController.java");
    let placed = f.id(Ty, "com.shopfront.billing.OrderPlaced");
    let invoice = f.id(Ty, "com.shopfront.billing.Invoice");
    let service = f.id(Ty, "com.shopfront.billing.InvoiceService");
    let issue = f.id(Meth, "com.shopfront.billing.InvoiceService.issue");
    let t = f.def(Ty, "com.shopfront.billing.InvoiceController", (9, 25));
    let orders = f.field(t, "com.shopfront.billing.InvoiceController.orders", 12, None);
    let invoices = f.field(t, "com.shopfront.billing.InvoiceController.invoices", 13, None);
    f.e(invoices, service, UsesType);
    let ctor = f.def(Meth, "com.shopfront.billing.InvoiceController.InvoiceController", (15, 18));
    let for_order = f.def(Meth, "com.shopfront.billing.InvoiceController.forOrder", (20, 24));
    let get_order = f.contract(NodeKind::Endpoint, &endpoint_key("GET", "/api/orders/{id}"));
    let get_invoice = f.contract(NodeKind::Endpoint, &endpoint_key("GET", "/api/invoices/{orderId}"));
    f.e(ctor, orders, References).e(ctor, invoices, References).e(ctor, service, UsesType);
    f.e(for_order, placed, UsesType).e(for_order, invoice, UsesType).e(for_order, orders, References).e(for_order, invoices, References);
    f.e(for_order, issue, Calls).e(for_order, get_order, Requests).e(for_order, get_invoice, Exposes);
    f.ec(get_order, placed, Payload, Confidence::Contract, "uri(\"/api/orders/{id}\") … OrderPlaced.class");
    f.ec(get_invoice, invoice, Payload, Confidence::Contract, "forOrder() returns Invoice");
    f.done()
}

// ---------------------------------------------------------------- synthetic benchmark workload

/// Deterministic synthetic file for benchmarks: `funcs` Go functions in a
/// chain, each also calling into the next file. `version` changes the body of
/// the first function and (on odd versions) retargets one cross-file call, so
/// a re-index produces a realistic 1 node update + 1–2 edge changes.
pub fn synthetic_fragment(fi: usize, files: usize, funcs: usize, version: u64) -> FileFragment {
    let file = format!("pkg{fi}/f.go");
    let id = |f: usize, j: usize| NodeId::code(NodeKind::Function, Lang::Go, "svc", &format!("pkg{f}.F{j}"));
    let mut nodes = Vec::with_capacity(funcs);
    let mut edges = Vec::with_capacity(funcs * 2);
    for j in 0..funcs {
        let body = if j == 0 { format!("v{version}") } else { "v0".to_string() };
        nodes.push(Node::code(NodeKind::Function, Lang::Go, "svc", &format!("pkg{fi}.F{j}"), &file).with_fingerprint(&body));
        if j + 1 < funcs {
            edges.push(Edge::exact(id(fi, j), id(fi, j + 1), EdgeKind::Calls, &file));
        }
        let callee = if version % 2 == 1 && j == 0 { 1 } else { 0 };
        edges.push(Edge::exact(id(fi, j), id((fi + 1) % files, callee), EdgeKind::Calls, &file));
    }
    FileFragment { file, nodes, edges }
}

/// Deterministic xorshift sequence of file indices for edit benchmarks.
pub fn edit_sequence(files: usize, edits: usize) -> Vec<usize> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..edits)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % files as u64) as usize
        })
        .collect()
}
