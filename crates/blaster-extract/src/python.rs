//! Python extractor.
//!
//! Qualified names: `<dotted.module>.<Symbol>[.<member>]`.
//! Resolves: relative / absolute `from … import`, classes (dataclass /
//! pydantic-style annotated fields), function return annotations, local
//! variable types (annotations, constructor calls, calls with known return
//! type), message subscribe / publish with string-constant topics, and
//! deserialisation sites (`T(**json.loads(...))`, `T.model_validate_json(...)`).

use crate::emit::Emit;
use crate::project::Service;
use crate::symbols::{is_publish, is_subscribe, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::topic_key;
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeSet, HashMap};
use tree_sitter::Node;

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
            "string" => Some(unquote(self.t(n).trim_start_matches(['b', 'r', 'f'])).to_string()),
            "identifier" => self.syms?.const_str(&self.resolve(self.t(n))).map(str::to_string),
            _ => None,
        }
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

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(svc, file, root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Python, file);
    let mut infos: Vec<(String, FnInfo)> = Vec::new();

    for top in named_children(root).into_iter().map(unwrap_decorated) {
        match top.kind() {
            "class_definition" => {
                let (Some(name), Some(body)) = (field(top, "name"), field(top, "body")) else { continue };
                let q = ctx.q(ctx.t(name));
                let tid = em.def(NodeKind::Type, &q, line(top), end_line(top), ctx.t(top));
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
                    let info = analyze_fn(&ctx, &mut em, m, mid, &mq, Some(&q));
                    infos.push((mq, info));
                }
            }
            "function_definition" => {
                let Some(name) = field(top, "name") else { continue };
                let q = ctx.q(ctx.t(name));
                let fid = em.def(NodeKind::Function, &q, line(top), end_line(top), ctx.t(top));
                let info = analyze_fn(&ctx, &mut em, top, fid, &q, None);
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

fn analyze_fn(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, class: Option<&str>) -> FnInfo {
    let syms = ctx.syms.expect("extract pass");
    let mut info = FnInfo { id: Some(fid), ..Default::default() };
    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(c) = class {
        env.insert("self".into(), c.to_string());
    }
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
                    _ => {}
                }
            }
            "attribute" => {
                if is_callee(n) {
                    continue;
                }
                let (Some(obj), Some(attr)) = (field(n, "object"), field(n, "attribute")) else { continue };
                if let Some(t) = env.get(ctx.t(obj)) {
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
