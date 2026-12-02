//! TypeScript / TSX extractor.
//!
//! Qualified names: `<service-relative path without extension>#<Symbol>[.<member>]`.
//! Resolves: relative imports, interfaces / type aliases / classes and their
//! fields, function return types (unwrapping `Promise<T>`), local variable
//! types (annotations, `as T`, calls with known return type, React
//! `useState<T>()`, typed destructured props), JSX component usage, and HTTP
//! clients (`fetch`, axios-style `client.get/post`) with their payload type.

use crate::emit::Emit;
use crate::project::Service;
use crate::symbols::{Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::endpoint_key;
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::HashMap;
use tree_sitter::Node;

const WRAPPERS: &[&str] = &["Promise", "Array", "ReadonlyArray", "Partial", "Readonly", "Required", "Omit", "Pick", "NonNullable", "Awaited"];
const HTTP_CLIENTS: &[&str] = &["axios", "http", "api", "client", "apiClient", "ky"];
const HTTP_VERBS: &[&str] = &["get", "post", "put", "patch", "delete"];

struct Ctx<'a> {
    module: String,
    imports: HashMap<String, String>,
    src: &'a str,
    syms: Option<&'a SymbolTable>,
}

impl<'a> Ctx<'a> {
    fn new(svc: &Service, file: &str, root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let rel = svc.rel(file);
        let module = strip_ext(rel).to_string();
        let dir = dirname(rel).to_string();
        let mut imports = HashMap::new();
        for imp in named_children(root).into_iter().filter(|n| n.kind() == "import_statement") {
            let Some(source) = field(imp, "source") else { continue };
            let spec = unquote(text(source, src));
            if !spec.starts_with('.') {
                continue; // package import: external
            }
            let target = strip_ext(&join_rel(&dir, spec)).to_string();
            for s in descendants_of_kind(imp, "import_specifier") {
                let Some(name) = field(s, "name") else { continue };
                let local = field(s, "alias").unwrap_or(name);
                imports.insert(text(local, src).to_string(), format!("{target}#{}", text(name, src)));
            }
        }
        Ctx { module, imports, src, syms }
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn q(&self, name: &str) -> String {
        format!("{}#{name}", self.module)
    }

    /// Resolve an identifier to a qualified name (imports first, then this module).
    fn resolve(&self, name: &str) -> String {
        self.imports.get(name).cloned().unwrap_or_else(|| self.q(name))
    }

    fn is(&self, q: &str, kinds: &[SymKind]) -> bool {
        self.syms.and_then(|s| s.kind(q)).is_some_and(|k| kinds.contains(&k))
    }

    /// Value type of a type expression (unwrapping Promise<T> etc.), unchecked.
    fn type_qn(&self, n: Node) -> Option<String> {
        match n.kind() {
            "type_annotation" | "parenthesized_type" => named_children(n).into_iter().find_map(|c| self.type_qn(c)),
            "type_identifier" => Some(self.resolve(self.t(n))),
            "generic_type" => {
                let name = self.t(field(n, "name")?);
                if WRAPPERS.contains(&name) {
                    named_children(field(n, "type_arguments")?).into_iter().find_map(|c| self.type_qn(c))
                } else {
                    Some(self.resolve(name))
                }
            }
            "union_type" => named_children(n).into_iter().find_map(|c| self.type_qn(c)),
            _ => None,
        }
    }

    fn known_type(&self, n: Node) -> Option<String> {
        self.type_qn(n).filter(|q| self.is(q, &[SymKind::Type]))
    }
}

fn unwrap_export(n: Node) -> Node {
    if n.kind() == "export_statement" {
        if let Some(d) = field(n, "declaration") {
            return d;
        }
    }
    n
}

fn member_list<'t>(body: Node<'t>) -> Vec<Node<'t>> {
    named_children(body).into_iter().filter(|m| matches!(m.kind(), "property_signature" | "public_field_definition")).collect()
}

// ---------------------------------------------------------------- pass 1

pub fn declare(svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(svc, file, root, src, None);
    let mut out = Vec::new();
    for top in named_children(root).into_iter().map(unwrap_export) {
        match top.kind() {
            "interface_declaration" | "type_alias_declaration" | "class_declaration" | "enum_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let q = ctx.q(ctx.t(name));
                let mut sym = Sym::new(SymKind::Type);
                let body = field(top, "body").or_else(|| field(top, "value").filter(|v| v.kind() == "object_type"));
                if let Some(body) = body {
                    for m in member_list(body) {
                        if let Some(mn) = field(m, "name") {
                            let f = unquote(ctx.t(mn)).to_string();
                            sym.fields.insert(f.clone(), format!("{q}.{f}"));
                        }
                    }
                    if top.kind() == "class_declaration" {
                        for m in named_children(body).into_iter().filter(|m| m.kind() == "method_definition") {
                            if let Some(mn) = field(m, "name") {
                                let mut ms = Sym::new(SymKind::Method);
                                ms.returns = field(m, "return_type").and_then(|r| ctx.type_qn(r));
                                out.push((format!("{q}.{}", ctx.t(mn)), ms));
                            }
                        }
                    }
                }
                out.push((q, sym));
            }
            "function_declaration" | "generator_function_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let mut sym = Sym::new(SymKind::Function);
                sym.returns = field(top, "return_type").and_then(|r| ctx.type_qn(r));
                out.push((ctx.q(ctx.t(name)), sym));
            }
            "lexical_declaration" | "variable_declaration" => {
                for d in named_children(top).into_iter().filter(|d| d.kind() == "variable_declarator") {
                    let (Some(name), Some(value)) = (field(d, "name"), field(d, "value")) else { continue };
                    if name.kind() != "identifier" {
                        continue;
                    }
                    match value.kind() {
                        "arrow_function" | "function_expression" | "function" => {
                            let mut sym = Sym::new(SymKind::Function);
                            sym.returns = field(value, "return_type").and_then(|r| ctx.type_qn(r));
                            out.push((ctx.q(ctx.t(name)), sym));
                        }
                        "string" => {
                            let mut sym = Sym::new(SymKind::Const);
                            sym.value = Some(unquote(ctx.t(value)).to_string());
                            out.push((ctx.q(ctx.t(name)), sym));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- pass 2

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(svc, file, root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::TypeScript, file);
    for top in named_children(root).into_iter().map(unwrap_export) {
        match top.kind() {
            "interface_declaration" | "type_alias_declaration" | "class_declaration" | "enum_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let q = ctx.q(ctx.t(name));
                let tid = em.def(NodeKind::Type, &q, line(top), end_line(top), ctx.t(top));
                let body = field(top, "body").or_else(|| field(top, "value").filter(|v| v.kind() == "object_type"));
                let Some(body) = body else { continue };
                for m in member_list(body) {
                    let Some(mn) = field(m, "name") else { continue };
                    let fq = format!("{q}.{}", unquote(ctx.t(mn)));
                    let fid = em.field(tid, &fq, line(m), None, ctx.t(m));
                    for ti in descendants_of_kind(m, "type_identifier") {
                        let r = ctx.resolve(ctx.t(ti));
                        if ctx.is(&r, &[SymKind::Type]) {
                            let t = em.id(NodeKind::Type, &r);
                            em.edge(fid, t, EdgeKind::UsesType);
                        }
                    }
                }
                if top.kind() == "class_declaration" {
                    for m in named_children(body).into_iter().filter(|m| m.kind() == "method_definition") {
                        let Some(mn) = field(m, "name") else { continue };
                        let mq = format!("{q}.{}", ctx.t(mn));
                        let mid = em.def(NodeKind::Method, &mq, line(m), end_line(m), ctx.t(m));
                        analyze_fn(&ctx, &mut em, m, mid, &mq, Some(&q));
                    }
                }
            }
            "function_declaration" | "generator_function_declaration" => {
                let Some(name) = field(top, "name") else { continue };
                let q = ctx.q(ctx.t(name));
                let fid = em.def(NodeKind::Function, &q, line(top), end_line(top), ctx.t(top));
                analyze_fn(&ctx, &mut em, top, fid, &q, None);
            }
            "lexical_declaration" | "variable_declaration" => {
                for d in named_children(top).into_iter().filter(|d| d.kind() == "variable_declarator") {
                    let (Some(name), Some(value)) = (field(d, "name"), field(d, "value")) else { continue };
                    if name.kind() == "identifier" && matches!(value.kind(), "arrow_function" | "function_expression" | "function") {
                        let q = ctx.q(ctx.t(name));
                        let fid = em.def(NodeKind::Function, &q, line(top), end_line(top), ctx.t(top));
                        analyze_fn(&ctx, &mut em, value, fid, &q, None);
                    }
                }
            }
            _ => {}
        }
    }
    em.done()
}

fn is_callee(n: Node) -> bool {
    n.parent().is_some_and(|p| p.kind() == "call_expression" && field(p, "function").is_some_and(|f| f.id() == n.id()))
}

/// `/api/orders/${id}` from a string or template literal.
fn url_of(ctx: &Ctx, n: Node) -> Option<String> {
    let raw = match n.kind() {
        "string" => unquote(ctx.t(n)).to_string(),
        "template_string" => children(n)
            .into_iter()
            .map(|c| match c.kind() {
                "string_fragment" => ctx.t(c).to_string(),
                "template_substitution" => format!("${{{}}}", ctx.t(c).trim_start_matches("${").trim_end_matches('}')),
                _ => String::new(),
            })
            .collect(),
        "identifier" => ctx.syms?.const_str(&ctx.resolve(ctx.t(n)))?.to_string(),
        _ => return None,
    };
    let path = if let Some(rest) = raw.strip_prefix("http://").or_else(|| raw.strip_prefix("https://")) {
        format!("/{}", rest.split_once('/').map(|(_, p)| p).unwrap_or(""))
    } else {
        raw
    };
    path.starts_with('/').then_some(path)
}

fn analyze_fn(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, class: Option<&str>) {
    let syms = ctx.syms.expect("extract pass");
    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(c) = class {
        env.insert("this".into(), c.to_string());
    }
    if let Some(params) = field(f, "parameters") {
        for p in named_children(params) {
            let (Some(pat), Some(ty)) = (field(p, "pattern"), field(p, "type")) else { continue };
            match pat.kind() {
                "identifier" => {
                    if let Some(t) = ctx.known_type(ty) {
                        env.insert(ctx.t(pat).to_string(), t);
                    }
                }
                "object_pattern" => {
                    // ({ order }: { order: Order }) or ({ order }: Props)
                    let props: HashMap<String, Node> = descendants_of_kind(ty, "property_signature")
                        .into_iter()
                        .filter_map(|ps| field(ps, "name").map(|n| (ctx.t(n).to_string(), ps)))
                        .collect();
                    for sp in named_children(pat) {
                        let name = match sp.kind() {
                            "shorthand_property_identifier_pattern" => ctx.t(sp).to_string(),
                            _ => continue,
                        };
                        if let Some(t) = props.get(&name).and_then(|ps| field(*ps, "type")).and_then(|t| ctx.known_type(t)) {
                            env.insert(name, t);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut nodes: Vec<Node> = Vec::new();
    walk(f, &mut |n| {
        nodes.push(n);
        true
    });

    let mut requests: Vec<(String, String)> = Vec::new();
    for n in nodes {
        match n.kind() {
            "type_identifier" => {
                let r = ctx.resolve(ctx.t(n));
                if ctx.is(&r, &[SymKind::Type]) {
                    let t = em.id(NodeKind::Type, &r);
                    em.edge(fid, t, EdgeKind::UsesType);
                }
            }
            "variable_declarator" => {
                let (Some(name), Some(value)) = (field(n, "name"), field(n, "value")) else { continue };
                let value = if value.kind() == "await_expression" { named_children(value).into_iter().next().unwrap_or(value) } else { value };
                let ty = field(n, "type").and_then(|t| ctx.known_type(t)).or_else(|| match value.kind() {
                    "as_expression" => named_children(value).into_iter().last().and_then(|t| ctx.known_type(t)),
                    "new_expression" => field(value, "constructor").map(|c| ctx.resolve(ctx.t(c))).filter(|q| ctx.is(q, &[SymKind::Type])),
                    "call_expression" => {
                        let func = field(value, "function")?;
                        let fname = ctx.t(func);
                        if name.kind() == "array_pattern" && (fname == "useState" || fname.ends_with(".useState")) {
                            field(value, "type_arguments").and_then(|ta| named_children(ta).into_iter().find_map(|t| ctx.known_type(t)))
                        } else if func.kind() == "identifier" {
                            syms.returns(&ctx.resolve(fname)).filter(|r| ctx.is(r, &[SymKind::Type])).map(str::to_string)
                        } else {
                            None
                        }
                    }
                    _ => None,
                });
                if let Some(t) = ty {
                    let target = if name.kind() == "array_pattern" { named_children(name).into_iter().next() } else { Some(name) };
                    if let Some(v) = target.filter(|v| v.kind() == "identifier") {
                        env.insert(ctx.t(v).to_string(), t);
                    }
                }
            }
            "call_expression" => {
                let Some(func) = field(n, "function") else { continue };
                let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
                match func.kind() {
                    "identifier" => {
                        let name = ctx.t(func);
                        let q = ctx.resolve(name);
                        if q != own && ctx.is(&q, &[SymKind::Function, SymKind::Method]) {
                            let id = em.id(NodeKind::Function, &q);
                            em.edge(fid, id, EdgeKind::Calls);
                        }
                        if name == "fetch" {
                            if let Some(url) = args.first().and_then(|a| url_of(ctx, *a)) {
                                let method = args
                                    .get(1)
                                    .filter(|o| o.kind() == "object")
                                    .and_then(|o| {
                                        named_children(*o).into_iter().filter(|p| p.kind() == "pair").find_map(|p| {
                                            let k = unquote(ctx.t(field(p, "key")?));
                                            let v = field(p, "value")?;
                                            (k == "method").then(|| unquote(ctx.t(v)).to_ascii_uppercase())
                                        })
                                    })
                                    .unwrap_or_else(|| "GET".into());
                                requests.push((method, url));
                            }
                        }
                    }
                    "member_expression" => {
                        let (Some(obj), Some(prop)) = (field(func, "object"), field(func, "property")) else { continue };
                        let pname = ctx.t(prop);
                        if obj.kind() == "identifier" || obj.kind() == "this" {
                            if let Some(t) = env.get(ctx.t(obj)) {
                                let mq = format!("{t}.{pname}");
                                if syms.is_callable(&mq) {
                                    let id = em.id(NodeKind::Method, &mq);
                                    em.edge(fid, id, EdgeKind::Calls);
                                }
                            } else if HTTP_CLIENTS.contains(&ctx.t(obj)) && HTTP_VERBS.contains(&pname) {
                                if let Some(url) = args.first().and_then(|a| url_of(ctx, *a)) {
                                    requests.push((pname.to_ascii_uppercase(), url));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            "jsx_self_closing_element" | "jsx_opening_element" => {
                if let Some(name) = field(n, "name").filter(|x| x.kind() == "identifier") {
                    let t = ctx.t(name);
                    if t.starts_with(|c: char| c.is_ascii_uppercase()) {
                        let q = ctx.resolve(t);
                        if q != own && ctx.is(&q, &[SymKind::Function]) {
                            let id = em.id(NodeKind::Function, &q);
                            em.edge(fid, id, EdgeKind::Calls);
                        }
                    }
                }
            }
            "member_expression" => {
                if is_callee(n) {
                    continue;
                }
                let (Some(obj), Some(prop)) = (field(n, "object"), field(n, "property")) else { continue };
                if let Some(t) = env.get(ctx.t(obj)) {
                    if let Some(fq) = syms.field(t, ctx.t(prop)) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            "identifier" => {
                let as_value = n.parent().is_some_and(|p| matches!(p.kind(), "arguments" | "array" | "jsx_expression" | "return_statement"))
                    || n.parent().is_some_and(|p| p.kind() == "pair" && field(p, "value").is_some_and(|v| v.id() == n.id()));
                if as_value && !is_callee(n) {
                    let q = ctx.resolve(ctx.t(n));
                    if q != own && ctx.is(&q, &[SymKind::Function]) {
                        let id = em.id(NodeKind::Function, &q);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            _ => {}
        }
    }

    // Response payload = the function's declared (unwrapped) return type.
    let ret = field(f, "return_type");
    let payload = ret.and_then(|r| ctx.known_type(r));
    for (method, url) in requests {
        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&method, &url));
        em.edge(fid, ep, EdgeKind::Requests);
        if let (Some(t), Some(r)) = (&payload, ret) {
            let tid = em.id(NodeKind::Type, t);
            let fname = own.rsplit('#').next().unwrap_or(own);
            em.edge_c(ep, tid, EdgeKind::Payload, Confidence::Exact, Some(format!("{fname}(){}", ctx.t(r))));
        }
    }
}
