//! Go extractor.
//!
//! Qualified names: `<module-relative package dir>.<Name>[.<Member>]`.
//! Resolves: module-internal imports, same-package identifiers, local variable
//! types (params, `var x T`, `x := T{}`, `x, err := pkg.F()` via F's return
//! type), struct fields (with `json:"…"` wire names), HTTP route registration
//! (`r.Get("/p", Handler)`, `HandleFunc`), JSON encode/decode sites and
//! message publishing / subscribing with string-constant topics, and gRPC:
//! types in generated `*.pb.go` files are attached to their proto message,
//! methods whose name and request type match an rpc are servers, calls of a
//! method with an rpc's name and request type are clients.

use crate::emit::Emit;
use crate::project::Service;
use crate::proto;
use crate::symbols::{is_publish, is_subscribe, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::{endpoint_key, topic_key};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::HashMap;
use tree_sitter::Node;

struct Ctx<'a> {
    pkg: String,
    /// import alias -> Some(module-relative package dir) | None (external)
    imports: HashMap<String, Option<String>>,
    src: &'a str,
    syms: Option<&'a SymbolTable>,
}

fn qn(pkg: &str, name: &str) -> String {
    if pkg.is_empty() {
        name.to_string()
    } else {
        format!("{pkg}.{name}")
    }
}

impl<'a> Ctx<'a> {
    fn new(svc: &Service, file: &str, root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let pkg = dirname(svc.rel(file)).to_string();
        let mut imports = HashMap::new();
        for spec in descendants_of_kind(root, "import_spec") {
            let Some(p) = field(spec, "path") else { continue };
            let path = unquote(text(p, src)).to_string();
            let mut segs: Vec<&str> = path.split('/').collect();
            if segs.len() > 1 && segs.last().is_some_and(|s| s.len() > 1 && s.starts_with('v') && s[1..].chars().all(|c| c.is_ascii_digit())) {
                segs.pop(); // github.com/go-chi/chi/v5 -> chi
            }
            let alias = field(spec, "name").map(|n| text(n, src).to_string()).unwrap_or_else(|| segs.last().unwrap_or(&"").to_string());
            let dir =
                svc.go_module.as_deref().and_then(|m| if path == m { Some(String::new()) } else { path.strip_prefix(&format!("{m}/")).map(str::to_string) });
            imports.insert(alias, dir);
        }
        Ctx { pkg, imports, src, syms }
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    /// Candidate qualified name of a type expression (unchecked).
    fn type_qn(&self, n: Node) -> Option<String> {
        match n.kind() {
            "pointer_type" | "parenthesized_type" => named_children(n).into_iter().next().and_then(|c| self.type_qn(c)),
            // Collections are typed by their element: `for _, it := range items` then sees `it` as the element.
            "slice_type" | "array_type" => field(n, "element").and_then(|c| self.type_qn(c)),
            "generic_type" => field(n, "type").and_then(|c| self.type_qn(c)),
            "qualified_type" => {
                let alias = self.t(field(n, "package")?);
                let name = self.t(field(n, "name")?);
                match self.imports.get(alias) {
                    Some(Some(dir)) => Some(qn(dir, name)),
                    _ => None,
                }
            }
            "type_identifier" => Some(qn(&self.pkg, self.t(n))),
            _ => None,
        }
    }

    fn known_type(&self, n: Node) -> Option<String> {
        let q = self.type_qn(n)?;
        self.syms.filter(|s| s.is_type(&q)).map(|_| q)
    }

    fn callable(&self, q: &str) -> bool {
        self.syms.is_some_and(|s| s.is_callable(q))
    }

    fn node_kind(&self, q: &str) -> NodeKind {
        match self.syms.and_then(|s| s.kind(q)) {
            Some(SymKind::Method) => NodeKind::Method,
            Some(SymKind::Type) => NodeKind::Type,
            _ => NodeKind::Function,
        }
    }

    fn string_value(&self, n: Node) -> Option<String> {
        match n.kind() {
            "interpreted_string_literal" | "raw_string_literal" => Some(unquote(self.t(n)).to_string()),
            "identifier" => self.syms?.const_str(&qn(&self.pkg, self.t(n))).map(str::to_string),
            "selector_expression" => {
                let alias = self.t(field(n, "operand")?);
                let name = self.t(field(n, "field")?);
                let dir = self.imports.get(alias)?.as_ref()?;
                self.syms?.const_str(&qn(dir, name)).map(str::to_string)
            }
            _ => None,
        }
    }

    fn result_type(&self, f: Node) -> Option<String> {
        let r = field(f, "result")?;
        if r.kind() == "parameter_list" {
            let first = named_children(r).into_iter().find(|c| c.kind() == "parameter_declaration")?;
            self.type_qn(field(first, "type")?)
        } else {
            self.type_qn(r)
        }
    }
}

fn names_of<'t>(n: Node<'t>, field_name: &str) -> Vec<Node<'t>> {
    let mut out = Vec::new();
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            if c.field_name() == Some(field_name) {
                out.push(c.node());
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    out
}

fn json_tag(tag: &str) -> Option<String> {
    let i = tag.find("json:\"")?;
    let rest = &tag[i + 6..];
    let v = &rest[..rest.find('"')?];
    let name = v.split(',').next().unwrap_or("");
    // `json:"-"` keeps the field off the wire (empty wire name).
    (!name.is_empty()).then(|| if name == "-" { String::new() } else { name.to_string() })
}

/// Simple (unqualified) name of a type expression: `*pb.GetCartRequest` ->
/// `GetCartRequest`.
fn type_simple<'a>(ctx: &Ctx<'a>, n: Node) -> Option<&'a str> {
    match n.kind() {
        "pointer_type" | "parenthesized_type" => named_children(n).into_iter().next().and_then(|c| type_simple(ctx, c)),
        "qualified_type" => field(n, "name").map(|x| ctx.t(x)),
        "type_identifier" => Some(ctx.t(n)),
        _ => None,
    }
}

/// The rpc (`pkg.Service/Method`) a Go method name + request type stands for.
fn rpc_for(ctx: &Ctx, method: &str, request_simple: &str) -> Option<String> {
    proto::lookup(ctx.syms?, &proto::grpc_by_method(method, request_simple)).map(str::to_string)
}

fn receiver_type(ctx: &Ctx, m: Node) -> Option<String> {
    let recv = field(m, "receiver")?;
    let pd = named_children(recv).into_iter().find(|c| c.kind() == "parameter_declaration")?;
    let mut t = field(pd, "type")?;
    while t.kind() == "pointer_type" {
        t = named_children(t).into_iter().next()?;
    }
    if t.kind() == "generic_type" {
        t = field(t, "type")?;
    }
    Some(ctx.t(t).to_string())
}

// ---------------------------------------------------------------- pass 1

pub fn declare(svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(svc, file, root, src, None);
    let mut out = Vec::new();
    // `func getTopic() string { if t := os.Getenv("T"); t != "" { return t }; return "orders" }`:
    // the literal it falls back to is the value used unless configured.
    let mut defaults: HashMap<String, String> = HashMap::new();
    for f in named_children(root).into_iter().filter(|n| n.kind() == "function_declaration") {
        let (Some(name), Some(body)) = (field(f, "name"), field(f, "body")) else { continue };
        let lits: Vec<String> = descendants_of_kind(body, "return_statement")
            .into_iter()
            .filter_map(|r| named_children(r).into_iter().next())
            .filter_map(|e| named_children(e).into_iter().next().or(Some(e)))
            .filter_map(|e| ctx.string_value(e))
            .collect();
        if lits.len() == 1 {
            defaults.insert(ctx.t(name).to_string(), lits[0].clone());
        }
    }
    for top in named_children(root) {
        match top.kind() {
            "type_declaration" => {
                for spec in named_children(top).into_iter().filter(|s| matches!(s.kind(), "type_spec" | "type_alias")) {
                    let Some(name) = field(spec, "name") else { continue };
                    let q = qn(&ctx.pkg, ctx.t(name));
                    let mut sym = Sym::new(SymKind::Type);
                    if let Some(st) = field(spec, "type").filter(|t| t.kind() == "struct_type") {
                        for fd in descendants_of_kind(st, "field_declaration") {
                            let ftype = field(fd, "type").and_then(|t| ctx.type_qn(t));
                            for fname in names_of(fd, "name") {
                                let f = ctx.t(fname).to_string();
                                sym.fields.insert(f.clone(), format!("{q}.{f}"));
                                if let Some(t) = &ftype {
                                    sym.field_types.insert(f, t.clone());
                                }
                            }
                        }
                    }
                    let mut iface_methods = Vec::new();
                    if let Some(it) = field(spec, "type").filter(|t| t.kind() == "interface_type") {
                        for m in interface_methods(it) {
                            let mut ms = Sym::new(SymKind::Method);
                            ms.returns = field(m, "result").and_then(|r| ctx.type_qn(r));
                            iface_methods.push((format!("{q}.{}", ctx.t(field(m, "name").expect("named"))), ms));
                            sym.interface_methods.push(ctx.t(field(m, "name").expect("named")).to_string());
                        }
                        sym.is_abstract = true;
                    }
                    out.push((q, sym));
                    out.extend(iface_methods);
                }
            }
            "function_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let mut sym = Sym::new(SymKind::Function);
                sym.returns = ctx.result_type(top);
                out.push((qn(&ctx.pkg, ctx.t(name)), sym));
            }
            "method_declaration" => {
                let (Some(name), Some(recv)) = (field(top, "name"), receiver_type(&ctx, top)) else { continue };
                let mut sym = Sym::new(SymKind::Method);
                sym.returns = ctx.result_type(top);
                out.push((qn(&ctx.pkg, &format!("{recv}.{}", ctx.t(name))), sym));
            }
            "var_declaration" => {
                for spec in descendants_of_kind(top, "var_spec") {
                    let names = names_of(spec, "name");
                    let values: Vec<Node> = field(spec, "value").map(named_children).unwrap_or_default();
                    for (n, v) in names.iter().zip(values.iter()) {
                        let value = ctx.string_value(*v).or_else(|| {
                            let f = field(*v, "function").filter(|_| v.kind() == "call_expression")?;
                            defaults.get(ctx.t(f)).cloned()
                        });
                        if let Some(s) = value {
                            let mut sym = Sym::new(SymKind::Const);
                            sym.value = Some(s);
                            out.push((qn(&ctx.pkg, ctx.t(*n)), sym));
                        }
                    }
                }
            }
            "const_declaration" => {
                for spec in named_children(top).into_iter().filter(|s| s.kind() == "const_spec") {
                    let names = names_of(spec, "name");
                    let values: Vec<Node> = field(spec, "value").map(named_children).unwrap_or_default();
                    for (n, v) in names.iter().zip(values.iter()) {
                        if let Some(s) = ctx.string_value(*v) {
                            let mut sym = Sym::new(SymKind::Const);
                            sym.value = Some(s);
                            out.push((qn(&ctx.pkg, ctx.t(*n)), sym));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- pass 2

#[derive(Default)]
struct FnInfo {
    /// (type qn, evidence) serialised to the wire
    encoded: Vec<(String, String)>,
    /// (type qn, evidence) deserialised from the wire
    decoded: Vec<(String, String)>,
    publishes: Vec<String>,
    subscribes: Vec<String>,
    /// (method, path) of outgoing HTTP requests
    requests: Vec<(String, String)>,
}

struct Route {
    method: String,
    path: String,
    handler: String,
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(svc, file, root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Go, file);
    let mut infos: HashMap<String, (NodeId, FnInfo)> = HashMap::new();
    let mut routes: Vec<Route> = Vec::new();
    // protoc output: its types are the proto messages; its stub methods are
    // neither servers nor clients.
    let generated = file.ends_with(".pb.go");

    for top in named_children(root) {
        match top.kind() {
            "type_declaration" => {
                for spec in named_children(top).into_iter().filter(|s| matches!(s.kind(), "type_spec" | "type_alias")) {
                    let Some(name) = field(spec, "name") else { continue };
                    let q = qn(&ctx.pkg, ctx.t(name));
                    let tid = em.def(NodeKind::Type, &q, line(spec), end_line(spec), ctx.t(spec));
                    // interface methods are what calls through the interface resolve to
                    if let Some(it) = field(spec, "type").filter(|t| t.kind() == "interface_type") {
                        for m in interface_methods(it) {
                            let mq = format!("{q}.{}", ctx.t(field(m, "name").expect("named")));
                            em.def(NodeKind::Method, &mq, line(m), end_line(m), ctx.t(m));
                        }
                    }
                    if generated {
                        if let Some(msg) = proto::lookup(syms, &proto::proto_message(ctx.t(name))) {
                            let c = em.contract(NodeKind::Endpoint, &proto::proto_key(msg));
                            em.edge_c(c, tid, EdgeKind::Payload, Confidence::Exact, Some(format!("generated from message {msg}")));
                        }
                    }
                    if let Some(st) = field(spec, "type").filter(|t| t.kind() == "struct_type") {
                        for fd in descendants_of_kind(st, "field_declaration") {
                            let wire = field(fd, "tag").and_then(|t| json_tag(ctx.t(t)));
                            let ftype = field(fd, "type").and_then(|t| ctx.known_type(t));
                            for fname in names_of(fd, "name") {
                                let fq = format!("{q}.{}", ctx.t(fname));
                                // encoding/json and protobuf never serialise unexported fields
                                // (protoimpl `state`, `sizeCache`, `unknownFields`, ...).
                                let exported = ctx.t(fname).starts_with(|c: char| c.is_ascii_uppercase());
                                let wire = if exported { wire.clone() } else { Some(String::new()) };
                                let fid = em.field(tid, &fq, line(fd), wire.as_deref(), ctx.t(fd));
                                if generated {
                                    em.mark(fid, "generated", "protobuf");
                                }
                                if let Some(ft) = &ftype {
                                    let t = em.id(NodeKind::Type, ft);
                                    em.edge(fid, t, EdgeKind::UsesType);
                                }
                            }
                        }
                    }
                }
            }
            "function_declaration" | "method_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let (q, kind) = if top.kind() == "method_declaration" {
                    let Some(recv) = receiver_type(&ctx, top) else { continue };
                    (qn(&ctx.pkg, &format!("{recv}.{}", ctx.t(name))), NodeKind::Method)
                } else {
                    (qn(&ctx.pkg, ctx.t(name)), NodeKind::Function)
                };
                let fid = em.def(kind, &q, line(top), end_line(top), ctx.t(top));
                if kind == NodeKind::Method {
                    em.dispatch(fid, syms.dispatch_to(&q));
                }
                // gRPC server: `func (s *svc) GetCart(ctx, req *pb.GetCartRequest) …`
                let client_impl = field(top, "parameters").is_some_and(|p| ctx.t(p).contains("CallOption"));
                if kind == NodeKind::Method && !generated && !client_impl {
                    let params: Vec<Node> = field(top, "parameters").map(named_children).unwrap_or_default();
                    let rpc =
                        params.iter().filter_map(|pd| field(*pd, "type")).filter_map(|t| type_simple(&ctx, t)).find_map(|s| rpc_for(&ctx, ctx.t(name), s));
                    if let Some(rpc) = rpc {
                        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(&rpc));
                        em.edge(fid, ep, EdgeKind::Exposes);
                    }
                }
                let mut info = FnInfo::default();
                analyze_fn(&ctx, &mut em, top, fid, &q, &mut info, &mut routes, generated);
                infos.insert(q, (fid, info));
            }
            _ => {}
        }
    }

    // Messaging.
    for (fid, info) in infos.values() {
        for topic in &info.publishes {
            let t = em.contract(NodeKind::Topic, &topic_key(topic));
            em.edge(*fid, t, EdgeKind::Publishes);
            for (ty, ev) in &info.encoded {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(t, tid, EdgeKind::Payload, Confidence::Contract, Some(format!("{ev}, published to {topic}")));
            }
        }
        for topic in &info.subscribes {
            let t = em.contract(NodeKind::Topic, &topic_key(topic));
            em.edge(*fid, t, EdgeKind::Subscribes);
            for (ty, ev) in &info.decoded {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(t, tid, EdgeKind::Payload, Confidence::Contract, Some(ev.clone()));
            }
        }
    }
    // HTTP clients.
    for (fid, info) in infos.values() {
        // What the client marshals / unmarshals travels on the request; with
        // several requests in one function the attribution is a guess.
        let conf = if info.requests.len() == 1 { Confidence::Contract } else { Confidence::Heuristic };
        for (verb, path) in &info.requests {
            let ep = em.contract(NodeKind::Endpoint, &endpoint_key(verb, path));
            em.edge(*fid, ep, EdgeKind::Requests);
            for (ty, ev) in info.encoded.iter().chain(info.decoded.iter()) {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(ep, tid, EdgeKind::Payload, conf, Some(format!("{ev}, client of {verb} {path}")));
            }
        }
    }
    // HTTP serving.
    for r in routes {
        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&r.method, &r.path));
        let hid = em.id(ctx.node_kind(&r.handler), &r.handler);
        em.edge(hid, ep, EdgeKind::Exposes);
        if let Some((_, info)) = infos.get(&r.handler) {
            for (ty, ev) in info.encoded.iter().chain(info.decoded.iter()) {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(ep, tid, EdgeKind::Payload, Confidence::Contract, Some(ev.clone()));
            }
        }
    }
    em.done()
}

/// Receivers that register routes rather than send requests (`r.Get("/p", h)`).
const ROUTE_RECEIVERS: &[&str] = &["r", "router", "mux", "e", "app", "g", "api", "group", "s", "srv", "server"];

/// URL path of a Go expression: literal, constant or `+` concatenation; a
/// leading unknown part (base address) is dropped, unknown later parts become
/// parameters, scheme and host are removed.
fn url_value(ctx: &Ctx, n: Node) -> Option<String> {
    fn pieces(ctx: &Ctx, n: Node, out: &mut Vec<Option<String>>) {
        if n.kind() == "binary_expression" && field(n, "operator").is_some_and(|o| ctx.t(o) == "+") {
            if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) {
                pieces(ctx, l, out);
                pieces(ctx, r, out);
                return;
            }
        }
        out.push(ctx.string_value(n));
    }
    let mut ps = Vec::new();
    pieces(ctx, n, &mut ps);
    if !ps.iter().any(|p| p.is_some()) {
        return None;
    }
    let mut out = String::new();
    for (i, p) in ps.into_iter().enumerate() {
        match p {
            Some(s) => out.push_str(&s),
            None if i == 0 => {}
            None => out.push_str("{p}"),
        }
    }
    if let Some(i) = out.find("://") {
        let after = &out[i + 3..];
        out = after.find('/').map(|j| after[j..].to_string()).unwrap_or_else(|| "/".into());
    }
    out.starts_with('/').then_some(out)
}

const ROUTE_METHODS: &[&str] = &["Get", "Post", "Put", "Delete", "Patch", "GET", "POST", "PUT", "DELETE", "PATCH", "HandleFunc", "Handle"];

fn is_callee(n: Node) -> bool {
    n.parent().is_some_and(|p| p.kind() == "call_expression" && field(p, "function").is_some_and(|f| f.id() == n.id()))
}

/// Method elements of an interface type (embedded interfaces are skipped).
fn interface_methods(it: Node) -> Vec<Node> {
    named_children(it).into_iter().filter(|m| matches!(m.kind(), "method_elem" | "method_spec") && field(*m, "name").is_some()).collect()
}

/// `json.Marshal(map[string]any{"address": addr, "items": items})`: the map
/// literal is the payload. It becomes an anonymous type owned by the calling
/// function, with one field per string key, typed by its value.
fn map_payload(ctx: &Ctx, em: &mut Emit, env: &HashMap<String, String>, own: &str, lit: Node) -> Option<(String, String)> {
    if lit.kind() != "composite_literal" || field(lit, "type")?.kind() != "map_type" {
        return None;
    }
    let body = field(lit, "body")?;
    let q = format!("{own}#payload@{}", line(lit));
    let mut fields = Vec::new();
    for ke in named_children(body).into_iter().filter(|c| c.kind() == "keyed_element") {
        let parts = named_children(ke);
        let (Some(k), Some(v)) = (parts.first(), parts.get(1)) else { continue };
        let Some(key) = ctx.string_value(named_children(*k).into_iter().next().unwrap_or(*k)) else { continue };
        let v = named_children(*v).into_iter().next().filter(|_| v.kind() == "literal_element").unwrap_or(*v);
        let vt = match v.kind() {
            "identifier" => env.get(ctx.t(v)).cloned(),
            "unary_expression" | "composite_literal" => {
                let inner = if v.kind() == "unary_expression" { field(v, "operand")? } else { v };
                field(inner, "type").and_then(|t| ctx.known_type(t))
            }
            _ => None,
        };
        fields.push((key, ke, vt));
    }
    if fields.is_empty() {
        return None;
    }
    let tid = em.def(NodeKind::Type, &q, line(lit), end_line(lit), ctx.t(lit));
    for (key, ke, vt) in fields {
        let fq = format!("{q}.{key}");
        let fid = em.field(tid, &fq, line(ke), Some(&key), ctx.t(ke));
        if let Some(t) = vt {
            let t = em.id(NodeKind::Type, &t);
            em.edge(fid, t, EdgeKind::UsesType);
        }
    }
    Some((q, format!("map literal marshalled at line {}", line(lit))))
}

#[allow(clippy::too_many_arguments)]
fn analyze_fn(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, info: &mut FnInfo, routes: &mut Vec<Route>, generated: bool) {
    let syms = ctx.syms.expect("extract pass");
    let mut env: HashMap<String, String> = HashMap::new();
    for pl in [field(f, "receiver"), field(f, "parameters")].into_iter().flatten() {
        for pd in named_children(pl) {
            if let Some(t) = field(pd, "type").and_then(|t| ctx.known_type(t)) {
                for n in names_of(pd, "name") {
                    env.insert(ctx.t(n).to_string(), t.clone());
                }
            }
        }
    }

    // Value type of an expression, if it is a known module type.
    fn value_type(ctx: &Ctx, env: &HashMap<String, String>, e: Node) -> Option<String> {
        match e.kind() {
            "composite_literal" => field(e, "type").and_then(|t| ctx.known_type(t)),
            "unary_expression" => field(e, "operand").and_then(|o| value_type(ctx, env, o)),
            "parenthesized_expression" => named_children(e).into_iter().next().and_then(|o| value_type(ctx, env, o)),
            // `h.store` where `store` is a typed field
            "selector_expression" => {
                let t = value_type(ctx, env, field(e, "operand")?)?;
                let f = ctx.syms?.field_type(&t, ctx.t(field(e, "field")?))?;
                ctx.syms.filter(|s| s.is_type(f)).map(|_| f.to_string())
            }
            "identifier" => env.get(ctx.t(e)).cloned(),
            "call_expression" => {
                let q = callee_qn(ctx, env, e)?;
                ctx.syms?.returns(&q).filter(|r| ctx.syms.is_some_and(|s| s.is_type(r))).map(str::to_string)
            }
            _ => None,
        }
    }

    fn callee_qn(ctx: &Ctx, env: &HashMap<String, String>, call: Node) -> Option<String> {
        let func = field(call, "function")?;
        match func.kind() {
            "identifier" => Some(qn(&ctx.pkg, ctx.t(func))),
            "selector_expression" => {
                let op = field(func, "operand")?;
                let name = ctx.t(field(func, "field")?);
                if op.kind() == "identifier" {
                    if let Some(Some(dir)) = ctx.imports.get(ctx.t(op)) {
                        return Some(qn(dir, name));
                    }
                    if let Some(t) = env.get(ctx.t(op)) {
                        return Some(format!("{t}.{name}"));
                    }
                    return None;
                }
                // `(&server{}).Method(…)`, `server{}.Method(…)`: an in-process call
                value_type(ctx, env, op).map(|t| format!("{t}.{name}"))
            }
            _ => None,
        }
    }

    let mut events: Vec<Node> = Vec::new();
    walk(f, &mut |n| {
        events.push(n);
        true
    });

    for n in events {
        match n.kind() {
            "qualified_type" | "type_identifier" => {
                if n.kind() == "type_identifier" && n.parent().is_some_and(|p| p.kind() == "qualified_type") {
                    continue;
                }
                if let Some(t) = ctx.known_type(n) {
                    let tid = em.id(NodeKind::Type, &t);
                    em.edge(fid, tid, EdgeKind::UsesType);
                }
            }
            "var_spec" => {
                if let Some(t) = field(n, "type").and_then(|t| ctx.known_type(t)) {
                    for name in names_of(n, "name") {
                        env.insert(ctx.t(name).to_string(), t.clone());
                    }
                } else if let Some(vals) = field(n, "value") {
                    let names = names_of(n, "name");
                    for (name, v) in names.iter().zip(named_children(vals)) {
                        if let Some(t) = value_type(ctx, &env, v) {
                            env.insert(ctx.t(*name).to_string(), t);
                        }
                    }
                }
            }
            "range_clause" => {
                // for _, item := range items  (items typed by its element)
                let left: Vec<Node> = field(n, "left").map(named_children).unwrap_or_default();
                if let (Some(l), Some(r)) = (left.last().filter(|_| left.len() == 2), field(n, "right")) {
                    if let Some(t) = value_type(ctx, &env, r) {
                        env.insert(ctx.t(*l).to_string(), t);
                    }
                }
            }
            "short_var_declaration" => {
                let left: Vec<Node> = field(n, "left").map(named_children).unwrap_or_default();
                let right: Vec<Node> = field(n, "right").map(named_children).unwrap_or_default();
                if right.len() == 1 {
                    if let (Some(l), Some(t)) = (left.first(), value_type(ctx, &env, right[0])) {
                        env.insert(ctx.t(*l).to_string(), t);
                    }
                } else {
                    for (l, r) in left.iter().zip(right.iter()) {
                        if let Some(t) = value_type(ctx, &env, *r) {
                            env.insert(ctx.t(*l).to_string(), t);
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(q) = callee_qn(ctx, &env, n) {
                    if ctx.callable(&q) && q != own {
                        let id = em.id(ctx.node_kind(&q), &q);
                        em.edge(fid, id, EdgeKind::Calls);
                    }
                }
                let Some(func) = field(n, "function") else { continue };
                let method = match func.kind() {
                    "selector_expression" => field(func, "field").map(|x| ctx.t(x)).unwrap_or(""),
                    "identifier" => ctx.t(func),
                    _ => "",
                };
                let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();

                // gRPC client: `c.GetCart(ctx, &pb.GetCartRequest{…})` or with a typed variable.
                // A call through an interface (a generated gRPC client interface) is not in-process.
                let in_process = callee_qn(ctx, &env, n)
                    .is_some_and(|q| ctx.callable(&q) && !q.rsplit_once('.').is_some_and(|(owner, _)| syms.get(owner).is_some_and(|s| s.is_abstract)));
                if !generated && !in_process && func.kind() == "selector_expression" {
                    let rpc = args.iter().find_map(|a| {
                        let inner = if a.kind() == "unary_expression" { field(*a, "operand")? } else { *a };
                        let simple = match inner.kind() {
                            "composite_literal" => field(inner, "type").and_then(|t| type_simple(ctx, t)).map(str::to_string),
                            "identifier" => env.get(ctx.t(inner)).map(|t| t.rsplit('.').next().unwrap_or(t).to_string()),
                            _ => None,
                        }?;
                        rpc_for(ctx, method, &simple)
                    });
                    if let Some(rpc) = rpc {
                        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(&rpc));
                        em.edge(fid, ep, EdgeKind::Requests);
                    }
                }

                // HTTP clients: http.NewRequest[WithContext](ctx, "POST", base+"/p", …), http.Get(url), client.Post(url, …)
                {
                    let req = match method {
                        "NewRequest" => args.first().and_then(|m| ctx.string_value(*m)).zip(args.get(1).copied()),
                        "NewRequestWithContext" => args.get(1).and_then(|m| ctx.string_value(*m)).zip(args.get(2).copied()),
                        "Get" | "Head" | "Post" | "PostForm"
                            if func.kind() == "selector_expression"
                                && args.len() <= 3
                                && !ROUTE_RECEIVERS.contains(&field(func, "operand").map(|o| ctx.t(o)).unwrap_or("")) =>
                        {
                            args.first().map(|u| (method.to_ascii_uppercase().replace("POSTFORM", "POST"), *u))
                        }
                        _ => None,
                    };
                    if let Some((verb, u)) = req {
                        if let Some(path) = url_value(ctx, u) {
                            info.requests.push((verb, path));
                        }
                    }
                }

                if ROUTE_METHODS.contains(&method) && args.len() >= 2 {
                    if let Some(pattern) = ctx.string_value(args[0]) {
                        let (m, path) = if matches!(method, "HandleFunc" | "Handle") {
                            match pattern.split_once(' ') {
                                Some((m, p)) if m.chars().all(|c| c.is_ascii_uppercase()) => (m.to_string(), p.to_string()),
                                _ => ("ANY".to_string(), pattern.clone()),
                            }
                        } else {
                            (method.to_ascii_uppercase(), pattern.clone())
                        };
                        let h = args[args.len() - 1];
                        let hq = match h.kind() {
                            "identifier" => Some(qn(&ctx.pkg, ctx.t(h))),
                            "selector_expression" => field(h, "operand")
                                .zip(field(h, "field"))
                                .and_then(|(o, f)| ctx.imports.get(ctx.t(o)).cloned().flatten().map(|d| qn(&d, ctx.t(f)))),
                            _ => None,
                        };
                        if let Some(hq) = hq.filter(|q| ctx.callable(q)) {
                            routes.push(Route { method: m, path, handler: hq });
                        }
                    }
                }
                let wire_arg = |a: Node| -> Option<(String, String)> {
                    let inner = if a.kind() == "unary_expression" { field(a, "operand")? } else { a };
                    let t = value_type(ctx, &env, inner)?;
                    Some((t.clone(), format!("{method}({}) where {}: {t}", ctx.t(a), ctx.t(inner))))
                };
                match method {
                    "Encode" | "Marshal" | "MarshalIndent" => {
                        if let Some(x) = args.first().and_then(|a| wire_arg(*a)) {
                            info.encoded.push(x);
                        } else if let Some(x) = args.first().and_then(|a| map_payload(ctx, em, &env, own, *a)) {
                            info.encoded.push(x);
                        }
                    }
                    "Decode" => {
                        if let Some(x) = args.first().and_then(|a| wire_arg(*a)) {
                            info.decoded.push(x);
                        }
                    }
                    "Unmarshal" => {
                        if let Some(x) = args.last().and_then(|a| wire_arg(*a)) {
                            info.decoded.push(x);
                        }
                    }
                    _ => {}
                }
                if func.kind() == "selector_expression" && !args.is_empty() {
                    if is_publish(method) {
                        if let Some(t) = ctx.string_value(args[0]) {
                            info.publishes.push(t);
                        }
                    } else if is_subscribe(method) {
                        if let Some(t) = ctx.string_value(args[0]) {
                            info.subscribes.push(t);
                        }
                    }
                }
            }
            "composite_literal"
                if field(n, "type").is_some_and(|t| {
                    let s = ctx.t(t);
                    s.ends_with("ProducerMessage") || s.ends_with("kafka.Message")
                }) =>
            {
                // Sarama `sarama.ProducerMessage{Topic: kafka.Topic, …}`, segmentio `kafka.Message{Topic: …}`
                let Some(body) = field(n, "body") else { continue };
                for ke in named_children(body).into_iter().filter(|c| c.kind() == "keyed_element") {
                    let parts = named_children(ke);
                    let (Some(k), Some(v)) = (parts.first(), parts.get(1)) else { continue };
                    if ctx.t(*k).trim() == "Topic" {
                        let v = named_children(*v).into_iter().next().filter(|_| v.kind() == "literal_element").unwrap_or(*v);
                        if let Some(t) = ctx.string_value(v) {
                            info.publishes.push(t);
                        }
                    }
                }
            }
            "composite_literal" => {
                // `pb.GetCartRequest{UserId: id}` writes the field UserId.
                let Some(t) = field(n, "type").and_then(|t| ctx.known_type(t)) else { continue };
                let Some(body) = field(n, "body") else { continue };
                for ke in named_children(body).into_iter().filter(|c| c.kind() == "keyed_element") {
                    let Some(key) = named_children(ke).into_iter().next() else { continue };
                    let name = ctx.t(key).trim();
                    if let Some(fq) = syms.field(&t, name) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            "selector_expression" => {
                let (Some(op), Some(fl)) = (field(n, "operand"), field(n, "field")) else { continue };
                if op.kind() != "identifier" {
                    continue;
                }
                let name = ctx.t(fl);
                if let Some(t) = env.get(ctx.t(op)) {
                    if let Some(fq) = syms.field(t, name) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                } else if !is_callee(n) {
                    if let Some(Some(dir)) = ctx.imports.get(ctx.t(op)) {
                        let q = qn(dir, name);
                        if ctx.callable(&q) {
                            let id = em.id(ctx.node_kind(&q), &q);
                            em.edge(fid, id, EdgeKind::References);
                        }
                    }
                }
            }
            "identifier" => {
                let as_value = n.parent().is_some_and(|p| matches!(p.kind(), "argument_list" | "keyed_element" | "literal_element" | "return_statement"))
                    || n.parent().is_some_and(|p| {
                        p.kind() == "expression_list"
                            && p.parent().is_some_and(|g| g.kind() != "short_var_declaration" || field(g, "right").is_some_and(|r| r.id() == p.id()))
                    });
                if as_value && !is_callee(n) {
                    let q = qn(&ctx.pkg, ctx.t(n));
                    if ctx.callable(&q) && q != own {
                        let id = em.id(ctx.node_kind(&q), &q);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            _ => {}
        }
    }
}
