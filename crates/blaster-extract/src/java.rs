//! Java extractor (Spring, Jackson, Kafka / Rabbit / JMS, RestTemplate,
//! RestClient / WebClient, Feign, JAX-RS).
//!
//! Qualified names: `<package>.<Type>[.<Nested>][.<member>]`, the package
//! taken from the `package` declaration. Constructors are methods named
//! after their type (`com.x.Invoice.Invoice`).
//!
//! Wire names: `@JsonProperty("x")` on a field or record component, else
//! `@JsonNaming(...SnakeCaseStrategy...)` on the type, else the Java name
//! (Jackson's default).
//!
//! Contracts:
//! * serving: `@RequestMapping` on the type + `@GetMapping` / `@PostMapping` /
//!   … / `@RequestMapping(method = …)` on the method; JAX-RS `@Path` + `@GET` …
//!   Payload = return type (unwrapping `ResponseEntity`, `List`, `Optional`,
//!   `Mono`, …) and `@RequestBody` parameters;
//! * calling: `@FeignClient` interfaces (same annotations, as requests),
//!   `RestTemplate.getForObject(url, T.class)` and friends, fluent
//!   `RestClient` / `WebClient` chains `.get().uri(url)…body(T.class)`;
//! * messaging: `@KafkaListener(topics = …)`, `@RabbitListener(queues = …)`,
//!   `@JmsListener(destination = …)` with the payload parameter type;
//!   `kafkaTemplate.send(topic, payload)` / `convertAndSend(…)` with the
//!   payload's static type. Topic and route strings may be `static final`
//!   constants, also from other classes;
//! * gRPC: classes extending `XServiceGrpc.XServiceImplBase` serve the
//!   service's rpcs, fields / locals of type `XServiceGrpc.X…Stub` are
//!   clients, and generated getters on proto messages (`req.getUserId()`,
//!   `getItemsList()`) reference the proto fields.

use crate::emit::Emit;
use crate::project::Service;
use crate::proto;
use crate::symbols::{is_publish, Decls, Sym, SymKind, SymbolTable};
use crate::util::*;
use blaster_core::contract::{endpoint_key, topic_key};
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::{BTreeMap, HashMap, HashSet};
use tree_sitter::Node;

const TYPE_DECLS: &[&str] = &["class_declaration", "record_declaration", "interface_declaration", "enum_declaration"];

/// Generic wrappers whose first type argument is the real payload.
const WRAPPERS: &[&str] = &[
    "List",
    "Set",
    "Collection",
    "Iterable",
    "Optional",
    "ResponseEntity",
    "HttpEntity",
    "Mono",
    "Flux",
    "CompletableFuture",
    "Future",
    "Page",
    "Stream",
    "Message",
    "ConsumerRecord",
];

const MAPPING_METHODS: &[(&str, &str)] =
    &[("GetMapping", "GET"), ("PostMapping", "POST"), ("PutMapping", "PUT"), ("DeleteMapping", "DELETE"), ("PatchMapping", "PATCH")];
const JAXRS_METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH"];
const LISTENERS: &[(&str, &[&str])] = &[
    ("KafkaListener", &["topics", "value"]),
    ("RabbitListener", &["queues", "value"]),
    ("JmsListener", &["destination", "value"]),
    ("SqsListener", &["value", "queueNames"]),
];
const REST_TEMPLATE: &[(&str, &str)] = &[
    ("getForObject", "GET"),
    ("getForEntity", "GET"),
    ("postForObject", "POST"),
    ("postForEntity", "POST"),
    ("postForLocation", "POST"),
    ("patchForObject", "PATCH"),
    ("put", "PUT"),
    ("delete", "DELETE"),
];
const FLUENT_VERBS: &[(&str, &str)] = &[("get", "GET"), ("post", "POST"), ("put", "PUT"), ("delete", "DELETE"), ("patch", "PATCH")];

struct Ctx<'a> {
    pkg: String,
    /// simple name -> fully qualified (single-type imports)
    imports: HashMap<String, String>,
    /// `import a.b.*;`
    wildcards: Vec<String>,
    /// static member simple name -> `a.b.Type.MEMBER`
    static_imports: HashMap<String, String>,
    /// types declared in this file: simple name -> qualified name
    local_types: HashMap<String, String>,
    src: &'a str,
    syms: Option<&'a SymbolTable>,
}

impl<'a> Ctx<'a> {
    fn new(root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let mut c =
            Ctx { pkg: String::new(), imports: HashMap::new(), wildcards: Vec::new(), static_imports: HashMap::new(), local_types: HashMap::new(), src, syms };
        for n in named_children(root) {
            match n.kind() {
                "package_declaration" => {
                    if let Some(p) = named_children(n).into_iter().find(|x| matches!(x.kind(), "scoped_identifier" | "identifier")) {
                        c.pkg = text(p, src).to_string();
                    }
                }
                "import_declaration" => {
                    let is_static = children(n).iter().any(|x| x.kind() == "static");
                    let wildcard = children(n).iter().any(|x| x.kind() == "asterisk");
                    let Some(p) = named_children(n).into_iter().find(|x| matches!(x.kind(), "scoped_identifier" | "identifier")) else { continue };
                    let path = text(p, src).to_string();
                    if wildcard {
                        if !is_static {
                            c.wildcards.push(path);
                        }
                    } else if let Some((_, last)) = path.rsplit_once('.') {
                        if is_static {
                            c.static_imports.insert(last.to_string(), path.clone());
                        } else {
                            c.imports.insert(last.to_string(), path.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        let mut locals = HashMap::new();
        collect_types(&c, root, &c.pkg.clone(), &mut |name, qn, _| {
            locals.entry(name.to_string()).or_insert_with(|| qn.to_string());
        });
        c.local_types = locals;
        c
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn known(&self, qn: &str) -> bool {
        self.syms.is_some_and(|s| s.is_type(qn))
    }

    /// Qualified name for a type name as written (`Order`, `Outer.Inner`,
    /// `com.x.Order`). In the declare pass (no symbol table) the best guess
    /// is returned; in the extract pass only types that exist.
    fn resolve_type(&self, name: &str) -> Option<String> {
        let candidates = self.type_candidates(name);
        match self.syms {
            None => candidates.into_iter().next(),
            Some(_) => candidates.into_iter().find(|c| self.known(c)),
        }
    }

    /// Qualified names a type name can denote, most likely first.
    fn type_candidates(&self, name: &str) -> Vec<String> {
        let (head, rest) = match name.split_once('.') {
            Some((h, r)) => (h, Some(r)),
            None => (name, None),
        };
        let with_rest = |base: &str| match rest {
            Some(r) => format!("{base}.{r}"),
            None => base.to_string(),
        };
        let mut candidates = Vec::new();
        if let Some(q) = self.local_types.get(head) {
            candidates.push(with_rest(q));
        }
        if let Some(q) = self.imports.get(head) {
            candidates.push(with_rest(q));
        }
        candidates.push(with_rest(&self.qual(head)));
        for w in &self.wildcards {
            candidates.push(with_rest(&format!("{w}.{head}")));
        }
        if rest.is_some() {
            candidates.push(name.to_string());
        }
        candidates
    }

    fn qual(&self, name: &str) -> String {
        if self.pkg.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.pkg)
        }
    }

    /// The payload type a type expression denotes: wrappers and arrays are
    /// unwrapped, primitives and unknown types give `None` in the extract pass.
    fn type_of(&self, n: Node) -> Option<String> {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" | "identifier" | "scoped_identifier" => {
                let name = self.t(n);
                if matches!(name, "String" | "Object" | "Integer" | "Long" | "Boolean" | "Double" | "Void" | "var") {
                    return None;
                }
                self.resolve_type(name)
            }
            "generic_type" => {
                let kids = named_children(n);
                let base = kids.first()?;
                let simple = self.t(*base).rsplit('.').next().unwrap_or("");
                if WRAPPERS.contains(&simple) {
                    let args = kids.iter().find(|k| k.kind() == "type_arguments")?;
                    // Map<K, V> style wrappers do not occur here; take the last
                    // argument for ResponseEntity-like single-arg wrappers.
                    named_children(*args).into_iter().find_map(|a| self.type_of(a))
                } else {
                    self.type_of(*base)
                }
            }
            "array_type" => field(n, "element").or_else(|| named_children(n).into_iter().next()).and_then(|e| self.type_of(e)),
            "annotated_type" => named_children(n).into_iter().find_map(|c| if c.kind().ends_with("annotation") { None } else { self.type_of(c) }),
            _ => None,
        }
    }

    /// A string-valued expression: literal, `static final` constant (own
    /// class, other class, static import) or a `+` concatenation of those.
    fn string_value(&self, n: Node, class: &str) -> Option<String> {
        match n.kind() {
            "string_literal" => Some(unquote(self.t(n)).to_string()),
            "parenthesized_expression" => named_children(n).into_iter().next().and_then(|c| self.string_value(c, class)),
            "binary_expression" => {
                let (l, r) = (field(n, "left")?, field(n, "right")?);
                Some(format!("{}{}", self.string_value(l, class)?, self.string_value(r, class)?))
            }
            "identifier" => {
                let name = self.t(n);
                let syms = self.syms?;
                let mut scope = class.to_string();
                loop {
                    if let Some(v) = syms.const_str(&format!("{scope}.{name}")) {
                        return Some(v.to_string());
                    }
                    match scope.rsplit_once('.') {
                        Some((outer, _)) if self.known(outer) => scope = outer.to_string(),
                        _ => break,
                    }
                }
                self.static_imports.get(name).and_then(|q| syms.const_str(q)).map(str::to_string)
            }
            "field_access" => {
                let (obj, f) = (field(n, "object")?, field(n, "field")?);
                let t = self.resolve_type(self.t(obj))?;
                self.syms?.const_str(&format!("{t}.{}", self.t(f))).map(str::to_string)
            }
            _ => None,
        }
    }

    /// Like [`Ctx::string_value`] but tolerant: unknown pieces of a
    /// concatenation become path parameters, a leading unknown piece (a base
    /// URL variable) and any scheme + host are dropped.
    fn url_value(&self, n: Node, class: &str) -> Option<String> {
        let mut pieces = Vec::new();
        flatten_concat(n, &mut pieces);
        let mut out = String::new();
        let mut any_literal = false;
        for (i, p) in pieces.iter().enumerate() {
            match self.string_value(*p, class) {
                Some(s) => {
                    any_literal = true;
                    out.push_str(&s);
                }
                None if i == 0 => {}
                None => out.push_str("{p}"),
            }
        }
        if !any_literal {
            return None;
        }
        if let Some(i) = out.find("://") {
            let after = &out[i + 3..];
            out = after.find('/').map(|j| after[j..].to_string()).unwrap_or_else(|| "/".to_string());
        }
        out.starts_with('/').then_some(out)
    }
}

fn flatten_concat<'t>(n: Node<'t>, out: &mut Vec<Node<'t>>) {
    if n.kind() == "binary_expression" && children(n).iter().any(|c| c.kind() == "+") {
        if let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) {
            flatten_concat(l, out);
            flatten_concat(r, out);
            return;
        }
    }
    out.push(n);
}

fn modifiers(n: Node) -> Option<Node> {
    named_children(n).into_iter().find(|c| c.kind() == "modifiers")
}

fn has_keyword(n: Node, kw: &str) -> bool {
    modifiers(n).is_some_and(|m| children(m).iter().any(|c| c.kind() == kw))
}

/// Annotations on a declaration: (simple name, node).
fn annotations<'t>(n: Node<'t>, src: &str) -> Vec<(String, Node<'t>)> {
    let Some(m) = modifiers(n) else { return vec![] };
    named_children(m)
        .into_iter()
        .filter(|a| matches!(a.kind(), "annotation" | "marker_annotation"))
        .filter_map(|a| {
            let name = field(a, "name")?;
            Some((text(name, src).rsplit('.').next().unwrap_or("").to_string(), a))
        })
        .collect()
}

/// Values of an annotation argument: the unnamed one (`@X("a")`) when
/// `keys` contains "value", or those of the named pairs in `keys`. Array
/// initialisers are flattened.
fn annotation_values<'t>(a: Node<'t>, keys: &[&str], src: &str) -> Vec<Node<'t>> {
    let Some(args) = field(a, "arguments") else { return vec![] };
    let mut out = Vec::new();
    let mut push = |v: Node<'t>| {
        if v.kind() == "element_value_array_initializer" {
            out.extend(named_children(v));
        } else {
            out.push(v);
        }
    };
    for c in named_children(args) {
        if c.kind() == "element_value_pair" {
            let (Some(k), Some(v)) = (field(c, "key"), field(c, "value")) else { continue };
            if keys.contains(&text(k, src)) {
                push(v);
            }
        } else if keys.contains(&"value") {
            push(c);
        }
    }
    out
}

fn snake(name: &str) -> String {
    let mut s = String::new();
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                s.push('_');
            }
            s.push(ch.to_ascii_lowercase());
        } else {
            s.push(ch);
        }
    }
    s
}

fn body_items<'t>(decl: Node<'t>) -> Vec<Node<'t>> {
    let Some(body) = field(decl, "body") else { return vec![] };
    let mut items = Vec::new();
    for c in named_children(body) {
        if c.kind() == "enum_body_declarations" {
            items.extend(named_children(c));
        } else {
            items.push(c);
        }
    }
    items
}

/// Visit every type declaration (nested ones too): (simple name, qn, node).
fn collect_types<'t>(ctx: &Ctx, n: Node<'t>, prefix: &str, f: &mut dyn FnMut(&str, &str, Node<'t>)) {
    let decls: Vec<Node> = if n.kind() == "program" { named_children(n) } else { body_items(n) };
    for d in decls.into_iter().filter(|d| TYPE_DECLS.contains(&d.kind())) {
        let Some(name) = field(d, "name") else { continue };
        let name = text(name, ctx.src);
        let qn = if prefix.is_empty() { name.to_string() } else { format!("{prefix}.{name}") };
        f(name, &qn, d);
        collect_types(ctx, d, &qn, f);
    }
}

/// grpc-java `AbstractStub` methods that return a configured copy of the stub.
const STUB_OPTIONS: &[&str] = &[
    "withDeadline",
    "withDeadlineAfter",
    "withInterceptors",
    "withCallCredentials",
    "withCompression",
    "withWaitForReady",
    "withOption",
    "withExecutor",
    "withMaxInboundMessageSize",
    "withMaxOutboundMessageSize",
    "withOnReadyThreshold",
    "withChannel",
];

/// A field or record component: (name, declaration node, type node, wire name).
struct FieldDecl<'t> {
    name: String,
    node: Node<'t>,
    ty: Option<Node<'t>>,
    wire: Option<String>,
}

fn json_property(decl: Node, src: &str) -> Option<String> {
    annotations(decl, src)
        .into_iter()
        .find(|(n, _)| n == "JsonProperty")
        .and_then(|(_, a)| annotation_values(a, &["value"], src).into_iter().find(|v| v.kind() == "string_literal").map(|v| unquote(text(v, src)).to_string()))
}

fn fields_of<'t>(decl: Node<'t>, src: &str) -> Vec<FieldDecl<'t>> {
    let snake_case = annotations(decl, src).iter().any(|(n, a)| n == "JsonNaming" && text(*a, src).contains("Snake"));
    let wire = |name: &str, explicit: Option<String>| explicit.or_else(|| snake_case.then(|| snake(name)));
    let mut out = Vec::new();
    if decl.kind() == "record_declaration" {
        if let Some(ps) = field(decl, "parameters") {
            for p in named_children(ps).into_iter().filter(|p| p.kind() == "formal_parameter") {
                let Some(n) = field(p, "name") else { continue };
                let name = text(n, src).to_string();
                out.push(FieldDecl { wire: wire(&name, json_property(p, src)), name, node: p, ty: field(p, "type") });
            }
        }
    }
    for fd in body_items(decl).into_iter().filter(|f| f.kind() == "field_declaration") {
        if has_keyword(fd, "static") {
            continue; // constants and static state are not part of the wire shape
        }
        let ignored = has_keyword(fd, "transient") || annotations(fd, src).iter().any(|(n, _)| n == "JsonIgnore");
        let explicit = if ignored { Some(String::new()) } else { json_property(fd, src) };
        let mut c = fd.walk();
        for d in fd.children_by_field_name("declarator", &mut c) {
            let Some(n) = field(d, "name") else { continue };
            let name = text(n, src).to_string();
            out.push(FieldDecl { wire: wire(&name, explicit.clone()), name, node: fd, ty: field(fd, "type") });
        }
    }
    out
}

/// `static final String X = "…"` (and interface constants).
fn constants_of<'t>(decl: Node<'t>, src: &str) -> Vec<(String, Node<'t>)> {
    let interface = decl.kind() == "interface_declaration";
    let mut out = Vec::new();
    for fd in body_items(decl).into_iter().filter(|f| matches!(f.kind(), "field_declaration" | "constant_declaration")) {
        if !(interface || fd.kind() == "constant_declaration" || (has_keyword(fd, "static") && has_keyword(fd, "final"))) {
            continue;
        }
        let mut c = fd.walk();
        for d in fd.children_by_field_name("declarator", &mut c) {
            if let (Some(n), Some(v)) = (field(d, "name"), field(d, "value")) {
                out.push((text(n, src).to_string(), v));
            }
        }
    }
    out
}

// ---------------------------------------------------------------- pass 1

pub fn declare(_svc: &Service, _file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(root, src, None);
    let mut out = Vec::new();
    collect_types(&ctx, root, &ctx.pkg.clone(), &mut |name, qn, d| {
        let mut sym = Sym::new(SymKind::Type);
        for f in fields_of(d, src) {
            sym.fields.insert(f.name.clone(), format!("{qn}.{}", f.name));
        }
        sym.is_abstract = d.kind() == "interface_declaration" || has_keyword(d, "abstract");
        // extends / implements: the type names, generic arguments dropped
        let clauses: Vec<Node> = ["superclass", "interfaces"]
            .iter()
            .filter_map(|f| field(d, f))
            .chain(named_children(d).into_iter().filter(|c| matches!(c.kind(), "extends_interfaces" | "super_interfaces" | "superclass")))
            .collect();
        let mut seen = HashSet::new();
        for c in clauses {
            if !seen.insert(c.id()) {
                continue;
            }
            for t in descendants_of_kind(c, "type_identifier").into_iter().chain(descendants_of_kind(c, "scoped_type_identifier")) {
                // skip generic arguments: `implements Repo<Order>` names Repo only
                if t.parent().is_some_and(|p| p.kind() == "type_arguments" || p.kind() == "scoped_type_identifier") {
                    continue;
                }
                sym.supers.push(ctx.type_candidates(ctx.t(t)));
            }
        }
        out.push((qn.to_string(), sym));
        for item in body_items(d) {
            match item.kind() {
                "method_declaration" => {
                    let Some(n) = field(item, "name") else { continue };
                    let mut ms = Sym::new(SymKind::Method);
                    ms.returns = field(item, "type").and_then(|t| ctx.type_of(t));
                    out.push((format!("{qn}.{}", ctx.t(n)), ms));
                }
                "constructor_declaration" | "compact_constructor_declaration" => {
                    let mut ms = Sym::new(SymKind::Method);
                    ms.returns = Some(qn.to_string());
                    out.push((format!("{qn}.{name}"), ms));
                }
                _ => {}
            }
        }
        for (c, v) in constants_of(d, src) {
            if v.kind() == "string_literal" {
                let mut s = Sym::new(SymKind::Const);
                s.value = Some(unquote(text(v, src)).to_string());
                out.push((format!("{qn}.{c}"), s));
            }
        }
    });
    out
}

// ---------------------------------------------------------------- pass 2

struct TypeCtx {
    qn: String,
    /// field name -> field type (known types only)
    field_types: HashMap<String, String>,
    field_names: HashSet<String>,
    base_path: String,
    feign: bool,
    /// gRPC service this class implements (`…ImplBase`)
    grpc_service: Option<String>,
    /// field name -> gRPC service of a stub field
    stubs: HashMap<String, String>,
}

/// `CartServiceGrpc.CartServiceBlockingStub` -> `CartService`.
fn stub_service(type_text: &str) -> Option<String> {
    if let Some((before, after)) = type_text.split_once("Grpc.") {
        return after.ends_with("Stub").then(|| before.rsplit(['.', '<', ' ']).next().unwrap_or(before).to_string());
    }
    // Imported nested class: `ProductCatalogServiceBlockingStub` (the rpc lookup
    // that follows confirms the service exists in a .proto).
    let simple = type_text.trim().rsplit('.').next()?;
    ["BlockingV2Stub", "BlockingStub", "FutureStub", "CoroutineStub", "Stub"]
        .iter()
        .find_map(|suf| simple.strip_suffix(suf))
        .filter(|s| s.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
        .map(str::to_string)
}

/// Proto field named by a generated accessor: `getUserId` / `getItemsList` /
/// `getItemsCount` / `hasAddress` -> `user_id` / `items` / `address`.
fn accessor_field<'a>(syms: &'a SymbolTable, msg: &str, method: &str) -> Option<&'a str> {
    let base = ["get", "has", "set", "addAll", "add", "clear", "put", "remove"].iter().find_map(|p| method.strip_prefix(p)).unwrap_or(method);
    let mut cands = vec![base.to_string()];
    for suf in ["List", "Count", "Map", "OrBuilder", "Value", "Bytes", "OrDefault", "OrThrow"] {
        if let Some(b) = base.strip_suffix(suf) {
            cands.push(b.to_string());
        }
    }
    cands.iter().find_map(|c| proto::field_of(syms, msg, c))
}

/// Proto message a Java type expression names (`AdRequest`, `Demo.AdRequest`).
fn proto_msg_of(ctx: &Ctx, ty: Node) -> Option<String> {
    let simple = ctx.t(ty).rsplit('.').next()?.split('<').next()?.trim().to_string();
    proto::lookup(ctx.syms?, &proto::proto_message(&simple)).map(str::to_string)
}

#[derive(Default)]
struct Contracts {
    /// (method, path, handler qn, serving?)
    routes: Vec<(String, String, String, bool)>,
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::Java, file);
    let mut contracts = Contracts::default();
    let mut payloads: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new(); // handler qn -> (type, evidence)
    let mut decls = Vec::new();
    collect_types(&ctx, root, &ctx.pkg.clone(), &mut |_, qn, d| decls.push((qn.to_string(), d)));

    for (qn, d) in decls {
        let tid = em.def(NodeKind::Type, &qn, line(d), end_line(d), ctx.t(d));
        let anns = annotations(d, src);
        let base_path = anns
            .iter()
            .find(|(n, _)| n == "RequestMapping" || n == "Path")
            .and_then(|(_, a)| annotation_values(*a, &["value", "path"], src).into_iter().find_map(|v| ctx.string_value(v, &qn)))
            .unwrap_or_default();
        let feign = anns.iter().any(|(n, _)| n == "FeignClient");
        let grpc_service = field(d, "superclass")
            .map(|s| ctx.t(s).trim_start_matches("extends").trim().to_string())
            .and_then(|s| s.rsplit('.').next().and_then(|l| l.strip_suffix("ImplBase")).map(str::to_string));
        let mut stubs = HashMap::new();
        for f in fields_of(d, src) {
            if let Some(svc) = f.ty.and_then(|t| stub_service(ctx.t(t))) {
                stubs.insert(f.name.clone(), svc);
            }
        }
        let mut tc = TypeCtx { qn: qn.clone(), field_types: HashMap::new(), field_names: HashSet::new(), base_path, feign, grpc_service, stubs };
        for f in fields_of(d, src) {
            let fq = format!("{qn}.{}", f.name);
            let fid = em.field_span(tid, &fq, line(f.node), end_line(f.node), f.wire.as_deref(), ctx.t(f.node));
            if let Some(t) = f.ty.and_then(|t| ctx.type_of(t)) {
                let tt = em.id(NodeKind::Type, &t);
                em.edge(fid, tt, EdgeKind::UsesType);
                tc.field_types.insert(f.name.clone(), t);
            }
            tc.field_names.insert(f.name);
        }
        for item in body_items(d) {
            let mq = match item.kind() {
                "method_declaration" => match field(item, "name") {
                    Some(n) => format!("{qn}.{}", ctx.t(n)),
                    None => continue,
                },
                "constructor_declaration" | "compact_constructor_declaration" => format!("{qn}.{}", qn.rsplit('.').next().unwrap_or(&qn)),
                _ => continue,
            };
            let mid = em.def(NodeKind::Method, &mq, line(item), end_line(item), ctx.t(item));
            em.dispatch(mid, syms.dispatch_to(&mq));
            analyze_method(&ctx, &mut em, item, mid, &mq, &tc, &mut contracts, &mut payloads);
        }
    }

    for (method, path, handler, serving) in contracts.routes {
        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&method, &path));
        let hid = em.id(NodeKind::Method, &handler);
        em.edge(hid, ep, if serving { EdgeKind::Exposes } else { EdgeKind::Requests });
        for (ty, ev) in payloads.get(&handler).into_iter().flatten() {
            let tid = em.id(NodeKind::Type, ty);
            em.edge_c(ep, tid, EdgeKind::Payload, Confidence::Contract, Some(ev.clone()));
        }
    }
    em.done()
}

fn join_paths(base: &str, sub: &str) -> String {
    let b = base.trim_end_matches('/');
    let s = sub.trim_start_matches('/');
    let p = match (b.is_empty(), s.is_empty()) {
        (true, true) => String::new(),
        (true, false) => s.to_string(),
        (false, true) => b.trim_start_matches('/').to_string(),
        (false, false) => format!("{}/{s}", b.trim_start_matches('/')),
    };
    format!("/{p}")
}

fn is_name_of(n: Node, parent_kind: &str, field_name: &str) -> bool {
    n.parent().is_some_and(|p| p.kind() == parent_kind && field(p, field_name).is_some_and(|x| x.id() == n.id()))
}

#[allow(clippy::too_many_arguments)]
fn analyze_method(
    ctx: &Ctx,
    em: &mut Emit,
    m: Node,
    mid: NodeId,
    own: &str,
    tc: &TypeCtx,
    contracts: &mut Contracts,
    payloads: &mut BTreeMap<String, Vec<(String, String)>>,
) {
    let syms = ctx.syms.expect("extract pass");
    let src = ctx.src;
    let class = tc.qn.as_str();
    let short = own.rsplit('.').next().unwrap_or(own);

    // Parameters and locals: name -> type (known types), and every local name
    // (they shadow fields of the same name).
    let mut env: HashMap<String, String> = HashMap::new();
    let mut shadow: HashSet<String> = HashSet::new();
    let mut params: Vec<(Node, Option<String>)> = Vec::new();
    // variable -> proto message (generated class, not in the repo)
    let mut proto_env: HashMap<String, String> = HashMap::new();
    // variable -> gRPC service of a stub
    let mut stubs: HashMap<String, String> = HashMap::new();
    if let Some(ps) = field(m, "parameters") {
        for p in named_children(ps).into_iter().filter(|p| matches!(p.kind(), "formal_parameter" | "spread_parameter")) {
            let name = field(p, "name").or_else(|| descendants_of_kind(p, "identifier").into_iter().last());
            let ty = field(p, "type").or_else(|| named_children(p).into_iter().find(|c| c.kind().ends_with("type") || c.kind() == "type_identifier"));
            let t = ty.and_then(|t| ctx.type_of(t));
            if let Some(n) = name {
                shadow.insert(ctx.t(n).to_string());
                if let Some(t) = &t {
                    env.insert(ctx.t(n).to_string(), t.clone());
                } else if let Some(msg) = ty.and_then(|t| proto_msg_of(ctx, t)) {
                    proto_env.insert(ctx.t(n).to_string(), msg);
                }
            }
            params.push((p, t));
        }
    }
    // gRPC server method of an `…ImplBase` subclass.
    if let Some(rpc) = tc.grpc_service.as_deref().and_then(|svc| proto::lookup(syms, &proto::grpc_by_service(svc, short))) {
        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
        em.edge(mid, ep, EdgeKind::Exposes);
    }
    let return_type = field(m, "type").and_then(|t| ctx.type_of(t));

    // Contracts declared by annotations.
    let anns = annotations(m, src);
    let mut route_methods: Vec<(String, String)> = Vec::new();
    for (name, a) in &anns {
        if let Some((_, verb)) = MAPPING_METHODS.iter().find(|(n, _)| n == name) {
            let paths: Vec<String> = annotation_values(*a, &["value", "path"], src).into_iter().filter_map(|v| ctx.string_value(v, class)).collect();
            if paths.is_empty() {
                route_methods.push((verb.to_string(), String::new()));
            }
            route_methods.extend(paths.into_iter().map(|p| (verb.to_string(), p)));
        } else if name == "RequestMapping" {
            let verbs: Vec<String> = annotation_values(*a, &["method"], src)
                .into_iter()
                .filter_map(|v| JAXRS_METHODS.iter().find(|m| ctx.t(v).ends_with(*m)).map(|m| m.to_string()))
                .collect();
            let verbs = if verbs.is_empty() { vec!["GET".to_string()] } else { verbs };
            let paths: Vec<String> = annotation_values(*a, &["value", "path"], src).into_iter().filter_map(|v| ctx.string_value(v, class)).collect();
            let paths = if paths.is_empty() { vec![String::new()] } else { paths };
            for v in &verbs {
                for p in &paths {
                    route_methods.push((v.clone(), p.clone()));
                }
            }
        }
    }
    if let Some(verb) = anns.iter().find_map(|(n, _)| JAXRS_METHODS.iter().find(|m| *m == n)) {
        let sub = anns
            .iter()
            .find(|(n, _)| n == "Path")
            .and_then(|(_, a)| annotation_values(*a, &["value"], src).into_iter().find_map(|v| ctx.string_value(v, class)))
            .unwrap_or_default();
        route_methods.push((verb.to_string(), sub));
    }
    if !route_methods.is_empty() {
        let mut evidence = Vec::new();
        if let Some(t) = &return_type {
            evidence.push((t.clone(), format!("{short}() returns {}", t.rsplit('.').next().unwrap_or(t))));
        }
        for (p, t) in &params {
            if let Some(t) = t {
                if annotations(*p, src).iter().any(|(n, _)| n == "RequestBody") {
                    evidence.push((t.clone(), format!("@RequestBody {}", t.rsplit('.').next().unwrap_or(t))));
                }
            }
        }
        payloads.entry(own.to_string()).or_default().extend(evidence);
        for (verb, p) in route_methods {
            contracts.routes.push((verb, join_paths(&tc.base_path, &p), own.to_string(), !tc.feign));
        }
    }
    for (name, a) in &anns {
        let Some((_, keys)) = LISTENERS.iter().find(|(n, _)| n == name) else { continue };
        let topics: Vec<String> = annotation_values(*a, keys, src).into_iter().filter_map(|v| ctx.string_value(v, class)).collect();
        let payload = params
            .iter()
            .find(|(p, t)| t.is_some() && annotations(*p, src).iter().any(|(n, _)| n == "Payload"))
            .or_else(|| params.iter().find(|(_, t)| t.is_some()))
            .and_then(|(_, t)| t.clone());
        for topic in topics {
            let t = em.contract(NodeKind::Topic, &topic_key(&topic));
            em.edge(mid, t, EdgeKind::Subscribes);
            if let Some(ty) = &payload {
                let tid = em.id(NodeKind::Type, ty);
                em.edge_c(t, tid, EdgeKind::Payload, Confidence::Contract, Some(format!("@{name} {short}({})", ty.rsplit('.').next().unwrap_or(ty))));
            }
        }
    }

    let Some(body) = field(m, "body") else {
        // Abstract / interface method: types in the signature only.
        for t in descendants_of_kind(m, "type_identifier") {
            if let Some(q) = ctx.resolve_type(ctx.t(t)) {
                let id = em.id(NodeKind::Type, &q);
                em.edge(mid, id, EdgeKind::UsesType);
            }
        }
        return;
    };

    // Local declarations first (they shadow fields everywhere in the body).
    for d in descendants_of_kind(body, "variable_declarator") {
        if let Some(n) = field(d, "name") {
            shadow.insert(ctx.t(n).to_string());
        }
    }
    for kind in ["inferred_parameters", "catch_formal_parameter", "enhanced_for_statement", "lambda_expression"] {
        for n in descendants_of_kind(body, kind) {
            let ids: Vec<Node> = match kind {
                "lambda_expression" => field(n, "parameters").filter(|p| p.kind() == "identifier").into_iter().collect(),
                "enhanced_for_statement" => field(n, "name").into_iter().collect(),
                "catch_formal_parameter" => field(n, "name").into_iter().collect(),
                _ => named_children(n).into_iter().filter(|c| c.kind() == "identifier").collect(),
            };
            for i in ids {
                shadow.insert(ctx.t(i).to_string());
            }
        }
    }

    let mut nodes = Vec::new();
    walk(m, &mut |n| {
        if n.id() != m.id() && (TYPE_DECLS.contains(&n.kind()) || n.kind() == "modifiers") {
            return false;
        }
        nodes.push(n);
        true
    });

    let reference_field = |em: &mut Emit, fq: &str| {
        let id = em.id(NodeKind::Field, fq);
        em.edge(mid, id, EdgeKind::References);
    };
    let call = |em: &mut Emit, q: &str| {
        if q != own && syms.is_callable(q) {
            let id = em.id(NodeKind::Method, q);
            em.edge(mid, id, EdgeKind::Calls);
            true
        } else {
            false
        }
    };

    // Static type of an expression, as far as it is known.
    fn expr_type(ctx: &Ctx, env: &HashMap<String, String>, tc: &TypeCtx, shadow: &HashSet<String>, n: Node) -> Option<String> {
        let syms = ctx.syms?;
        match n.kind() {
            "identifier" => {
                let name = ctx.t(n);
                env.get(name).cloned().or_else(|| if shadow.contains(name) { None } else { tc.field_types.get(name).cloned() })
            }
            "this" => Some(tc.qn.clone()),
            "parenthesized_expression" => named_children(n).into_iter().next().and_then(|c| expr_type(ctx, env, tc, shadow, c)),
            "cast_expression" | "object_creation_expression" => field(n, "type").and_then(|t| ctx.type_of(t)),
            "field_access" => {
                let obj = field(n, "object")?;
                let f = field(n, "field")?;
                if obj.kind() == "this" {
                    return tc.field_types.get(ctx.t(f)).cloned();
                }
                None
            }
            "method_invocation" => {
                let name = ctx.t(field(n, "name")?);
                let owner = match field(n, "object") {
                    Some(o) => expr_type(ctx, env, tc, shadow, o).or_else(|| if o.kind() == "identifier" { ctx.resolve_type(ctx.t(o)) } else { None })?,
                    None => tc.qn.clone(),
                };
                syms.returns(&format!("{owner}.{name}")).filter(|r| syms.is_type(r)).map(str::to_string)
            }
            _ => None,
        }
    }

    for n in &nodes {
        let n = *n;
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" => {
                if n.parent().is_some_and(|p| p.kind() == "scoped_type_identifier") {
                    continue;
                }
                if let Some(q) = ctx.resolve_type(ctx.t(n)) {
                    if q != class {
                        let id = em.id(NodeKind::Type, &q);
                        em.edge(mid, id, EdgeKind::UsesType);
                    }
                }
            }
            "local_variable_declaration" => {
                let declared = field(n, "type").and_then(|t| ctx.type_of(t));
                let proto_msg = field(n, "type").filter(|_| declared.is_none()).and_then(|t| proto_msg_of(ctx, t));
                let stub = field(n, "type").and_then(|t| stub_service(ctx.t(t)));
                let mut c = n.walk();
                for d in n.children_by_field_name("declarator", &mut c) {
                    let Some(name) = field(d, "name") else { continue };
                    if let Some(msg) = &proto_msg {
                        proto_env.insert(ctx.t(name).to_string(), msg.clone());
                    }
                    if let Some(svc) = &stub {
                        stubs.insert(ctx.t(name).to_string(), svc.clone());
                    }
                    let t = declared.clone().or_else(|| field(d, "value").and_then(|v| expr_type(ctx, &env, tc, &shadow, v)));
                    if let Some(t) = t {
                        env.insert(ctx.t(name).to_string(), t);
                    }
                }
            }
            "object_creation_expression" => {
                if let Some(t) = field(n, "type").and_then(|t| ctx.type_of(t)) {
                    call(em, &format!("{t}.{}", t.rsplit('.').next().unwrap_or(&t)));
                }
            }
            "method_invocation" => {
                let Some(name_node) = field(n, "name") else { continue };
                let name = ctx.t(name_node);
                let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
                match field(n, "object") {
                    None => {
                        call(em, &format!("{class}.{name}"));
                    }
                    Some(obj) if obj.kind() == "identifier" && proto_env.contains_key(ctx.t(obj)) => {
                        if let Some(fq) = accessor_field(syms, &proto_env[ctx.t(obj)], name) {
                            let id = proto::proto_id(NodeKind::Field, fq);
                            em.edge(mid, id, EdgeKind::References);
                        }
                    }
                    Some(obj) => {
                        // gRPC stub call: stub.getAds(request), also through the stub's
                        // copy-with methods: stub.withDeadlineAfter(…).getAds(request)
                        let mut obj = obj;
                        while obj.kind() == "method_invocation" && field(obj, "name").is_some_and(|n| STUB_OPTIONS.contains(&ctx.t(n))) {
                            match field(obj, "object") {
                                Some(o) => obj = o,
                                None => break,
                            }
                        }
                        let stub_name = match obj.kind() {
                            "identifier" => Some(ctx.t(obj)),
                            "field_access" if field(obj, "object").is_some_and(|o| o.kind() == "this") => field(obj, "field").map(|f| ctx.t(f)),
                            _ => None,
                        };
                        let svc = stub_name.and_then(|s| stubs.get(s).or_else(|| if shadow.contains(s) { None } else { tc.stubs.get(s) }));
                        if let Some(rpc) = svc.and_then(|svc| proto::lookup(syms, &proto::grpc_by_service(svc, name))) {
                            let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                            em.edge(mid, ep, EdgeKind::Requests);
                        }
                        // A field of this type used as the receiver.
                        let own_field = match obj.kind() {
                            "identifier" if !shadow.contains(ctx.t(obj)) && tc.field_names.contains(ctx.t(obj)) => Some(ctx.t(obj)),
                            "field_access" if field(obj, "object").is_some_and(|o| o.kind() == "this") => field(obj, "field").map(|f| ctx.t(f)),
                            _ => None,
                        };
                        if let Some(f) = own_field {
                            reference_field(em, &format!("{class}.{f}"));
                        }
                        let owner = expr_type(ctx, &env, tc, &shadow, obj).or_else(|| {
                            if obj.kind() == "identifier" && !shadow.contains(ctx.t(obj)) {
                                ctx.resolve_type(ctx.t(obj))
                            } else {
                                None
                            }
                        });
                        if let Some(t) = owner {
                            if !call(em, &format!("{t}.{name}")) {
                                // Record accessor `x.total()` or bean getter `x.getTotal()`.
                                let prop = name
                                    .strip_prefix("get")
                                    .or_else(|| name.strip_prefix("is"))
                                    .filter(|p| p.starts_with(|c: char| c.is_ascii_uppercase()))
                                    .map(|p| format!("{}{}", p[..1].to_ascii_lowercase(), &p[1..]));
                                let fq = (args.is_empty()).then(|| syms.field(&t, name).or_else(|| prop.as_deref().and_then(|p| syms.field(&t, p)))).flatten();
                                if let Some(fq) = fq {
                                    reference_field(em, fq);
                                }
                            }
                        }
                    }
                }
                // Messaging: kafkaTemplate.send(topic, payload), rabbit.convertAndSend(…).
                if (is_publish(name) || name == "convertAndSend") && !args.is_empty() {
                    if let Some(topic) = ctx.string_value(args[0], class) {
                        let t = em.contract(NodeKind::Topic, &topic_key(&topic));
                        em.edge(mid, t, EdgeKind::Publishes);
                        if let Some(ty) = args.last().filter(|_| args.len() >= 2).and_then(|a| expr_type(ctx, &env, tc, &shadow, *a)) {
                            let tid = em.id(NodeKind::Type, &ty);
                            em.edge_c(
                                t,
                                tid,
                                EdgeKind::Payload,
                                Confidence::Contract,
                                Some(format!("{name}({topic}, {})", ty.rsplit('.').next().unwrap_or(&ty))),
                            );
                        }
                    }
                }
                // HTTP clients.
                let request = if let Some((_, verb)) = REST_TEMPLATE.iter().find(|(m, _)| *m == name) {
                    args.first().and_then(|a| ctx.url_value(*a, class)).map(|u| (verb.to_string(), u, n))
                } else if name == "exchange" && args.len() >= 2 {
                    let verb = JAXRS_METHODS.iter().find(|m| ctx.t(args[1]).ends_with(*m)).map(|m| m.to_string());
                    verb.zip(ctx.url_value(args[0], class)).map(|(v, u)| (v, u, n))
                } else if name == "uri" {
                    // Fluent: client.get().uri(url) / client.method(HttpMethod.X).uri(url)
                    let mut verb = None;
                    let mut cur = field(n, "object");
                    while let Some(c) = cur.filter(|c| c.kind() == "method_invocation") {
                        let cn = field(c, "name").map(|x| ctx.t(x)).unwrap_or("");
                        if let Some((_, v)) = FLUENT_VERBS.iter().find(|(m, _)| *m == cn) {
                            verb = Some(v.to_string());
                            break;
                        }
                        if cn == "method" {
                            let a = field(c, "arguments").map(named_children).unwrap_or_default();
                            verb = a.first().and_then(|a| JAXRS_METHODS.iter().find(|m| ctx.t(*a).ends_with(*m))).map(|m| m.to_string());
                            break;
                        }
                        cur = field(c, "object");
                    }
                    // The whole chain (…uri(…).retrieve().body(T.class)).
                    let mut top = n;
                    while let Some(p) = top.parent().filter(|p| p.kind() == "method_invocation" && field(*p, "object").is_some_and(|o| o.id() == top.id())) {
                        top = p;
                    }
                    verb.zip(args.first().and_then(|a| ctx.url_value(*a, class))).map(|(v, u)| (v, u, top))
                } else {
                    None
                };
                if let Some((verb, url, scope)) = request {
                    let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&verb, &url));
                    em.edge(mid, ep, EdgeKind::Requests);
                    for cl in descendants_of_kind(scope, "class_literal") {
                        if let Some(t) = named_children(cl).into_iter().next().and_then(|t| ctx.type_of(t)) {
                            let tid = em.id(NodeKind::Type, &t);
                            em.edge_c(
                                ep,
                                tid,
                                EdgeKind::Payload,
                                Confidence::Contract,
                                Some(format!("{name}(\"{url}\") … {}.class", t.rsplit('.').next().unwrap_or(&t))),
                            );
                        }
                    }
                }
            }
            "field_access" => {
                let (Some(obj), Some(f)) = (field(n, "object"), field(n, "field")) else { continue };
                if obj.kind() == "this" {
                    if tc.field_names.contains(ctx.t(f)) {
                        reference_field(em, &format!("{class}.{}", ctx.t(f)));
                    }
                } else if let Some(t) = expr_type(ctx, &env, tc, &shadow, obj) {
                    if let Some(fq) = syms.field(&t, ctx.t(f)) {
                        reference_field(em, fq);
                    }
                }
            }
            "identifier" => {
                let name = ctx.t(n);
                if shadow.contains(name) || !tc.field_names.contains(name) {
                    continue;
                }
                let declaration = is_name_of(n, "variable_declarator", "name")
                    || is_name_of(n, "method_invocation", "name")
                    || is_name_of(n, "method_invocation", "object") // handled above
                    || is_name_of(n, "field_access", "field")
                    || is_name_of(n, "element_value_pair", "key")
                    || is_name_of(n, "formal_parameter", "name");
                if !declaration {
                    reference_field(em, &format!("{class}.{name}"));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(snake("totalCents"), "total_cents");
        assert_eq!(snake("id"), "id");
        assert_eq!(join_paths("/api/invoices", "/{id}"), "/api/invoices/{id}");
        assert_eq!(join_paths("", "orders"), "/orders");
        assert_eq!(join_paths("/api/", ""), "/api");
    }
}
