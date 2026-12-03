//! Kotlin extractor (tree-sitter-kotlin-ng).
//!
//! * types: classes (data, abstract, interfaces), objects; properties from
//!   `val` / `var` constructor parameters and class bodies, with wire names
//!   (`@JsonProperty("x")`, `@SerialName("x")`, `@JsonIgnore` / `@Transient`
//!   = not on the wire); supertypes for interface dispatch;
//! * calls resolved through parameter, local and property types, `this`,
//!   objects and companions (`Registry.get()`), constructor calls `T(…)`;
//! * serving: Spring (`@RequestMapping` / `@GetMapping` …), Ktor routing
//!   (`get("/p") { … }`), gRPC services (`: XGrpcKt.XCoroutineImplBase()` /
//!   `XGrpc.XImplBase()`);
//! * calling: gRPC stubs (`XCoroutineStub`, `XBlockingStub`), Spring
//!   `RestTemplate` / `WebClient.uri("/p")`, Ktor `client.get("…")`;
//! * messaging: Kafka `subscribe(listOf(topic))` (also inside `apply { }`),
//!   `send(ProducerRecord(topic, …))`, Spring `@KafkaListener(topics = […])`;
//!   topic names from constants, including `System.getenv("X") ?: "orders"`;
//!   payloads from `Message.parseFrom(…)` (protobuf).

use crate::csharp::url_from_pieces;
use crate::emit::Emit;
use crate::project::Service;
use crate::proto;
use crate::symbols::{is_publish, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::{endpoint_key, topic_key};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeSet, HashMap};
use tree_sitter::Node;

const BUILTIN: &[&str] = &["String", "Int", "Long", "Boolean", "Double", "Float", "Any", "Unit", "Byte", "Char", "Short", "ByteArray", "Nothing"];
const WRAPPERS: &[&str] = &[
    "List",
    "MutableList",
    "Set",
    "MutableSet",
    "Collection",
    "Iterable",
    "Sequence",
    "Flow",
    "Mono",
    "Flux",
    "ResponseEntity",
    "Optional",
    "Deferred",
    "Array",
];
const SPRING_VERBS: &[(&str, &str)] =
    &[("GetMapping", "GET"), ("PostMapping", "POST"), ("PutMapping", "PUT"), ("PatchMapping", "PATCH"), ("DeleteMapping", "DELETE")];
const HTTP_VERBS: &[&str] = &["get", "post", "put", "patch", "delete"];
const REST_TEMPLATE: &[(&str, &str)] = &[
    ("getForObject", "GET"),
    ("getForEntity", "GET"),
    ("postForObject", "POST"),
    ("postForEntity", "POST"),
    ("postForLocation", "POST"),
    ("put", "PUT"),
    ("delete", "DELETE"),
    ("patchForObject", "PATCH"),
];

struct Ctx<'a> {
    src: &'a str,
    pkg: String,
    imports: HashMap<String, String>,
    wildcards: Vec<String>,
    local_types: HashMap<String, String>,
    syms: Option<&'a SymbolTable>,
}

impl<'a> Ctx<'a> {
    fn new(root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let mut c = Ctx { src, pkg: String::new(), imports: HashMap::new(), wildcards: Vec::new(), local_types: HashMap::new(), syms };
        for n in named_children(root) {
            match n.kind() {
                "package_header" => {
                    if let Some(q) = named_children(n).into_iter().next() {
                        c.pkg = c.t(q).to_string();
                    }
                }
                "import" => {
                    let kids = named_children(n);
                    let Some(path) = kids.first() else { continue };
                    let full = c.t(*path).to_string();
                    if c.t(n).trim_end().ends_with(".*") {
                        c.wildcards.push(full);
                    } else {
                        let alias = kids.get(1).filter(|k| k.kind() == "identifier").map(|a| c.t(*a).to_string());
                        let simple = alias.unwrap_or_else(|| full.rsplit('.').next().unwrap_or(&full).to_string());
                        c.imports.insert(simple, full);
                    }
                }
                _ => {}
            }
        }
        let pkg = c.pkg.clone();
        let mut local = HashMap::new();
        collect_types(&c, root, &pkg, &mut |simple, qn, _| {
            local.entry(simple.to_string()).or_insert_with(|| qn.to_string());
        });
        c.local_types = local;
        c
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn qual(&self, name: &str) -> String {
        if self.pkg.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.pkg)
        }
    }

    fn type_candidates(&self, name: &str) -> Vec<String> {
        let (head, rest) = match name.split_once('.') {
            Some((h, r)) => (h, Some(r)),
            None => (name, None),
        };
        let with_rest = |b: &str| rest.map(|r| format!("{b}.{r}")).unwrap_or_else(|| b.to_string());
        let mut out = Vec::new();
        if let Some(q) = self.local_types.get(head) {
            out.push(with_rest(q));
        }
        if let Some(q) = self.imports.get(head) {
            out.push(with_rest(q));
        }
        out.push(with_rest(&self.qual(head)));
        for w in &self.wildcards {
            out.push(with_rest(&format!("{w}.{head}")));
        }
        out.push(name.to_string());
        out
    }

    fn resolve_type(&self, name: &str) -> Option<String> {
        if BUILTIN.contains(&name) {
            return None;
        }
        let c = self.type_candidates(name);
        match self.syms {
            None => c.into_iter().next(),
            Some(s) => c.into_iter().find(|q| s.is_type(q)),
        }
    }

    /// Declared type of a type node (wrappers unwrapped).
    fn type_of(&self, n: Node) -> Option<String> {
        match n.kind() {
            "nullable_type" | "parenthesized_type" | "type_projection" => named_children(n).into_iter().find_map(|x| self.type_of(x)),
            "user_type" => {
                let ids: Vec<Node> = named_children(n).into_iter().filter(|c| c.kind() == "identifier").collect();
                let name = ids.iter().map(|i| self.t(*i)).collect::<Vec<_>>().join(".");
                let last = ids.last().map(|i| self.t(*i)).unwrap_or("");
                if WRAPPERS.contains(&last) {
                    let args = named_children(n).into_iter().find(|c| c.kind() == "type_arguments")?;
                    return named_children(args).into_iter().find_map(|a| self.type_of(a));
                }
                self.resolve_type(&name)
            }
            _ => None,
        }
    }

    /// Proto message for a type name with no Kotlin declaration (generated at build time).
    fn proto_msg(&self, name: &str) -> Option<String> {
        let simple = name.rsplit('.').next().unwrap_or(name);
        proto::lookup(self.syms?, &proto::proto_message(simple)).map(str::to_string)
    }

    fn string_value(&self, n: Node, cls: &str) -> Option<String> {
        match n.kind() {
            "string_literal" => {
                if named_children(n).iter().any(|c| c.kind() == "interpolation") {
                    return None;
                }
                Some(named_children(n).into_iter().filter(|c| c.kind() == "string_content").map(|c| self.t(c)).collect())
            }
            "identifier" => {
                let s = self.syms?;
                let name = self.t(n);
                [format!("{cls}.{name}"), self.qual(name), self.imports.get(name).cloned().unwrap_or_default()]
                    .into_iter()
                    .find_map(|q| s.const_str(&q).map(str::to_string))
            }
            "navigation_expression" => {
                let s = self.syms?;
                let (ty, c) = self.t(n).rsplit_once('.')?;
                self.type_candidates(ty).into_iter().find_map(|t| s.const_str(&format!("{t}.{c}")).map(str::to_string))
            }
            // System.getenv("X") ?: "default"
            "binary_expression" if self.t(n).contains("?:") => field(n, "right").and_then(|r| self.string_value(r, cls)),
            "parenthesized_expression" => named_children(n).into_iter().next().and_then(|x| self.string_value(x, cls)),
            _ => None,
        }
    }

    fn url_value(&self, n: Node, cls: &str) -> Option<String> {
        let mut pieces: Vec<Option<String>> = Vec::new();
        self.url_pieces(n, cls, &mut pieces);
        url_from_pieces(pieces)
    }

    fn url_pieces(&self, n: Node, cls: &str, out: &mut Vec<Option<String>>) {
        match n.kind() {
            "string_literal" => {
                let mut after_dollar = false;
                for c in named_children(n) {
                    match c.kind() {
                        // `$id` arrives as "$" followed by "id…"
                        "string_content" if self.t(c) == "$" => after_dollar = true,
                        "string_content" if after_dollar => {
                            after_dollar = false;
                            let s = self.t(c);
                            let end = s.find(|ch: char| !(ch.is_alphanumeric() || ch == '_')).unwrap_or(s.len());
                            out.push(None);
                            out.push(Some(s[end..].to_string()));
                        }
                        "string_content" => out.push(Some(self.t(c).to_string())),
                        "interpolation" => out.push(named_children(c).into_iter().next().and_then(|x| self.string_value(x, cls))),
                        _ => {}
                    }
                }
            }
            "additive_expression" | "binary_expression" if self.t(n).contains('+') => {
                for c in named_children(n) {
                    self.url_pieces(c, cls, out);
                }
            }
            _ => out.push(self.string_value(n, cls)),
        }
    }
}

fn type_kind_name<'t>(d: Node<'t>, src: &str) -> Option<Node<'t>> {
    field(d, "name").or_else(|| named_children(d).into_iter().find(|c| c.kind() == "identifier" || c.kind() == "type_identifier")).filter(|_| !src.is_empty())
}

fn collect_types<'t>(ctx: &Ctx, n: Node<'t>, prefix: &str, f: &mut dyn FnMut(&str, &str, Node<'t>)) {
    let decls: Vec<Node> = if n.kind() == "source_file" { named_children(n) } else { body_items(n) };
    for d in decls.into_iter().filter(|d| matches!(d.kind(), "class_declaration" | "object_declaration")) {
        let Some(name) = type_kind_name(d, ctx.src) else { continue };
        let name = text(name, ctx.src);
        let qn = if prefix.is_empty() { name.to_string() } else { format!("{prefix}.{name}") };
        f(name, &qn, d);
        collect_types(ctx, d, &qn, f);
    }
}

fn body_items(d: Node) -> Vec<Node> {
    named_children(d).into_iter().filter(|c| c.kind() == "class_body" || c.kind() == "enum_class_body").flat_map(named_children).collect()
}

fn modifiers(n: Node) -> Option<Node> {
    named_children(n).into_iter().find(|c| c.kind() == "modifiers")
}

/// Annotations on a declaration: (simple name, node).
fn annotations<'t>(n: Node<'t>, src: &str) -> Vec<(String, Node<'t>)> {
    let mut out = Vec::new();
    let mut sources = vec![];
    if let Some(m) = modifiers(n) {
        sources.push(m);
    }
    sources.extend(named_children(n).into_iter().filter(|c| c.kind() == "parameter_modifiers"));
    for m in sources {
        for a in named_children(m).into_iter().filter(|a| a.kind() == "annotation") {
            let Some(ut) = descendants_of_kind(a, "user_type").into_iter().next() else { continue };
            let name = named_children(ut).into_iter().rev().find(|c| c.kind() == "identifier").map(|i| text(i, src).to_string()).unwrap_or_default();
            out.push((name, a));
        }
    }
    out
}

/// String arguments of an annotation (positional, `value =`, `path =`, `topics =`, arrays).
fn annotation_strings(a: Node, ctx: &Ctx, cls: &str, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for va in descendants_of_kind(a, "value_argument") {
        let kids = named_children(va);
        let named = kids.first().filter(|k| k.kind() == "identifier" && kids.len() > 1).map(|k| ctx.t(*k));
        if named.is_some_and(|k| !keys.contains(&k)) {
            continue;
        }
        let v = *kids.last().expect("value");
        if v.kind() == "collection_literal" || v.kind() == "call_expression" {
            out.extend(named_children(v).into_iter().flat_map(|x| descendants_of_kind(x, "string_literal")).filter_map(|s| ctx.string_value(s, cls)));
        } else if let Some(s) = ctx.string_value(v, cls) {
            out.push(s);
        }
    }
    out
}

fn has_word(n: Node, src: &str, w: &str) -> bool {
    modifiers(n).is_some_and(|m| text(m, src).split_whitespace().any(|x| x == w))
}

fn is_interface(d: Node, src: &str) -> bool {
    children(d).iter().any(|c| !c.is_named() && text(*c, src) == "interface")
}

struct Member<'t> {
    name: String,
    node: Node<'t>,
    ty: Option<Node<'t>>,
    wire: Option<String>,
}

fn members<'t>(d: Node<'t>, ctx: &Ctx) -> Vec<Member<'t>> {
    let wire = |n: Node| -> Option<String> {
        let anns = annotations(n, ctx.src);
        if anns.iter().any(|(a, _)| a == "JsonIgnore" || a == "Transient") {
            return Some(String::new());
        }
        anns.iter()
            .find(|(a, _)| a == "JsonProperty" || a == "SerialName" || a == "SerializedName")
            .and_then(|(_, a)| annotation_strings(*a, ctx, "", &["value"]).into_iter().next())
    };
    let mut out = Vec::new();
    for pc in named_children(d).into_iter().filter(|c| c.kind() == "primary_constructor") {
        for cp in descendants_of_kind(pc, "class_parameter") {
            let is_prop = children(cp).iter().any(|c| matches!(text(*c, ctx.src), "val" | "var"));
            let Some(n) = named_children(cp).into_iter().find(|c| c.kind() == "identifier") else { continue };
            if is_prop {
                let ty = named_children(cp).into_iter().find(|c| matches!(c.kind(), "user_type" | "nullable_type"));
                out.push(Member { name: ctx.t(n).to_string(), node: cp, ty, wire: wire(cp) });
            }
        }
    }
    for p in body_items(d).into_iter().filter(|p| p.kind() == "property_declaration") {
        if has_word(p, ctx.src, "const") {
            continue;
        }
        let Some(vd) = named_children(p).into_iter().find(|c| c.kind() == "variable_declaration") else { continue };
        let Some(n) = named_children(vd).into_iter().find(|c| c.kind() == "identifier") else { continue };
        let ty = named_children(vd).into_iter().find(|c| matches!(c.kind(), "user_type" | "nullable_type"));
        out.push(Member { name: ctx.t(n).to_string(), node: p, ty, wire: wire(p) });
    }
    out
}

/// Constructor parameters that are not properties still type what the class uses (`private val svc` is a property; plain params are not).
fn ctor_param_types<'t>(d: Node<'t>) -> Vec<Node<'t>> {
    named_children(d).into_iter().filter(|c| c.kind() == "primary_constructor").flat_map(|pc| descendants_of_kind(pc, "class_parameter")).collect()
}

fn supertypes<'t>(d: Node<'t>) -> Vec<Node<'t>> {
    named_children(d)
        .into_iter()
        .filter(|c| c.kind() == "delegation_specifiers")
        .flat_map(|ds| descendants_of_kind(ds, "user_type"))
        .filter(|u| u.parent().is_some_and(|p| p.kind() != "type_projection" && p.kind() != "type_arguments"))
        .collect()
}

fn user_type_name(ctx: &Ctx, u: Node) -> String {
    named_children(u).into_iter().filter(|c| c.kind() == "identifier").map(|i| ctx.t(i)).collect::<Vec<_>>().join(".")
}

/// `CartServiceGrpcKt.CartServiceCoroutineImplBase` / `CartServiceGrpc.CartServiceImplBase` -> `CartService`
fn grpc_base(name: &str) -> Option<String> {
    let last = name.rsplit('.').next()?;
    last.strip_suffix("CoroutineImplBase").or_else(|| last.strip_suffix("ImplBase")).filter(|s| !s.is_empty()).map(str::to_string)
}

/// `…CoroutineStub` / `…BlockingStub` / `…FutureStub` / `…Stub` -> service
fn grpc_stub(name: &str) -> Option<String> {
    let last = name.rsplit('.').next()?;
    ["CoroutineStub", "BlockingV2Stub", "BlockingStub", "FutureStub", "Stub"]
        .iter()
        .find_map(|s| last.strip_suffix(s))
        .filter(|s| s.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
        .map(str::to_string)
}

fn fn_name<'t>(f: Node<'t>) -> Option<Node<'t>> {
    field(f, "name").or_else(|| named_children(f).into_iter().find(|c| c.kind() == "identifier"))
}

/// The declared return type of a function (the type node after the parameters).
fn fn_return<'t>(f: Node<'t>) -> Option<Node<'t>> {
    let kids = named_children(f);
    let i = kids.iter().position(|c| c.kind() == "function_value_parameters")?;
    kids.get(i + 1).copied().filter(|c| matches!(c.kind(), "user_type" | "nullable_type"))
}

fn file_qn(ctx: &Ctx, file: &str) -> String {
    // top-level functions and properties live in the package
    let _ = file;
    ctx.pkg.clone()
}

// ---------------------------------------------------------------- pass 1

pub fn declare(_svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(root, src, None);
    let mut out = Vec::new();
    collect_types(&ctx, root, &ctx.pkg.clone(), &mut |_, qn, d| {
        let mut sym = Sym::new(SymKind::Type);
        for m in members(d, &ctx) {
            sym.fields.insert(m.name.clone(), format!("{qn}.{}", m.name));
            if let Some(t) = m.ty.and_then(|t| ctx.type_of(t)) {
                sym.field_types.insert(m.name.clone(), t);
            }
        }
        sym.is_abstract = is_interface(d, src) || has_word(d, src, "abstract") || has_word(d, src, "sealed");
        for u in supertypes(d) {
            sym.supers.push(ctx.type_candidates(&user_type_name(&ctx, u)));
        }
        out.push((qn.to_string(), sym));
        for f in body_items(d) {
            match f.kind() {
                "function_declaration" => {
                    let Some(n) = fn_name(f) else { continue };
                    let mut s = Sym::new(SymKind::Method);
                    s.returns = fn_return(f).and_then(|t| ctx.type_of(t));
                    out.push((format!("{qn}.{}", ctx.t(n)), s));
                }
                "property_declaration" => {
                    if let Some((name, v)) = prop_value(&ctx, f) {
                        if let Some(val) = ctx.string_value(v, qn) {
                            let mut s = Sym::new(SymKind::Const);
                            s.value = Some(val);
                            out.push((format!("{qn}.{name}"), s));
                        }
                    }
                }
                "companion_object" => {
                    for p in body_items(f).into_iter().filter(|p| p.kind() == "property_declaration") {
                        if let Some((name, v)) = prop_value(&ctx, p) {
                            if let Some(val) = ctx.string_value(v, qn) {
                                let mut s = Sym::new(SymKind::Const);
                                s.value = Some(val);
                                out.push((format!("{qn}.{name}"), s));
                            }
                        }
                    }
                    for g in body_items(f).into_iter().filter(|g| g.kind() == "function_declaration") {
                        if let Some(n) = fn_name(g) {
                            let mut s = Sym::new(SymKind::Method);
                            s.returns = fn_return(g).and_then(|t| ctx.type_of(t));
                            out.push((format!("{qn}.{}", ctx.t(n)), s));
                        }
                    }
                }
                _ => {}
            }
        }
        // constructor: `Order(…)` returns an Order
        let mut s = Sym::new(SymKind::Method);
        s.returns = Some(qn.to_string());
        out.push((format!("{qn}.<init>"), s));
    });
    let top = file_qn(&ctx, file);
    for n in named_children(root) {
        match n.kind() {
            "function_declaration" => {
                if let Some(name) = fn_name(n) {
                    let mut s = Sym::new(SymKind::Function);
                    s.returns = fn_return(n).and_then(|t| ctx.type_of(t));
                    out.push((qualify(&top, ctx.t(name)), s));
                }
            }
            "property_declaration" => {
                if let Some((name, v)) = prop_value(&ctx, n) {
                    if let Some(val) = ctx.string_value(v, &top) {
                        let mut s = Sym::new(SymKind::Const);
                        s.value = Some(val);
                        out.push((qualify(&top, &name), s));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn qualify(pkg: &str, name: &str) -> String {
    if pkg.is_empty() {
        name.to_string()
    } else {
        format!("{pkg}.{name}")
    }
}

fn prop_value<'t>(ctx: &Ctx, p: Node<'t>) -> Option<(String, Node<'t>)> {
    let vd = named_children(p).into_iter().find(|c| c.kind() == "variable_declaration")?;
    let name = named_children(vd).into_iter().find(|c| c.kind() == "identifier")?;
    let value = named_children(p).into_iter().rev().find(|c| !matches!(c.kind(), "modifiers" | "variable_declaration"))?;
    Some((ctx.t(name).to_string(), value))
}

// ---------------------------------------------------------------- pass 2

struct TypeInfo {
    qn: String,
    members: HashMap<String, String>,
    stubs: HashMap<String, String>,
    grpc_service: Option<String>,
    base_path: String,
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Kotlin, file);
    let mut decls = Vec::new();
    collect_types(&ctx, root, &ctx.pkg.clone(), &mut |_, qn, d| decls.push((qn.to_string(), d)));
    for (qn, d) in decls {
        let tid = em.def(NodeKind::Type, &qn, line(d), end_line(d), ctx.t(d));
        let anns = annotations(d, src);
        let base_path = anns
            .iter()
            .find(|(a, _)| a == "RequestMapping")
            .and_then(|(_, a)| annotation_strings(*a, &ctx, &qn, &["value", "path"]).into_iter().next())
            .unwrap_or_default();
        let grpc_service =
            supertypes(d).into_iter().find_map(|u| grpc_base(&user_type_name(&ctx, u))).filter(|s| proto::lookup(syms, &proto::grpc_service_key(s)).is_some());
        let mut ti = TypeInfo { qn: qn.clone(), members: HashMap::new(), stubs: HashMap::new(), grpc_service, base_path };
        for m in members(d, &ctx) {
            let fid = em.field(tid, &format!("{qn}.{}", m.name), line(m.node), m.wire.as_deref(), ctx.t(m.node));
            if let Some(t) = m.ty.and_then(|t| ctx.type_of(t)) {
                let tt = em.id(NodeKind::Type, &t);
                em.edge(fid, tt, EdgeKind::UsesType);
                ti.members.insert(m.name.clone(), t);
            }
        }
        for cp in ctor_param_types(d) {
            let (Some(n), Some(ty)) = (
                named_children(cp).into_iter().find(|c| c.kind() == "identifier"),
                named_children(cp).into_iter().find(|c| matches!(c.kind(), "user_type" | "nullable_type")),
            ) else {
                continue;
            };
            if let Some(svc) = grpc_stub(ctx.t(ty)) {
                ti.stubs.insert(ctx.t(n).to_string(), svc);
            }
            if let Some(t) = ctx.type_of(ty) {
                ti.members.entry(ctx.t(n).to_string()).or_insert(t);
            }
        }
        for p in body_items(d).into_iter().filter(|p| p.kind() == "property_declaration") {
            if let (Some((name, v)), true) = (prop_value(&ctx, p), true) {
                if v.kind() == "call_expression" {
                    if let Some(t) = named_children(v).first().and_then(|c| ctx.resolve_type(ctx.t(*c))) {
                        ti.members.entry(name).or_insert(t);
                    }
                }
            }
        }
        let mut fns: Vec<Node> = body_items(d).into_iter().filter(|f| f.kind() == "function_declaration").collect();
        fns.extend(body_items(d).into_iter().filter(|c| c.kind() == "companion_object").flat_map(body_items).filter(|f| f.kind() == "function_declaration"));
        for f in fns {
            let Some(name) = fn_name(f) else { continue };
            let mname = ctx.t(name).to_string();
            let mq = format!("{qn}.{mname}");
            let mid = em.def(NodeKind::Method, &mq, line(f), end_line(f), ctx.t(f));
            em.dispatch(mid, syms.dispatch_to(&mq));
            if let Some(svc_name) = &ti.grpc_service {
                let rpc_name = upper_first(&mname);
                if let Some(rpc) = proto::lookup(syms, &proto::grpc_by_service(svc_name, &rpc_name)) {
                    let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                    em.edge(mid, ep, EdgeKind::Exposes);
                }
            }
            for (a, an) in annotations(f, src) {
                let verbs: Vec<String> = match SPRING_VERBS.iter().find(|(n, _)| *n == a) {
                    Some((_, v)) => vec![v.to_string()],
                    None if a == "RequestMapping" => {
                        let t = ctx.t(an);
                        let v: Vec<String> = ["GET", "POST", "PUT", "PATCH", "DELETE"]
                            .iter()
                            .filter(|m| t.contains(&format!("RequestMethod.{m}")))
                            .map(|m| m.to_string())
                            .collect();
                        if v.is_empty() {
                            vec!["GET".into()]
                        } else {
                            v
                        }
                    }
                    None => vec![],
                };
                if !verbs.is_empty() {
                    let sub = annotation_strings(an, &ctx, &qn, &["value", "path"]).into_iter().next().unwrap_or_default();
                    let path = join(&ti.base_path, &sub);
                    for v in verbs {
                        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&v, &path));
                        em.edge(mid, ep, EdgeKind::Exposes);
                        for p in named_children(f).into_iter().filter(|c| c.kind() == "function_value_parameters").flat_map(named_children) {
                            if p.kind() != "parameter" {
                                continue;
                            }
                            let body = p.prev_sibling().is_some_and(|m| m.kind() == "parameter_modifiers" && ctx.t(m).contains("RequestBody"));
                            if let Some(t) = named_children(p).into_iter().find_map(|c| ctx.type_of(c)).filter(|_| body) {
                                let tt = em.id(NodeKind::Type, &t);
                                em.edge_c(ep, tt, EdgeKind::Payload, Confidence::Contract, Some(format!("@RequestBody {t}")));
                            }
                        }
                        if let Some(t) = fn_return(f).and_then(|r| ctx.type_of(r)) {
                            let tt = em.id(NodeKind::Type, &t);
                            em.edge_c(ep, tt, EdgeKind::Payload, Confidence::Contract, Some(format!("{mname} returns {t}")));
                        }
                    }
                }
                if a == "KafkaListener" {
                    for topic in annotation_strings(an, &ctx, &qn, &["topics", "value"]) {
                        let c = em.contract(NodeKind::Topic, &topic_key(&topic));
                        em.edge(mid, c, EdgeKind::Subscribes);
                    }
                }
            }
            analyze(&ctx, &mut em, f, mid, &mq, &ti);
        }
    }
    let top = file_qn(&ctx, file);
    let ti = TypeInfo { qn: top.clone(), members: HashMap::new(), stubs: HashMap::new(), grpc_service: None, base_path: String::new() };
    for n in named_children(root).into_iter().filter(|n| n.kind() == "function_declaration") {
        let Some(name) = fn_name(n) else { continue };
        let q = qualify(&top, ctx.t(name));
        let fid = em.def(NodeKind::Function, &q, line(n), end_line(n), ctx.t(n));
        analyze(&ctx, &mut em, n, fid, &q, &ti);
    }
    em.done()
}

fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

fn join(base: &str, sub: &str) -> String {
    let b = base.trim_matches('/');
    let s = sub.trim_matches('/');
    match (b.is_empty(), s.is_empty()) {
        (true, _) => format!("/{s}"),
        (false, true) => format!("/{b}"),
        (false, false) => format!("/{b}/{s}"),
    }
}

fn analyze(ctx: &Ctx, em: &mut Emit, f: Node, fid: NodeId, own: &str, ti: &TypeInfo) {
    let syms = ctx.syms.expect("extract pass");
    let mut env: HashMap<String, String> = HashMap::new();
    let mut proto_env: HashMap<String, String> = HashMap::new();
    let mut stubs: HashMap<String, String> = HashMap::new();
    let mut shadow: BTreeSet<String> = BTreeSet::new();
    let mut subs: Vec<String> = Vec::new();
    let mut pubs: Vec<String> = Vec::new();
    let mut decodes: Vec<(NodeId, String)> = Vec::new();
    let mut requests: Vec<(String, String)> = Vec::new();
    let mut req_payloads: Vec<(NodeId, String)> = Vec::new();
    for p in named_children(f).into_iter().filter(|c| c.kind() == "function_value_parameters").flat_map(named_children).filter(|p| p.kind() == "parameter") {
        let Some(n) = named_children(p).into_iter().find(|c| c.kind() == "identifier") else { continue };
        let name = ctx.t(n).to_string();
        shadow.insert(name.clone());
        if let Some(ty) = named_children(p).into_iter().find(|c| matches!(c.kind(), "user_type" | "nullable_type")) {
            if let Some(t) = ctx.type_of(ty) {
                env.insert(name.clone(), t);
            } else if let Some(m) = ctx.proto_msg(ctx.t(ty).trim_end_matches('?')) {
                proto_env.insert(name.clone(), m);
            }
            if let Some(s) = grpc_stub(ctx.t(ty)) {
                stubs.insert(name, s);
            }
        }
    }
    let mut nodes = Vec::new();
    walk(f, &mut |n| {
        nodes.push(n);
        true
    });
    let recv_type = |env: &HashMap<String, String>, shadow: &BTreeSet<String>, e: Node| -> Option<String> {
        match e.kind() {
            "identifier" => {
                let n = ctx.t(e);
                env.get(n).cloned().or_else(|| (!shadow.contains(n)).then(|| ti.members.get(n).cloned()).flatten())
            }
            "this_expression" => Some(ti.qn.clone()),
            _ => None,
        }
    };
    for n in nodes {
        match n.kind() {
            "property_declaration" if n.id() != f.id() => {
                let Some(vd) = named_children(n).into_iter().find(|c| c.kind() == "variable_declaration") else { continue };
                let Some(name) = named_children(vd).into_iter().find(|c| c.kind() == "identifier") else { continue };
                let name = ctx.t(name).to_string();
                shadow.insert(name.clone());
                let declared = named_children(vd).into_iter().find(|c| matches!(c.kind(), "user_type" | "nullable_type"));
                let value = named_children(n).into_iter().rev().find(|c| c.kind() != "variable_declaration" && c.kind() != "modifiers");
                let ty = declared.and_then(|t| ctx.type_of(t)).or_else(|| {
                    let v = value?;
                    if v.kind() != "call_expression" {
                        return None;
                    }
                    let callee = named_children(v).into_iter().next()?;
                    match callee.kind() {
                        "identifier" => {
                            let c = ctx.t(callee);
                            ctx.resolve_type(c).or_else(|| syms.returns(&qualify(&ctx.pkg, c)).map(str::to_string))
                        }
                        "navigation_expression" => {
                            let parts = named_children(callee);
                            let (r, m) = (parts.first()?, parts.last()?);
                            let o = recv_type(&env, &shadow, *r).or_else(|| ctx.resolve_type(ctx.t(*r)))?;
                            syms.returns(&format!("{o}.{}", ctx.t(*m))).filter(|t| syms.is_type(t)).map(str::to_string)
                        }
                        _ => None,
                    }
                });
                if let Some(t) = ty {
                    env.insert(name.clone(), t);
                }
                // proto message values: OrderResult.parseFrom(…), declared proto type
                let proto_t = declared.and_then(|t| ctx.proto_msg(ctx.t(t).trim_end_matches('?'))).or_else(|| {
                    let v = value?;
                    let nav = named_children(v).into_iter().next().filter(|c| c.kind() == "navigation_expression")?;
                    let parts = named_children(nav);
                    (parts.last().map(|x| ctx.t(*x)) == Some("parseFrom")).then(|| ctx.proto_msg(ctx.t(*parts.first()?))).flatten()
                });
                if let Some(m) = proto_t {
                    proto_env.insert(name.clone(), m);
                }
                if let Some(s) = declared.and_then(|t| grpc_stub(ctx.t(t))) {
                    stubs.insert(name, s);
                }
            }
            "call_expression" => {
                let Some(callee) = named_children(n).into_iter().next() else { continue };
                let args: Vec<Node> = named_children(n)
                    .into_iter()
                    .filter(|c| c.kind() == "value_arguments")
                    .flat_map(named_children)
                    .filter_map(|va| named_children(va).into_iter().last())
                    .collect();
                let has_lambda = named_children(n).iter().any(|c| c.kind() == "annotated_lambda");
                let (recv, mname) = match callee.kind() {
                    "identifier" => (None, ctx.t(callee)),
                    "navigation_expression" => {
                        let parts = named_children(callee);
                        match (parts.first(), parts.last()) {
                            (Some(r), Some(m)) if parts.len() >= 2 => (Some(*r), ctx.t(*m)),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                // resolve the call
                let owner = match recv {
                    None => {
                        let t = ctx.resolve_type(mname);
                        if let Some(t) = t {
                            // constructor call
                            let id = em.id(NodeKind::Type, &t);
                            em.edge(fid, id, EdgeKind::UsesType);
                            None
                        } else if syms.is_callable(&format!("{}.{mname}", ti.qn)) {
                            Some(ti.qn.clone())
                        } else {
                            let q = qualify(&ctx.pkg, mname);
                            if syms.is_callable(&q) && q != own {
                                let id = em.id(NodeKind::Function, &q);
                                em.edge(fid, id, EdgeKind::Calls);
                            }
                            None
                        }
                    }
                    Some(r) => recv_type(&env, &shadow, r)
                        .or_else(|| (r.kind() == "identifier" && !shadow.contains(ctx.t(r))).then(|| ctx.resolve_type(ctx.t(r))).flatten()),
                };
                if let Some(o) = &owner {
                    let q = format!("{o}.{mname}");
                    if syms.is_callable(&q) && q != own {
                        let id = em.id(NodeKind::Method, &q);
                        em.edge(fid, id, EdgeKind::Calls);
                    }
                }
                // gRPC stub
                let stub_svc = recv.and_then(|r| {
                    let mut r = r;
                    // stub.withDeadlineAfter(…).getCart(…)
                    while r.kind() == "call_expression" {
                        r = named_children(r).into_iter().next().and_then(|c| {
                            if c.kind() == "navigation_expression" {
                                named_children(c).into_iter().next()
                            } else {
                                None
                            }
                        })?;
                    }
                    (r.kind() == "identifier").then(|| stubs.get(ctx.t(r)).or_else(|| ti.stubs.get(ctx.t(r))).cloned()).flatten()
                });
                if let Some(svc) = stub_svc {
                    if let Some(rpc) = proto::lookup(syms, &proto::grpc_by_service(&svc, &upper_first(mname))) {
                        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                        em.edge(fid, ep, EdgeKind::Requests);
                    }
                }
                let recv_text = recv.map(|r| ctx.t(r).to_ascii_lowercase()).unwrap_or_default();
                // RestTemplate
                if let Some((_, verb)) = REST_TEMPLATE
                    .iter()
                    .find(|(m, _)| *m == mname)
                    .filter(|_| recv_text.contains("rest") || recv_text.contains("template") || owner.as_deref().is_some_and(|o| o.ends_with("RestTemplate")))
                {
                    if let Some(url) = args.first().and_then(|a| ctx.url_value(*a, &ti.qn)) {
                        requests.push((verb.to_string(), url));
                        // response type: `Invoice::class.java`; request body: a typed value
                        for a in &args[1..] {
                            let t = ctx.t(*a);
                            if let Some(ty) = t.split_once("::class").and_then(|(name, _)| ctx.resolve_type(name.trim())) {
                                req_payloads.push((em.id(NodeKind::Type, &ty), format!("{mname}(…, {}::class)", ty.rsplit('.').next().unwrap_or(&ty))));
                            } else if let Some(ty) = recv_type(&env, &shadow, *a) {
                                req_payloads.push((em.id(NodeKind::Type, &ty), format!("{mname}(…, {t})")));
                            }
                        }
                    }
                }
                // WebClient: client.get().uri("/p"), Ktor: client.get("…")
                if mname == "uri" {
                    let verb = recv
                        .and_then(|r| (r.kind() == "call_expression").then(|| named_children(r).into_iter().next()).flatten())
                        .and_then(|c| named_children(c).into_iter().last())
                        .map(|m| ctx.t(m).to_ascii_uppercase())
                        .filter(|v| HTTP_VERBS.contains(&v.to_ascii_lowercase().as_str()));
                    if let (Some(v), Some(url)) = (verb, args.first().and_then(|a| ctx.url_value(*a, &ti.qn))) {
                        requests.push((v, url));
                    }
                }
                if HTTP_VERBS.contains(&mname) && recv.is_some() && (recv_text.contains("client") || recv_text.contains("http")) {
                    if let Some(url) = args.first().and_then(|a| ctx.url_value(*a, &ti.qn)) {
                        requests.push((mname.to_ascii_uppercase(), url));
                    }
                }
                // Ktor routing: get("/p") { … }
                if recv.is_none() && has_lambda && HTTP_VERBS.contains(&mname) {
                    if let Some(path) = args.first().and_then(|a| ctx.string_value(*a, &ti.qn)).filter(|p| p.starts_with('/')) {
                        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(mname, &path));
                        em.edge(fid, ep, EdgeKind::Exposes);
                    }
                }
                // messaging
                if mname == "subscribe" {
                    for a in args.iter().take(1) {
                        let items: Vec<Node> = if a.kind() == "call_expression" {
                            named_children(*a)
                                .into_iter()
                                .filter(|c| c.kind() == "value_arguments")
                                .flat_map(named_children)
                                .filter_map(|va| named_children(va).into_iter().last())
                                .collect()
                        } else {
                            vec![*a]
                        };
                        subs.extend(items.into_iter().filter_map(|i| ctx.string_value(i, &ti.qn)));
                    }
                } else if is_publish(mname) {
                    // send(ProducerRecord(topic, …)) or send(topic, …)
                    let topic = args.first().and_then(|a| {
                        if a.kind() == "call_expression" && named_children(*a).first().is_some_and(|c| ctx.t(*c).ends_with("ProducerRecord")) {
                            named_children(*a)
                                .into_iter()
                                .filter(|c| c.kind() == "value_arguments")
                                .flat_map(named_children)
                                .filter_map(|va| named_children(va).into_iter().last())
                                .next()
                                .and_then(|t| ctx.string_value(t, &ti.qn))
                        } else {
                            ctx.string_value(*a, &ti.qn)
                        }
                    });
                    if let Some(t) = topic {
                        pubs.push(t);
                    }
                }
                if mname == "parseFrom" {
                    if let Some(msg) = recv.and_then(|r| ctx.proto_msg(ctx.t(r))) {
                        decodes.push((proto::proto_id(NodeKind::Type, &msg), format!("{msg}.parseFrom(…)")));
                    }
                }
            }
            "navigation_expression" => {
                if n.parent().is_some_and(|p| p.kind() == "call_expression" && named_children(p).first().is_some_and(|c| c.id() == n.id())) {
                    continue;
                }
                let parts = named_children(n);
                let (Some(r), Some(m)) = (parts.first(), parts.last()) else { continue };
                if parts.len() < 2 {
                    continue;
                }
                let name = ctx.t(*m);
                if r.kind() == "identifier" {
                    if let Some(msg) = proto_env.get(ctx.t(*r)) {
                        if let Some(fq) = proto::field_of(syms, msg, name) {
                            em.edge(fid, proto::proto_id(NodeKind::Field, fq), EdgeKind::References);
                        }
                        continue;
                    }
                }
                if let Some(t) = recv_type(&env, &shadow, *r) {
                    if let Some(fq) = syms.field(&t, name) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(fid, id, EdgeKind::References);
                    }
                }
            }
            "user_type" => {
                if let Some(t) = ctx.type_of(n) {
                    let id = em.id(NodeKind::Type, &t);
                    em.edge(fid, id, EdgeKind::UsesType);
                }
            }
            _ => {}
        }
    }
    for t in subs {
        let c = em.contract(NodeKind::Topic, &topic_key(&t));
        em.edge(fid, c, EdgeKind::Subscribes);
        for (ty, ev) in &decodes {
            em.edge_c(c, *ty, EdgeKind::Payload, Confidence::Contract, Some(format!("{ev} in subscriber of {t}")));
        }
    }
    for t in pubs {
        let c = em.contract(NodeKind::Topic, &topic_key(&t));
        em.edge(fid, c, EdgeKind::Publishes);
    }
    let conf = if requests.len() == 1 { Confidence::Contract } else { Confidence::Heuristic };
    for (verb, path) in requests {
        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&verb, &path));
        em.edge(fid, ep, EdgeKind::Requests);
        for (t, ev) in &req_payloads {
            em.edge_c(ep, *t, EdgeKind::Payload, conf, Some(format!("{ev}, client of {verb} {path}")));
        }
    }
}
