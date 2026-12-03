//! Rust extractor.
//!
//! Qualified names: `crate::<module path>::<Item>[::<member>]` (module path
//! from the file location under `src/`). Resolves: `use` trees, `mod`
//! relative paths, `crate`/`self`/`super`, structs / enums and serde wire
//! names (`#[serde(rename = …)]`, `#[serde(rename_all = …)]`), impl methods,
//! local variable types, field accesses (also inside `println!`-style macro
//! token trees), queue subscribe / publish with const topics and serde
//! deserialisation sites (`let x: T = serde_json::from_slice(…)`, turbofish).

use crate::emit::Emit;
use crate::project::Service;
use crate::symbols::{is_publish, is_subscribe, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::{endpoint_key, topic_key};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeSet, HashMap};
use tree_sitter::Node;

const DESERIALIZE_FNS: &[&str] = &["from_slice", "from_str", "from_reader", "from_value", "from_bytes", "deserialize"];
/// Types whose single type argument is what a value really carries (wrappers
/// and element collections).
const WRAPPER_TYPES: &[&str] = &["Box", "Rc", "Arc", "Option", "RefCell", "Cell", "Mutex", "RwLock", "Vec", "VecDeque", "HashSet", "BTreeSet", "Cow"];

fn module_of(svc: &Service, file: &str) -> String {
    let rel = svc.rel(file);
    let rel = rel.strip_prefix("src/").unwrap_or(rel);
    let rel = strip_ext(rel);
    let rel = rel.strip_suffix("/mod").unwrap_or(rel);
    if matches!(rel, "main" | "lib") {
        "crate".into()
    } else {
        format!("crate::{}", rel.replace('/', "::"))
    }
}

struct Ctx<'a> {
    module: String,
    uses: HashMap<String, String>,
    /// `use path::*;` modules, searched for names not found otherwise
    globs: Vec<String>,
    src: &'a str,
    syms: Option<&'a SymbolTable>,
}

impl<'a> Ctx<'a> {
    fn new(svc: &Service, file: &str, root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let mut ctx = Ctx { module: module_of(svc, file), uses: HashMap::new(), globs: Vec::new(), src, syms };
        for u in named_children(root).into_iter().filter(|n| n.kind() == "use_declaration") {
            if let Some(arg) = field(u, "argument") {
                ctx.collect_use(arg, &[]);
            }
        }
        ctx
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn collect_use(&mut self, n: Node, prefix: &[String]) {
        let segs = |n: Node| -> Vec<String> { self.t(n).split("::").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect() };
        match n.kind() {
            "scoped_identifier" | "identifier" | "self" | "crate" | "super" => {
                let mut full: Vec<String> = prefix.to_vec();
                full.extend(segs(n));
                if let Some(last) = full.last().cloned() {
                    if let Some(p) = self.resolve_path(&full) {
                        self.uses.insert(last, p);
                    }
                }
            }
            "use_as_clause" => {
                let (Some(path), Some(alias)) = (field(n, "path"), field(n, "alias")) else { return };
                let mut full: Vec<String> = prefix.to_vec();
                full.extend(segs(path));
                if let Some(p) = self.resolve_path(&full) {
                    self.uses.insert(self.t(alias).to_string(), p);
                }
            }
            "scoped_use_list" => {
                let mut p: Vec<String> = prefix.to_vec();
                if let Some(path) = field(n, "path") {
                    p.extend(segs(path));
                }
                if let Some(list) = field(n, "list") {
                    for item in named_children(list) {
                        self.collect_use(item, &p);
                    }
                }
            }
            "use_list" => {
                for item in named_children(n) {
                    self.collect_use(item, prefix);
                }
            }
            "use_wildcard" => {
                let mut full: Vec<String> = prefix.to_vec();
                if let Some(path) = named_children(n).into_iter().next() {
                    full.extend(segs(path));
                }
                if let Some(p) = self.resolve_path(&full) {
                    self.globs.push(p);
                }
            }
            _ => {}
        }
    }

    /// Resolve a path to a crate-absolute candidate (unchecked).
    fn resolve_path(&self, segs: &[String]) -> Option<String> {
        let (first, rest) = segs.split_first()?;
        let base = match first.as_str() {
            "crate" => "crate".to_string(),
            "self" => self.module.clone(),
            "super" => self.module.rsplit_once("::").map(|(p, _)| p.to_string()).unwrap_or_else(|| "crate".into()),
            other => match self.uses.get(other) {
                Some(p) => p.clone(),
                None => {
                    let local = format!("{}::{other}", self.module);
                    let known = |q: &str| self.syms.is_some_and(|s| s.kind(q).is_some());
                    if rest.is_empty() && !known(&local) {
                        if let Some(g) = self.globs.iter().map(|g| format!("{g}::{other}")).find(|q| known(q)) {
                            return Some(g);
                        }
                    }
                    local
                }
            },
        };
        Some(std::iter::once(base).chain(rest.iter().cloned()).collect::<Vec<_>>().join("::"))
    }

    fn resolve_text(&self, path_text: &str) -> Option<String> {
        let segs: Vec<String> = path_text.split("::").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        self.resolve_path(&segs)
    }

    fn kind(&self, q: &str) -> Option<SymKind> {
        self.syms.and_then(|s| s.kind(q))
    }

    fn type_qn(&self, n: Node) -> Option<String> {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" => self.resolve_text(self.t(n)),
            "reference_type" | "pointer_type" => field(n, "type").and_then(|t| self.type_qn(t)),
            "generic_type" => {
                let outer = field(n, "type")?;
                let name = self.t(outer).rsplit("::").next().unwrap_or("");
                if WRAPPER_TYPES.contains(&name) {
                    named_children(field(n, "type_arguments")?).into_iter().find_map(|c| self.type_qn(c))
                } else {
                    self.type_qn(outer)
                }
            }
            _ => None,
        }
    }

    fn known_type(&self, n: Node) -> Option<String> {
        self.type_qn(n).filter(|q| self.kind(q) == Some(SymKind::Type))
    }

    fn string_value(&self, n: Node) -> Option<String> {
        match n.kind() {
            "string_literal" | "raw_string_literal" => Some(unquote(self.t(n).trim_start_matches('r').trim_matches('#')).to_string()),
            "identifier" | "scoped_identifier" => self.syms?.const_str(&self.resolve_text(self.t(n))?).map(str::to_string),
            "reference_expression" => field(n, "value").and_then(|v| self.string_value(v)),
            _ => None,
        }
    }
}

/// `#[serde(skip)]` or skipped in both directions: never on the wire.
fn serde_skips(attr: &str) -> bool {
    if !attr.contains("serde") {
        return false;
    }
    let words: Vec<&str> = attr.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
    words.contains(&"skip") || (words.contains(&"skip_serializing") && words.contains(&"skip_deserializing"))
}

fn serde_attr(attrs: &[Node], src: &str, key: &str) -> Option<String> {
    for a in attrs {
        let t = text(*a, src);
        if !t.contains("serde") {
            continue;
        }
        let pat = format!("{key} = \"");
        if let Some(i) = t.find(&pat) {
            let rest = &t[i + pat.len()..];
            if let Some(j) = rest.find('"') {
                return Some(rest[..j].to_string());
            }
        }
    }
    None
}

/// `#[post("/p")]`, `#[actix_web::get("/p")]`, `#[get("/p", …)]` -> (POST, /p).
fn route_attr(attr: &str) -> Option<(String, String)> {
    let inner = attr.trim().strip_prefix("#[")?.strip_suffix(']')?;
    let (head, rest) = inner.split_once('(')?;
    let verb = head.rsplit("::").next()?.trim();
    if !matches!(verb, "get" | "post" | "put" | "patch" | "delete") {
        return None;
    }
    let start = rest.find('"')? + 1;
    let end = start + rest[start..].find('"')?;
    Some((verb.to_ascii_uppercase(), rest[start..end].to_string()))
}

/// Attribute items directly preceding `n` among its siblings.
fn preceding_attrs<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut v = Vec::new();
    let mut p = n.prev_named_sibling();
    while let Some(x) = p {
        match x.kind() {
            "attribute_item" => v.push(x),
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        p = x.prev_named_sibling();
    }
    v
}

fn rename_all(case: &str, field: &str) -> String {
    let words: Vec<&str> = field.split('_').filter(|w| !w.is_empty()).collect();
    let cap = |w: &str| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    };
    match case {
        "camelCase" => words.iter().enumerate().map(|(i, w)| if i == 0 { w.to_string() } else { cap(w) }).collect(),
        "PascalCase" => words.iter().map(|w| cap(w)).collect(),
        "kebab-case" => words.join("-"),
        "SCREAMING_SNAKE_CASE" => field.to_ascii_uppercase(),
        "lowercase" => field.to_ascii_lowercase(),
        "UPPERCASE" => field.to_ascii_uppercase(),
        _ => field.to_string(),
    }
}

// ---------------------------------------------------------------- pass 1

pub fn declare(svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(svc, file, root, src, None);
    let mut out = vec![(ctx.module.clone(), Sym::new(SymKind::Module))];
    for top in named_children(root) {
        let name = field(top, "name").map(|n| ctx.t(n));
        match (top.kind(), name) {
            ("struct_item" | "enum_item" | "trait_item" | "type_item" | "union_item", Some(name)) => {
                let q = format!("{}::{name}", ctx.module);
                let mut sym = Sym::new(SymKind::Type);
                if top.kind() == "struct_item" {
                    if let Some(body) = field(top, "body") {
                        for fd in named_children(body).into_iter().filter(|f| f.kind() == "field_declaration") {
                            if let Some(fname) = field(fd, "name") {
                                let f = ctx.t(fname);
                                sym.fields.insert(f.to_string(), format!("{q}::{f}"));
                            }
                        }
                    }
                }
                out.push((q, sym));
            }
            ("function_item", Some(name)) => {
                let mut sym = Sym::new(SymKind::Function);
                sym.returns = field(top, "return_type").and_then(|r| ctx.type_qn(r));
                out.push((format!("{}::{name}", ctx.module), sym));
            }
            ("const_item" | "static_item", Some(name)) => {
                if let Some(v) = field(top, "value").and_then(|v| ctx.string_value(v)) {
                    let mut sym = Sym::new(SymKind::Const);
                    sym.value = Some(v);
                    out.push((format!("{}::{name}", ctx.module), sym));
                }
            }
            ("mod_item", Some(name)) if field(top, "body").is_none() => {
                out.push((format!("{}::{name}", ctx.module), Sym::new(SymKind::Module)));
            }
            ("impl_item", _) => {
                let Some(ty) = field(top, "type").and_then(|t| ctx.type_qn(t)) else { continue };
                let Some(body) = field(top, "body") else { continue };
                for f in named_children(body).into_iter().filter(|f| f.kind() == "function_item") {
                    if let Some(mn) = field(f, "name") {
                        let mut sym = Sym::new(SymKind::Method);
                        sym.returns = field(f, "return_type").and_then(|r| ctx.type_qn(r));
                        out.push((format!("{ty}::{}", ctx.t(mn)), sym));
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
    handlers: BTreeSet<String>,
    subscribes: Vec<String>,
    publishes: Vec<String>,
    /// HTTP requests made: (method, path)
    requests: Vec<(String, String)>,
}

/// Receivers whose `.get/.post(url)` send HTTP requests (reqwest, awc, surf, …).
const HTTP_CLIENTS: &[&str] = &["client", "http", "http_client", "reqwest", "awc", "surf", "ureq", "agent"];
const HTTP_VERBS: &[&str] = &["get", "post", "put", "patch", "delete", "head"];

/// URL path of an expression: a literal, a constant, a local bound to one, or
/// `format!("{}{}", base, "/p")`. A leading unknown part (the base address)
/// is dropped, later unknown parts become `{p}`, scheme and host are removed.
fn url_of(ctx: &Ctx, urls: &HashMap<String, String>, n: Node) -> Option<String> {
    let n = if n.kind() == "reference_expression" { field(n, "value")? } else { n };
    let raw: Vec<Option<String>> = match n.kind() {
        "identifier" if urls.contains_key(ctx.t(n)) => return urls.get(ctx.t(n)).cloned(),
        "macro_invocation" if field(n, "macro").is_some_and(|m| ctx.t(m) == "format") => {
            // Macro arguments are raw tokens: split them at top-level commas.
            let tt = named_children(n).into_iter().find(|c| c.kind() == "token_tree")?;
            let mut groups: Vec<Vec<Node>> = vec![vec![]];
            for c in children(tt) {
                match c.kind() {
                    "(" | ")" | "[" | "]" | "{" | "}" => {}
                    "," => groups.push(vec![]),
                    _ => groups.last_mut().expect("non-empty").push(c),
                }
            }
            let tmpl = match groups.first().map(Vec::as_slice) {
                Some([lit]) if lit.kind() == "string_literal" => unquote(ctx.t(*lit)).to_string(),
                _ => return None,
            };
            let mut args = groups[1..].iter().map(|g| match g.as_slice() {
                [one] => ctx.string_value(*one),
                _ => None,
            });
            let mut out = Vec::new();
            let mut rest = tmpl.as_str();
            while let Some(i) = rest.find('{') {
                out.push(Some(rest[..i].to_string()));
                let j = rest[i..].find('}')? + i;
                let inline = &rest[i + 1..j];
                out.push(if inline.is_empty() { args.next().flatten() } else { None });
                rest = &rest[j + 1..];
            }
            out.push(Some(rest.to_string()));
            out
        }
        _ => vec![ctx.string_value(n)],
    };
    let mut url = String::new();
    let mut seen_text = false;
    for p in raw {
        match p {
            Some(t) => {
                url.push_str(&t);
                seen_text |= !t.is_empty();
            }
            None if !seen_text => {}
            None => url.push_str("{p}"),
        }
    }
    if let Some(i) = url.find("://") {
        let after = &url[i + 3..];
        url = after.find('/').map(|j| after[j..].to_string()).unwrap_or_else(|| "/".into());
    }
    url.starts_with('/').then_some(url)
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(svc, file, root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Rust, file);
    let mut infos: Vec<(String, FnInfo)> = Vec::new();

    for top in named_children(root) {
        let name = field(top, "name").map(|n| ctx.t(n));
        match (top.kind(), name) {
            ("struct_item" | "enum_item" | "trait_item" | "type_item" | "union_item", Some(name)) => {
                let q = format!("{}::{name}", ctx.module);
                let tid = em.def(NodeKind::Type, &q, line(top), end_line(top), ctx.t(top));
                if top.kind() != "struct_item" {
                    continue;
                }
                let case = serde_attr(&preceding_attrs(top), src, "rename_all");
                let Some(body) = field(top, "body") else { continue };
                for fd in named_children(body).into_iter().filter(|f| f.kind() == "field_declaration") {
                    let Some(fname) = field(fd, "name") else { continue };
                    let f = ctx.t(fname);
                    let attrs = preceding_attrs(fd);
                    let skipped = attrs.iter().any(|a| serde_skips(text(*a, src)));
                    let wire =
                        if skipped { Some(String::new()) } else { serde_attr(&attrs, src, "rename").or_else(|| case.as_deref().map(|c| rename_all(c, f))) };
                    let fid = em.field(tid, &format!("{q}::{f}"), line(fd), wire.as_deref(), ctx.t(fd));
                    if let Some(t) = field(fd, "type").and_then(|t| ctx.known_type(t)) {
                        let tt = em.id(NodeKind::Type, &t);
                        em.edge(fid, tt, EdgeKind::UsesType);
                    }
                }
            }
            ("function_item", Some(name)) => {
                let q = format!("{}::{name}", ctx.module);
                let fid = em.def(NodeKind::Function, &q, line(top), end_line(top), ctx.t(top));
                // actix-web / rocket: #[post("/get-quote")] async fn handler(body: web::Json<T>)
                for a in preceding_attrs(top) {
                    if let Some((verb, path)) = route_attr(ctx.t(a)) {
                        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&verb, &path));
                        em.edge(fid, ep, EdgeKind::Exposes);
                        for ti in descendants_of_kind(field(top, "parameters").unwrap_or(top), "generic_type") {
                            let base = field(ti, "type").map(|b| ctx.t(b)).unwrap_or("");
                            if base.ends_with("Json") || base.ends_with("Form") || base.ends_with("Query") {
                                if let Some(t) = field(ti, "type_arguments").and_then(|ta| named_children(ta).into_iter().find_map(|x| ctx.known_type(x))) {
                                    let tid = em.id(NodeKind::Type, &t);
                                    em.edge_c(ep, tid, EdgeKind::Payload, Confidence::Contract, Some(format!("{}: {}", name, ctx.t(ti))));
                                }
                            }
                        }
                    }
                }
                let info = analyze_fn(&ctx, &mut em, top, fid, &q, None);
                infos.push((q, info));
            }
            ("impl_item", _) => {
                let Some(ty) = field(top, "type").and_then(|t| ctx.type_qn(t)) else { continue };
                let Some(body) = field(top, "body") else { continue };
                for f in named_children(body).into_iter().filter(|f| f.kind() == "function_item") {
                    let Some(mn) = field(f, "name") else { continue };
                    let q = format!("{ty}::{}", ctx.t(mn));
                    let fid = em.def(NodeKind::Method, &q, line(f), end_line(f), ctx.t(f));
                    let info = analyze_fn(&ctx, &mut em, f, fid, &q, Some(&ty));
                    infos.push((q, info));
                }
            }
            _ => {}
        }
    }

    let by_name: HashMap<&str, &FnInfo> = infos.iter().map(|(q, i)| (q.as_str(), i)).collect();
    for (_, info) in &infos {
        let fid = info.id.expect("set");
        let mut decodes = info.decodes.clone();
        for other in info.handlers.iter().chain(info.calls.iter()) {
            if let Some(o) = by_name.get(other.as_str()) {
                decodes.extend(o.decodes.iter().cloned());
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
        }
        for (verb, path) in &info.requests {
            let ep = em.contract(NodeKind::Endpoint, &endpoint_key(verb, path));
            em.edge(fid, ep, EdgeKind::Requests);
        }
    }
    em.done()
}

fn is_callee(n: Node) -> bool {
    n.parent().is_some_and(|p| p.kind() == "call_expression" && field(p, "function").is_some_and(|f| f.id() == n.id()))
}

fn analyze_fn(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, self_ty: Option<&str>) -> FnInfo {
    let syms = ctx.syms.expect("extract pass");
    let mut info = FnInfo { id: Some(fid), ..Default::default() };
    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(t) = self_ty {
        env.insert("self".into(), t.to_string());
    }
    if let Some(ps) = field(f, "parameters") {
        for p in named_children(ps).into_iter().filter(|p| p.kind() == "parameter") {
            if let (Some(pat), Some(t)) = (field(p, "pattern"), field(p, "type").and_then(|t| ctx.known_type(t))) {
                let name = ctx.t(pat).trim_start_matches("mut ").trim().to_string();
                env.insert(name, t);
            }
        }
    }
    let mut nodes = Vec::new();
    walk(f, &mut |n| {
        if n.id() != f.id() && matches!(n.kind(), "function_item" | "impl_item" | "mod_item") {
            return false;
        }
        nodes.push(n);
        true
    });
    let mut urls: HashMap<String, String> = HashMap::new();
    let is_type = |q: &str| ctx.kind(q) == Some(SymKind::Type);
    let is_fn = |q: &str| matches!(ctx.kind(q), Some(SymKind::Function | SymKind::Method));
    let node_kind = |q: &str| if ctx.kind(q) == Some(SymKind::Method) { NodeKind::Method } else { NodeKind::Function };

    for n in nodes {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" => {
                if n.kind() == "type_identifier" && n.parent().is_some_and(|p| p.kind() == "scoped_type_identifier") {
                    continue;
                }
                if let Some(t) = ctx.type_qn(n).filter(|q| is_type(q)) {
                    let id = em.id(NodeKind::Type, &t);
                    em.edge(fid, id, EdgeKind::UsesType);
                }
            }
            "let_declaration" => {
                let Some(pat) = field(n, "pattern") else { continue };
                let name = ctx.t(pat).trim_start_matches("mut ").trim().to_string();
                let declared = field(n, "type").and_then(|t| ctx.known_type(t));
                let value = field(n, "value");
                if let Some(u) = value.and_then(|v| url_of(ctx, &urls, v)) {
                    urls.insert(name.clone(), u);
                }
                // Deserialisation site?
                if let Some(v) = value {
                    for call in descendants_of_kind(v, "call_expression") {
                        let Some(func) = field(call, "function") else { continue };
                        let (path_node, turbofish) =
                            if func.kind() == "generic_function" { (field(func, "function"), field(func, "type_arguments")) } else { (Some(func), None) };
                        let Some(path_node) = path_node else { continue };
                        let fname = ctx.t(path_node).rsplit("::").next().unwrap_or("");
                        if DESERIALIZE_FNS.contains(&fname) {
                            let ty = turbofish.and_then(|ta| named_children(ta).into_iter().find_map(|t| ctx.known_type(t))).or_else(|| declared.clone());
                            if let Some(ty) = ty {
                                info.decodes.push((ty, format!("{} -> {}", ctx.t(path_node), ty_short(ctx, n))));
                            }
                        }
                    }
                }
                let ty = declared.or_else(|| {
                    let v = value?;
                    let v = if v.kind() == "try_expression" { named_children(v).into_iter().next()? } else { v };
                    match v.kind() {
                        "struct_expression" => field(v, "name").and_then(|t| ctx.resolve_text(ctx.t(t))).filter(|q| is_type(q)),
                        "call_expression" => {
                            let func = field(v, "function")?;
                            let q = ctx.resolve_text(ctx.t(func))?;
                            syms.returns(&q).filter(|r| is_type(r)).map(str::to_string)
                        }
                        "reference_expression" => None,
                        _ => None,
                    }
                });
                if let Some(t) = ty {
                    env.insert(name, t);
                }
            }
            "call_expression" => {
                let Some(func) = field(n, "function") else { continue };
                let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
                let func = if func.kind() == "generic_function" { field(func, "function").unwrap_or(func) } else { func };
                match func.kind() {
                    "identifier" | "scoped_identifier" => {
                        if let Some(q) = ctx.resolve_text(ctx.t(func)) {
                            if is_fn(&q) && q != own {
                                let id = em.id(node_kind(&q), &q);
                                em.edge(fid, id, EdgeKind::Calls);
                                info.calls.insert(q);
                            }
                        }
                        if func.kind() == "scoped_identifier" {
                            if let Some(t) = field(func, "path").and_then(|p| ctx.resolve_text(ctx.t(p))).filter(|q| is_type(q)) {
                                let id = em.id(NodeKind::Type, &t);
                                em.edge(fid, id, EdgeKind::UsesType);
                            }
                        }
                    }
                    "field_expression" => {
                        let (Some(val), Some(fl)) = (field(func, "value"), field(func, "field")) else { continue };
                        let m = ctx.t(fl);
                        if let Some(t) = env.get(ctx.t(val)) {
                            let mq = format!("{t}::{m}");
                            if is_fn(&mq) {
                                let id = em.id(NodeKind::Method, &mq);
                                em.edge(fid, id, EdgeKind::Calls);
                                info.calls.insert(mq);
                            }
                        }
                        // HTTP client: client.post(url), reqwest::Client::new().get(url)
                        let receiver = match val.kind() {
                            "call_expression" => field(val, "function").map(|f| ctx.t(f)).unwrap_or(""),
                            _ => ctx.t(val),
                        };
                        let receiver = receiver.trim_end_matches("::new").trim_end_matches("::builder");
                        let last = receiver.rsplit(['.', ':']).next().unwrap_or("").to_ascii_lowercase();
                        if HTTP_VERBS.contains(&m) && (HTTP_CLIENTS.contains(&last.as_str()) || receiver.contains("reqwest") || receiver.contains("awc")) {
                            if let Some(url) = args.first().and_then(|a| url_of(ctx, &urls, *a)) {
                                info.requests.push((m.to_ascii_uppercase(), url));
                            }
                        }
                        if is_subscribe(m) && !args.is_empty() {
                            if let Some(topic) = ctx.string_value(args[0]) {
                                info.subscribes.push(topic);
                            }
                            for h in &args[1..] {
                                if let Some(q) = ctx.resolve_text(ctx.t(*h)).filter(|q| is_fn(q)) {
                                    info.handlers.insert(q);
                                }
                            }
                        } else if is_publish(m) && !args.is_empty() {
                            if let Some(topic) = ctx.string_value(args[0]) {
                                info.publishes.push(topic);
                            }
                        }
                    }
                    _ => {}
                }
            }
            "scoped_identifier" => {
                if is_callee(n) || n.parent().is_some_and(|p| p.kind() == "scoped_identifier" || p.kind() == "generic_function") {
                    continue;
                }
                // `reserve::Decision::Reserve`, `Decision::HoldForReview`
                let full = ctx.resolve_text(ctx.t(n));
                let path = field(n, "path").and_then(|p| ctx.resolve_text(ctx.t(p)));
                if let Some(t) = full.clone().filter(|q| is_type(q)).or(path.filter(|q| is_type(q))) {
                    let id = em.id(NodeKind::Type, &t);
                    em.edge(fid, id, EdgeKind::UsesType);
                } else if let Some(q) = full.filter(|q| is_fn(q) && q != own) {
                    let id = em.id(node_kind(&q), &q);
                    em.edge(fid, id, EdgeKind::References);
                }
            }
            "field_expression" => {
                if is_callee(n) {
                    continue;
                }
                let (Some(val), Some(fl)) = (field(n, "value"), field(n, "field")) else { continue };
                if let Some(t) = env.get(ctx.t(val)) {
                    if let Some(fq) = syms.field(t, ctx.t(fl)) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            "token_tree" => {
                // `println!("{}", evt.id)`: identifiers `evt` `.` `id` inside a macro.
                let kids = children(n);
                for w in kids.windows(3) {
                    if w[0].kind() == "identifier" && ctx.t(w[1]) == "." && w[2].kind() == "identifier" {
                        if let Some(t) = env.get(ctx.t(w[0])) {
                            if let Some(fq) = syms.field(t, ctx.t(w[2])) {
                                let id = em.id(NodeKind::Field, fq);
                                em.edge(fid, id, EdgeKind::References);
                            }
                        }
                    }
                }
            }
            "identifier" if n.parent().is_some_and(|p| p.kind() == "arguments") => {
                if let Some(q) = ctx.resolve_text(ctx.t(n)).filter(|q| is_fn(q) && q != own) {
                    let id = em.id(node_kind(&q), &q);
                    em.edge(fid, id, EdgeKind::References);
                }
            }
            _ => {}
        }
    }
    info
}

fn ty_short(ctx: &Ctx, let_decl: Node) -> String {
    field(let_decl, "type").map(|t| ctx.t(t).to_string()).unwrap_or_else(|| "_".into())
}
