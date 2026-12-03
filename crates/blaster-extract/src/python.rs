//! Python extractor.
//!
//! Qualified names: `<dotted.module>.<Symbol>[.<member>]`.
//! Resolves: relative / absolute `from … import`, classes (dataclass /
//! pydantic-style annotated fields), function return annotations, local
//! variable types (annotations, constructor calls, calls with known return
//! type), message subscribe / publish with string-constant topics, and
//! deserialisation sites (`T(**json.loads(...))`, `T.model_validate_json(...)`),
//! HTTP servers (FastAPI `@app.get(…)`, Flask `@app.route(…, methods=…)`) with
//! their `response_model` / return type / body parameter as payload, HTTP
//! clients (`requests`, `httpx`, sessions, Locust `self.client`) with f-string
//! and concatenated URLs, and gRPC (`class S(pb2_grpc.XServicer)` servers,
//! `stub.Method(pb2.Request(…))` clients, field access on proto messages).

use crate::emit::Emit;
use crate::project::Service;
use crate::proto;
use crate::symbols::{is_publish, is_subscribe, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::{endpoint_key, topic_key};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeSet, HashMap};
use tree_sitter::Node;

const HTTP_VERBS: &[&str] = &["get", "post", "put", "patch", "delete"];
/// Receivers whose `.get/.post(…)` are HTTP requests (last attribute segment).
const HTTP_CLIENTS: &[&str] = &["requests", "httpx", "client", "session", "http", "api", "async_client", "aclient"];

const DECODE_CLASSMETHODS: &[&str] = &["model_validate", "model_validate_json", "parse_obj", "parse_raw", "from_dict", "from_json"];

struct Ctx<'a> {
    module: String,
    imports: HashMap<String, String>,
    src: &'a str,
    syms: Option<&'a SymbolTable>,
}

fn module_of(svc: &Service, file: &str) -> String {
    let m = strip_ext(svc.rel(file)).replace('/', ".");
    m.strip_suffix(".__init__").map(str::to_string).unwrap_or(m)
}

impl<'a> Ctx<'a> {
    fn new(svc: &Service, file: &str, root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let module = module_of(svc, file);
        let package = if file.ends_with("__init__.py") { module.clone() } else { module.rsplit_once('.').map(|(p, _)| p.to_string()).unwrap_or_default() };
        let mut imports = HashMap::new();
        for imp in named_children(root).into_iter().filter(|n| n.kind() == "import_from_statement") {
            let Some(mn) = field(imp, "module_name") else { continue };
            let base = if mn.kind() == "relative_import" {
                let dots = named_children(mn).into_iter().find(|c| c.kind() == "import_prefix").map(|p| text(p, src).len()).unwrap_or(1);
                let mut b: Vec<&str> = package.split('.').filter(|s| !s.is_empty()).collect();
                for _ in 1..dots {
                    b.pop();
                }
                let mut s = b.join(".");
                if let Some(d) = named_children(mn).into_iter().find(|c| c.kind() == "dotted_name") {
                    if !s.is_empty() {
                        s.push('.');
                    }
                    s.push_str(text(d, src));
                }
                s
            } else {
                text(mn, src).to_string()
            };
            let mut c = imp.walk();
            if c.goto_first_child() {
                loop {
                    if c.field_name() == Some("name") {
                        let n = c.node();
                        let (name, alias) = if n.kind() == "aliased_import" {
                            (field(n, "name").map(|x| text(x, src)).unwrap_or(""), field(n, "alias").map(|x| text(x, src)).unwrap_or(""))
                        } else {
                            (text(n, src), text(n, src))
                        };
                        imports.insert(alias.to_string(), format!("{base}.{name}"));
                    }
                    if !c.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        Ctx { module, imports, src, syms }
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn q(&self, name: &str) -> String {
        format!("{}.{name}", self.module)
    }

    fn resolve(&self, name: &str) -> String {
        self.imports.get(name).cloned().unwrap_or_else(|| self.q(name))
    }

    fn kind(&self, q: &str) -> Option<SymKind> {
        self.syms.and_then(|s| s.kind(q))
    }

    /// Type named by an annotation (`T`, `"T"`, `Optional[T]`, `list[T]`), unchecked.
    fn type_qn(&self, n: Node) -> Option<String> {
        match n.kind() {
            "type" => named_children(n).into_iter().find_map(|c| self.type_qn(c)),
            "identifier" => Some(self.resolve(self.t(n))),
            "string" => Some(self.resolve(unquote(self.t(n)))),
            "generic_type" | "subscript" => named_children(n).into_iter().skip(1).find_map(|c| self.type_qn(c)),
            "type_parameter" => named_children(n).into_iter().find_map(|c| self.type_qn(c)),
            _ => None,
        }
    }

    fn known_type(&self, n: Node) -> Option<String> {
        self.type_qn(n).filter(|q| self.kind(q) == Some(SymKind::Type))
    }

    fn string_value(&self, n: Node) -> Option<String> {
        match n.kind() {
            "string" if !descendants_of_kind(n, "interpolation").is_empty() => None,
            "string" => Some(unquote(self.t(n).trim_start_matches(['b', 'r', 'f', 'B', 'R', 'F'])).to_string()),
            "identifier" => self.syms?.const_str(&self.resolve(self.t(n))).map(str::to_string),
            _ => None,
        }
    }

    /// URL path of an expression: literal, constant, f-string or `+`
    /// concatenation. Unknown parts become `{p}`; a leading unknown part (a
    /// base URL) and any scheme + host are dropped.
    fn url_value(&self, n: Node) -> Option<String> {
        fn pieces<'t>(ctx: &Ctx, n: Node<'t>, out: &mut Vec<Option<String>>) {
            match n.kind() {
                "binary_operator" if children(n).iter().any(|c| c.kind() == "+") => {
                    if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) {
                        pieces(ctx, l, out);
                        pieces(ctx, r, out);
                    }
                }
                "string" if !descendants_of_kind(n, "interpolation").is_empty() => {
                    for c in named_children(n) {
                        match c.kind() {
                            "string_content" => out.push(Some(ctx.t(c).to_string())),
                            "interpolation" => out.push(None),
                            _ => {}
                        }
                    }
                }
                _ => out.push(ctx.string_value(n)),
            }
        }
        let mut ps = Vec::new();
        pieces(self, n, &mut ps);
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
}

fn unwrap_decorated(n: Node) -> Node {
    if n.kind() == "decorated_definition" {
        if let Some(d) = field(n, "definition") {
            return d;
        }
    }
    n
}

fn class_fields<'t>(body: Node<'t>, src: &str) -> Vec<(String, Node<'t>)> {
    let mut v = Vec::new();
    for st in named_children(body).into_iter().filter(|s| s.kind() == "expression_statement") {
        for a in named_children(st).into_iter().filter(|a| a.kind() == "assignment") {
            if let (Some(l), Some(_)) = (field(a, "left"), field(a, "type")) {
                if l.kind() == "identifier" {
                    v.push((text(l, src).to_string(), a));
                }
            }
        }
    }
    v
}

// ---------------------------------------------------------------- pass 1

pub fn declare(svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(svc, file, root, src, None);
    let mut out = Vec::new();
    for top in named_children(root).into_iter().map(unwrap_decorated) {
        match top.kind() {
            "class_definition" => {
                let (Some(name), Some(body)) = (field(top, "name"), field(top, "body")) else { continue };
                let q = ctx.q(ctx.t(name));
                let mut sym = Sym::new(SymKind::Type);
                for (f, _) in class_fields(body, src) {
                    sym.fields.insert(f.clone(), format!("{q}.{f}"));
                }
                for m in named_children(body).into_iter().map(unwrap_decorated).filter(|m| m.kind() == "function_definition") {
                    if let Some(mn) = field(m, "name") {
                        let mut ms = Sym::new(SymKind::Method);
                        ms.returns = field(m, "return_type").and_then(|r| ctx.type_qn(r));
                        out.push((format!("{q}.{}", ctx.t(mn)), ms));
                    }
                }
                out.push((q, sym));
            }
            "function_definition" => {
                let Some(name) = field(top, "name") else { continue };
                let mut sym = Sym::new(SymKind::Function);
                sym.returns = field(top, "return_type").and_then(|r| ctx.type_qn(r));
                out.push((ctx.q(ctx.t(name)), sym));
            }
            "expression_statement" => {
                for a in named_children(top).into_iter().filter(|a| a.kind() == "assignment") {
                    if let (Some(l), Some(r)) = (field(a, "left"), field(a, "right")) {
                        if l.kind() == "identifier" && r.kind() == "string" {
                            let mut sym = Sym::new(SymKind::Const);
                            sym.value = ctx.string_value(r);
                            out.push((ctx.q(ctx.t(l)), sym));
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
    id: Option<NodeId>,
    decodes: Vec<(String, String)>,
    calls: BTreeSet<String>,
    subscribes: Vec<String>,
    publishes: Vec<String>,
    constructs: Vec<(String, String)>,
}

/// HTTP routes declared by decorators on a function: FastAPI
/// `@app.get("/p", response_model=T)` and Flask `@app.route("/p", methods=[…])`.
/// Returns (method, path, explicit response model).
fn decorator_routes(ctx: &Ctx, def: Node) -> Vec<(String, String, Option<String>)> {
    let mut out = Vec::new();
    if def.kind() != "decorated_definition" {
        return out;
    }
    for d in named_children(def).into_iter().filter(|d| d.kind() == "decorator") {
        let Some(call) = named_children(d).into_iter().find(|c| c.kind() == "call") else { continue };
        let Some(func) = field(call, "function").filter(|f| f.kind() == "attribute") else { continue };
        let verb = field(func, "attribute").map(|a| ctx.t(a)).unwrap_or("");
        let args: Vec<Node> = field(call, "arguments").map(named_children).unwrap_or_default();
        let Some(path) = args.first().and_then(|a| ctx.string_value(*a)) else { continue };
        let kw = |k: &str| {
            args.iter().filter(|a| a.kind() == "keyword_argument").find(|a| field(**a, "name").is_some_and(|n| ctx.t(n) == k)).and_then(|a| field(*a, "value"))
        };
        let model = kw("response_model").and_then(|v| ctx.known_type(v));
        if HTTP_VERBS.contains(&verb) {
            out.push((verb.to_ascii_uppercase(), path, model));
        } else if verb == "route" || verb == "api_route" {
            let methods: Vec<String> = kw("methods")
                .map(|l| named_children(l).into_iter().filter_map(|m| ctx.string_value(m)).map(|m| m.to_ascii_uppercase()).collect())
                .unwrap_or_default();
            let methods = if methods.is_empty() { vec!["GET".to_string()] } else { methods };
            out.extend(methods.into_iter().map(|m| (m, path.clone(), model.clone())));
        }
    }
    out
}

/// Payload types of a route handler: explicit model, return annotation, and
/// annotated body parameters that are known types.
fn handler_payloads(ctx: &Ctx, f: Node, model: Option<String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(m) = model {
        out.push((m.clone(), format!("response_model={}", m.rsplit('.').next().unwrap_or(&m))));
    } else if let Some(t) = field(f, "return_type").and_then(|r| ctx.known_type(r)) {
        out.push((t.clone(), format!("returns {}", t.rsplit('.').next().unwrap_or(&t))));
    }
    if let Some(ps) = field(f, "parameters") {
        for p in named_children(ps).into_iter().filter(|p| matches!(p.kind(), "typed_parameter" | "typed_default_parameter")) {
            if let Some(t) = field(p, "type").and_then(|t| ctx.known_type(t)) {
                out.push((t.clone(), format!("body: {}", t.rsplit('.').next().unwrap_or(&t))));
            }
        }
    }
    out
}

/// gRPC service of a servicer class: `class S(demo_pb2_grpc.CartServiceServicer)`.
fn servicer_of<'a>(ctx: &Ctx<'a>, class: Node) -> Option<&'a str> {
    let bases = field(class, "superclasses")?;
    named_children(bases).into_iter().find_map(|b| ctx.t(b).rsplit('.').next().and_then(|n| n.strip_suffix("Servicer")).filter(|s| !s.is_empty()))
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(svc, file, root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Python, file);
    let mut infos: Vec<(String, FnInfo)> = Vec::new();

    for decorated in named_children(root) {
        let top = unwrap_decorated(decorated);
        // HTTP routes on top-level functions.
        if top.kind() == "function_definition" {
            if let Some(name) = field(top, "name") {
                let q = ctx.q(ctx.t(name));
                for (method, path, model) in decorator_routes(&ctx, decorated) {
                    let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&method, &path));
                    let hid = em.id(NodeKind::Function, &q);
                    em.edge(hid, ep, EdgeKind::Exposes);
                    for (t, ev) in handler_payloads(&ctx, top, model) {
                        let tid = em.id(NodeKind::Type, &t);
                        em.edge_c(ep, tid, EdgeKind::Payload, Confidence::Contract, Some(ev));
                    }
                }
            }
        }
        match top.kind() {
            "class_definition" => {
                let (Some(name), Some(body)) = (field(top, "name"), field(top, "body")) else { continue };
                let q = ctx.q(ctx.t(name));
                let tid = em.def(NodeKind::Type, &q, line(top), end_line(top), ctx.t(top));
                let grpc_service = servicer_of(&ctx, top);
                for (f, a) in class_fields(body, src) {
                    let fid = em.field(tid, &format!("{q}.{f}"), line(a), None, ctx.t(a));
                    if let Some(t) = field(a, "type").and_then(|t| ctx.known_type(t)) {
                        let tt = em.id(NodeKind::Type, &t);
                        em.edge(fid, tt, EdgeKind::UsesType);
                    }
                }
                for m in named_children(body).into_iter().map(unwrap_decorated).filter(|m| m.kind() == "function_definition") {
                    let Some(mn) = field(m, "name") else { continue };
                    let mq = format!("{q}.{}", ctx.t(mn));
                    let mid = em.def(NodeKind::Method, &mq, line(m), end_line(m), ctx.t(m));
                    // gRPC servicer method: exposes the rpc; `request` is the proto request message.
                    let rpc = grpc_service.and_then(|s| proto::lookup(syms, &proto::grpc_by_service(s, ctx.t(mn)))).map(str::to_string);
                    let request = rpc.as_ref().and_then(|r| proto::lookup(syms, &proto::grpc_request(r))).map(str::to_string);
                    if let Some(rpc) = &rpc {
                        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                        em.edge(mid, ep, EdgeKind::Exposes);
                    }
                    let info = analyze_fn(&ctx, &mut em, m, mid, &mq, Some(&q), request.as_deref());
                    infos.push((mq, info));
                }
            }
            "function_definition" => {
                let Some(name) = field(top, "name") else { continue };
                let q = ctx.q(ctx.t(name));
                let fid = em.def(NodeKind::Function, &q, line(top), end_line(top), ctx.t(top));
                let info = analyze_fn(&ctx, &mut em, top, fid, &q, None, None);
                infos.push((q, info));
            }
            _ => {}
        }
    }

    // A subscriber's payload type comes from deserialisation sites in the
    // subscribing function or in same-file functions it calls (one hop).
    let by_name: HashMap<&str, &FnInfo> = infos.iter().map(|(q, i)| (q.as_str(), i)).collect();
    for (_, info) in &infos {
        let fid = info.id.expect("set");
        let mut decodes: Vec<(String, String)> = info.decodes.clone();
        for c in &info.calls {
            if let Some(ci) = by_name.get(c.as_str()) {
                decodes.extend(ci.decodes.iter().cloned());
            }
        }
        for topic in &info.subscribes {
            let t = em.contract(NodeKind::Topic, &topic_key(topic));
            em.edge(fid, t, EdgeKind::Subscribes);
            for (ty, ev) in &decodes {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(t, tid, EdgeKind::Payload, Confidence::Contract, Some(format!("{ev} in subscriber of {topic}")));
            }
        }
        for topic in &info.publishes {
            let t = em.contract(NodeKind::Topic, &topic_key(topic));
            em.edge(fid, t, EdgeKind::Publishes);
            for (ty, ev) in &info.constructs {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(t, tid, EdgeKind::Payload, Confidence::Heuristic, Some(format!("{ev} built in publisher of {topic}")));
            }
        }
    }
    em.done()
}

fn is_callee(n: Node) -> bool {
    n.parent().is_some_and(|p| p.kind() == "call" && field(p, "function").is_some_and(|f| f.id() == n.id()))
}

fn analyze_fn(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, class: Option<&str>, grpc_request: Option<&str>) -> FnInfo {
    let syms = ctx.syms.expect("extract pass");
    let mut info = FnInfo { id: Some(fid), ..Default::default() };
    let mut env: HashMap<String, String> = HashMap::new();
    // variable -> proto message (its fields are proto nodes)
    let mut proto_env: HashMap<String, String> = HashMap::new();
    if let Some(c) = class {
        env.insert("self".into(), c.to_string());
    }
    if let Some(req) = grpc_request {
        // def Method(self, request, context): the second parameter
        let names: Vec<Node> = field(f, "parameters").map(named_children).unwrap_or_default();
        if let Some(p) = names.get(1).filter(|p| p.kind() == "identifier") {
            proto_env.insert(ctx.t(*p).to_string(), req.to_string());
        }
    }
    let proto_ref = |em: &mut Emit, msg: &str, name: &str| {
        if let Some(fq) = proto::field_of(syms, msg, name) {
            let id = proto::proto_id(NodeKind::Field, fq);
            em.edge(fid, id, EdgeKind::References);
        }
    };
    if let Some(ps) = field(f, "parameters") {
        for p in named_children(ps) {
            if matches!(p.kind(), "typed_parameter" | "typed_default_parameter") {
                let name = field(p, "name").or_else(|| named_children(p).into_iter().find(|c| c.kind() == "identifier"));
                if let (Some(n), Some(t)) = (name, field(p, "type").and_then(|t| ctx.known_type(t))) {
                    env.insert(ctx.t(n).to_string(), t);
                }
            }
        }
    }
    // local variable -> URL path (`url = f"http://{BASE}/api/cart"`)
    let mut urls: HashMap<String, String> = HashMap::new();
    let url_of = |urls: &HashMap<String, String>, a: Node| -> Option<String> {
        if a.kind() == "identifier" {
            if let Some(u) = urls.get(ctx.t(a)) {
                return Some(u.clone());
            }
        }
        ctx.url_value(a)
    };
    // handler expression -> (node kind, qualified name)
    let handler_of = |h: Node| -> Option<(NodeKind, String)> {
        match h.kind() {
            "identifier" => {
                let q = ctx.resolve(ctx.t(h));
                (ctx.kind(&q) == Some(SymKind::Function)).then_some((NodeKind::Function, q))
            }
            "attribute" if field(h, "object").is_some_and(|o| ctx.t(o) == "self") => {
                let mq = format!("{}.{}", class?, ctx.t(field(h, "attribute")?));
                syms.is_callable(&mq).then_some((NodeKind::Method, mq))
            }
            _ => None,
        }
    };
    let mut nodes = Vec::new();
    walk(f, &mut |n| {
        // Do not descend into nested defs/classes: they are separate scopes.
        if n.id() != f.id() && matches!(n.kind(), "function_definition" | "class_definition") {
            return false;
        }
        nodes.push(n);
        true
    });
    let use_type = |em: &mut Emit, t: &str| {
        let id = em.id(NodeKind::Type, t);
        em.edge(fid, id, EdgeKind::UsesType);
    };
    for n in nodes {
        match n.kind() {
            "type" => {
                for id in descendants_of_kind(n, "identifier") {
                    let q = ctx.resolve(ctx.t(id));
                    if ctx.kind(&q) == Some(SymKind::Type) {
                        use_type(em, &q);
                    }
                }
            }
            "assignment" => {
                let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) else { continue };
                if l.kind() != "identifier" {
                    continue;
                }
                if let Some(u) = url_of(&urls, r) {
                    urls.insert(ctx.t(l).to_string(), u);
                }
                let t = field(n, "type").and_then(|t| ctx.known_type(t)).or_else(|| {
                    if r.kind() != "call" {
                        return None;
                    }
                    let func = field(r, "function")?;
                    let q = match func.kind() {
                        "identifier" => ctx.resolve(ctx.t(func)),
                        "attribute" => ctx.resolve(ctx.t(field(func, "object")?)),
                        _ => return None,
                    };
                    match ctx.kind(&q) {
                        Some(SymKind::Type) => Some(q),
                        Some(SymKind::Function) => syms.returns(&q).filter(|r| ctx.kind(r) == Some(SymKind::Type)).map(str::to_string),
                        _ => None,
                    }
                });
                if let Some(t) = t {
                    env.insert(ctx.t(l).to_string(), t);
                }
            }
            "call" => {
                let Some(func) = field(n, "function") else { continue };
                let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
                match func.kind() {
                    "identifier" => {
                        let q = ctx.resolve(ctx.t(func));
                        match ctx.kind(&q) {
                            Some(SymKind::Type) => {
                                use_type(em, &q);
                                if args.iter().any(|a| a.kind() == "dictionary_splat") {
                                    info.decodes.push((q.clone(), format!("{}(**…)", ctx.t(func))));
                                } else {
                                    info.constructs.push((q.clone(), format!("{}(…)", ctx.t(func))));
                                }
                            }
                            Some(SymKind::Function) if q != own => {
                                let id = em.id(NodeKind::Function, &q);
                                em.edge(fid, id, EdgeKind::Calls);
                                info.calls.insert(q);
                            }
                            _ => {}
                        }
                    }
                    "attribute" => {
                        let (Some(obj), Some(attr)) = (field(func, "object"), field(func, "attribute")) else { continue };
                        let m = ctx.t(attr);
                        // HTTP client: requests.get(url), self.client.post(url), session.put(…)
                        let receiver = ctx.t(obj).rsplit('.').next().unwrap_or("");
                        if HTTP_VERBS.contains(&m) && HTTP_CLIENTS.contains(&receiver) {
                            if let Some(url) = args.first().and_then(|a| url_of(&urls, *a)) {
                                let ep = em.contract(NodeKind::Endpoint, &endpoint_key(m, &url));
                                em.edge(fid, ep, EdgeKind::Requests);
                            }
                        }
                        // gRPC stub: stub.GetProduct(demo_pb2.GetProductRequest(id=…))
                        if let Some(req_call) = args.first().filter(|a| a.kind() == "call") {
                            let req_name = field(*req_call, "function").map(|f| ctx.t(f).rsplit('.').next().unwrap_or("").to_string()).unwrap_or_default();
                            if let Some(rpc) = proto::lookup(syms, &proto::grpc_by_method(m, &req_name)) {
                                let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                                em.edge(fid, ep, EdgeKind::Requests);
                                if let Some(msg) = proto::lookup(syms, &proto::grpc_request(rpc)) {
                                    let kws: Vec<Node> = field(*req_call, "arguments").map(named_children).unwrap_or_default();
                                    for kw in kws.into_iter().filter(|a| a.kind() == "keyword_argument") {
                                        if let Some(k) = field(kw, "name") {
                                            proto_ref(em, msg, ctx.t(k));
                                        }
                                    }
                                }
                            }
                        }
                        if obj.kind() == "identifier" {
                            let oq = ctx.resolve(ctx.t(obj));
                            if ctx.kind(&oq) == Some(SymKind::Type) {
                                use_type(em, &oq);
                                if DECODE_CLASSMETHODS.contains(&m) {
                                    info.decodes.push((oq.clone(), format!("{}.{m}(…)", ctx.t(obj))));
                                }
                            } else if let Some(t) = env.get(ctx.t(obj)) {
                                let mq = format!("{t}.{m}");
                                if syms.is_callable(&mq) {
                                    let id = em.id(NodeKind::Method, &mq);
                                    em.edge(fid, id, EdgeKind::Calls);
                                    info.calls.insert(mq);
                                }
                            }
                        }
                        if is_subscribe(m) {
                            for a in &args {
                                let items = if a.kind() == "list" { named_children(*a) } else { vec![*a] };
                                info.subscribes.extend(items.into_iter().filter_map(|i| ctx.string_value(i)));
                            }
                        } else if is_publish(m) {
                            if let Some(t) = args.first().and_then(|a| ctx.string_value(*a)) {
                                info.publishes.push(t);
                            }
                        }
                    }
                    // `app.post("/p")(handler)`: a route registered by calling the decorator
                    "call" => {
                        let Some(inner) = field(func, "function").filter(|f| f.kind() == "attribute") else { continue };
                        let verb = field(inner, "attribute").map(|a| ctx.t(a)).unwrap_or("");
                        let inner_args: Vec<Node> = field(func, "arguments").map(named_children).unwrap_or_default();
                        let (Some(path), Some(h)) = (inner_args.first().and_then(|a| ctx.string_value(*a)), args.first()) else { continue };
                        if let (true, Some((kind, hq))) = (HTTP_VERBS.contains(&verb), handler_of(*h)) {
                            let ep = em.contract(NodeKind::Endpoint, &endpoint_key(verb, &path));
                            let hid = em.id(kind, &hq);
                            em.edge(hid, ep, EdgeKind::Exposes);
                        }
                    }
                    _ => {}
                }
                // FastAPI `app.add_api_route("/p", h, methods=[…])`, Flask `app.add_url_rule("/p", view_func=h, methods=[…])`
                if let Some(m) = field(func, "attribute").map(|a| ctx.t(a)).filter(|m| matches!(*m, "add_api_route" | "add_url_rule")) {
                    let kw = |k: &str| {
                        args.iter()
                            .filter(|a| a.kind() == "keyword_argument")
                            .find(|a| field(**a, "name").is_some_and(|x| ctx.t(x) == k))
                            .and_then(|a| field(*a, "value"))
                    };
                    let positional: Vec<Node> = args.iter().copied().filter(|a| a.kind() != "keyword_argument").collect();
                    let handler = if m == "add_api_route" {
                        positional.get(1).copied().or_else(|| kw("endpoint"))
                    } else {
                        kw("view_func").or_else(|| positional.get(2).copied())
                    };
                    if let (Some(path), Some((kind, hq))) = (positional.first().and_then(|a| ctx.string_value(*a)), handler.and_then(handler_of)) {
                        let methods: Vec<String> =
                            kw("methods").map(|l| named_children(l).into_iter().filter_map(|x| ctx.string_value(x)).collect()).unwrap_or_default();
                        let methods = if methods.is_empty() { vec!["GET".to_string()] } else { methods };
                        let hid = em.id(kind, &hq);
                        for verb in methods {
                            let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&verb, &path));
                            em.edge(hid, ep, EdgeKind::Exposes);
                        }
                    }
                }
            }
            "attribute" => {
                if is_callee(n) {
                    continue;
                }
                let (Some(obj), Some(attr)) = (field(n, "object"), field(n, "attribute")) else { continue };
                if let Some(msg) = proto_env.get(ctx.t(obj)) {
                    proto_ref(em, msg, ctx.t(attr));
                } else if let Some(t) = env.get(ctx.t(obj)) {
                    if let Some(fq) = syms.field(t, ctx.t(attr)) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            "identifier" => {
                let as_value = n.parent().is_some_and(|p| matches!(p.kind(), "argument_list" | "list" | "return_statement"))
                    || n.parent().is_some_and(|p| p.kind() == "pair" && field(p, "value").is_some_and(|v| v.id() == n.id()));
                if as_value {
                    let q = ctx.resolve(ctx.t(n));
                    if q != own && ctx.kind(&q) == Some(SymKind::Function) {
                        let id = em.id(NodeKind::Function, &q);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            _ => {}
        }
    }
    info
}
