//! C# extractor (tree-sitter-c-sharp).
//!
//! * types: classes, records (with positional parameters), structs,
//!   interfaces, enums; fields and properties with their wire names
//!   (`[JsonPropertyName("x")]`, Newtonsoft `[JsonProperty("x")]`,
//!   `[JsonIgnore]` = not on the wire), base types for interface dispatch;
//! * calls resolved through parameter, local, field and property types,
//!   `this`, static `Type.Method()`, and `new T()`;
//! * serving: ASP.NET Core controllers (`[Route]` + `[HttpGet("{id}")]` …),
//!   minimal APIs (`app.MapGet("/p", …)`), gRPC services (`: X.XBase`);
//! * calling: `HttpClient` (`GetAsync`, `GetFromJsonAsync<T>`,
//!   `PostAsJsonAsync`, …) with interpolated URLs, gRPC clients (`XClient`);
//! * messaging: Confluent.Kafka `Subscribe(topic)` / `Produce[Async](topic, …)`,
//!   topic names from constants, including `Environment.GetEnvironmentVariable("X") ?? "orders"`;
//!   payloads from `Message.Parser.ParseFrom(…)` (protobuf) and
//!   `JsonSerializer.Deserialize<T>(…)`.
//!
//! Top-level statements (`Program.cs`) form one function, `<file>#Main`.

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

const TYPE_DECLS: &[&str] =
    &["class_declaration", "record_declaration", "record_struct_declaration", "struct_declaration", "interface_declaration", "enum_declaration"];

const HTTP_CLIENT_METHODS: &[(&str, &str)] = &[
    ("GetAsync", "GET"),
    ("GetStringAsync", "GET"),
    ("GetByteArrayAsync", "GET"),
    ("GetStreamAsync", "GET"),
    ("GetFromJsonAsync", "GET"),
    ("PostAsync", "POST"),
    ("PostAsJsonAsync", "POST"),
    ("PutAsync", "PUT"),
    ("PutAsJsonAsync", "PUT"),
    ("PatchAsync", "PATCH"),
    ("PatchAsJsonAsync", "PATCH"),
    ("DeleteAsync", "DELETE"),
    ("DeleteFromJsonAsync", "DELETE"),
];

const MINIMAL_API: &[(&str, &str)] = &[("MapGet", "GET"), ("MapPost", "POST"), ("MapPut", "PUT"), ("MapPatch", "PATCH"), ("MapDelete", "DELETE")];

const CONTROLLER_VERBS: &[(&str, &str)] = &[("HttpGet", "GET"), ("HttpPost", "POST"), ("HttpPut", "PUT"), ("HttpPatch", "PATCH"), ("HttpDelete", "DELETE")];

/// Built-in types that never resolve to a declared type.
const BUILTIN: &[&str] = &["string", "int", "long", "bool", "double", "float", "decimal", "object", "void", "var", "byte", "char", "dynamic"];

/// Wrappers whose type argument is what a value carries.
const WRAPPERS: &[&str] =
    &["Task", "ValueTask", "List", "IList", "IEnumerable", "IReadOnlyList", "ICollection", "IAsyncEnumerable", "ActionResult", "Nullable", "HashSet", "ISet"];

struct Ctx<'a> {
    src: &'a str,
    ns: String,
    usings: Vec<String>,
    aliases: HashMap<String, String>,
    /// types declared in this file: simple name -> qualified name
    local_types: HashMap<String, String>,
    syms: Option<&'a SymbolTable>,
}

impl<'a> Ctx<'a> {
    fn new(root: Node, src: &'a str, syms: Option<&'a SymbolTable>) -> Ctx<'a> {
        let mut c = Ctx { src, ns: String::new(), usings: Vec::new(), aliases: HashMap::new(), local_types: HashMap::new(), syms };
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            for ch in named_children(n) {
                match ch.kind() {
                    "using_directive" => {
                        let parts = named_children(ch);
                        match (parts.first(), parts.get(1)) {
                            // using Alias = A.B.C;
                            (Some(a), Some(t)) if a.kind() == "identifier" => {
                                c.aliases.insert(c.t(*a).to_string(), c.t(*t).to_string());
                            }
                            (Some(t), _) => c.usings.push(c.t(*t).to_string()),
                            _ => {}
                        }
                    }
                    "file_scoped_namespace_declaration" | "namespace_declaration" => {
                        if c.ns.is_empty() {
                            if let Some(n) = field(ch, "name") {
                                c.ns = c.t(n).to_string();
                            }
                        }
                        stack.push(ch);
                    }
                    "declaration_list" => stack.push(ch),
                    _ => {}
                }
            }
            if let Some(b) = field(n, "body") {
                if b.kind() == "declaration_list" && n.kind().contains("namespace") {
                    stack.push(b);
                }
            }
        }
        let mut local = HashMap::new();
        collect_types(&c, root, &mut |simple, qn, _| {
            local.entry(simple.to_string()).or_insert_with(|| qn.to_string());
        });
        c.local_types = local;
        c
    }

    fn t(&self, n: Node) -> &'a str {
        text(n, self.src)
    }

    fn known(&self, q: &str) -> bool {
        self.syms.is_some_and(|s| s.is_type(q))
    }

    /// Candidate qualified names for a type name, most likely first.
    fn type_candidates(&self, name: &str) -> Vec<String> {
        let name = name.trim().trim_start_matches("global::");
        let (head, rest) = match name.split_once('.') {
            Some((h, r)) => (h, Some(r)),
            None => (name, None),
        };
        let with_rest = |b: &str| rest.map(|r| format!("{b}.{r}")).unwrap_or_else(|| b.to_string());
        let mut out = Vec::new();
        if let Some(q) = self.local_types.get(head) {
            out.push(with_rest(q));
        }
        if let Some(q) = self.aliases.get(head) {
            out.push(with_rest(q));
        }
        // enclosing namespaces, innermost first
        let mut ns = self.ns.as_str();
        loop {
            if !ns.is_empty() {
                out.push(format!("{ns}.{name}"));
            }
            match ns.rsplit_once('.') {
                Some((p, _)) => ns = p,
                None => break,
            }
        }
        for u in &self.usings {
            out.push(format!("{u}.{name}"));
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
            Some(_) => c.into_iter().find(|q| self.known(q)),
        }
    }

    /// The declared type a type expression denotes (wrappers unwrapped).
    fn type_of(&self, n: Node) -> Option<String> {
        match n.kind() {
            "identifier" | "qualified_name" => self.resolve_type(self.t(n)),
            "nullable_type" | "array_type" | "ref_type" | "pointer_type" => {
                field(n, "type").or_else(|| named_children(n).into_iter().next()).and_then(|x| self.type_of(x))
            }
            "generic_name" => {
                let kids = named_children(n);
                let base = self.t(*kids.first()?);
                if WRAPPERS.contains(&base) {
                    let args = kids.iter().find(|k| k.kind() == "type_argument_list")?;
                    named_children(*args).into_iter().find_map(|a| self.type_of(a))
                } else {
                    self.resolve_type(base)
                }
            }
            _ => None,
        }
    }

    /// Proto message a type name denotes when no C# type of that name exists
    /// (code generated by Grpc.Tools at build time is not in the repository).
    fn proto_msg(&self, name: &str) -> Option<String> {
        let simple = name.rsplit('.').next().unwrap_or(name);
        proto::lookup(self.syms?, &proto::proto_message(simple)).map(str::to_string)
    }

    fn string_value(&self, n: Node) -> Option<String> {
        match n.kind() {
            "string_literal" | "verbatim_string_literal" | "raw_string_literal" => {
                Some(named_children(n).into_iter().filter(|c| c.kind() == "string_literal_content").map(|c| self.t(c)).collect::<String>())
                    .or_else(|| Some(unquote(self.t(n).trim_start_matches('@')).to_string()))
            }
            "identifier" | "member_access_expression" => {
                let s = self.syms?;
                self.const_candidates(self.t(n)).into_iter().find_map(|q| s.const_str(&q).map(str::to_string))
            }
            // Environment.GetEnvironmentVariable("X") ?? "default"
            "binary_expression" if field(n, "operator").map(|o| self.t(o)) == Some("??") || self.t(n).contains("??") => {
                field(n, "right").and_then(|r| self.string_value(r))
            }
            "parenthesized_expression" => named_children(n).into_iter().next().and_then(|x| self.string_value(x)),
            _ => None,
        }
    }

    fn const_candidates(&self, name: &str) -> Vec<String> {
        match name.rsplit_once('.') {
            Some((ty, c)) => self.type_candidates(ty).into_iter().map(|t| format!("{t}.{c}")).collect(),
            None => vec![name.to_string()],
        }
    }

    /// URL path of an expression: literal, constant, `$"{base}/p/{id}"` or `+`.
    fn url_value(&self, n: Node, cls: &str) -> Option<String> {
        let mut pieces: Vec<Option<String>> = Vec::new();
        self.url_pieces(n, cls, &mut pieces);
        url_from_pieces(pieces)
    }

    fn url_pieces(&self, n: Node, cls: &str, out: &mut Vec<Option<String>>) {
        match n.kind() {
            "interpolated_string_expression" => {
                for c in named_children(n) {
                    match c.kind() {
                        "string_content" => out.push(Some(self.t(c).to_string())),
                        "interpolation" => {
                            let inner = named_children(c).into_iter().find(|x| !x.kind().starts_with("interpolation_"));
                            out.push(inner.and_then(|x| self.string_value_in(x, cls)));
                        }
                        _ => {}
                    }
                }
            }
            "binary_expression" if self.t(n).contains('+') && field(n, "left").is_some() => {
                self.url_pieces(field(n, "left").expect("left"), cls, out);
                if let Some(r) = field(n, "right") {
                    self.url_pieces(r, cls, out);
                }
            }
            _ => out.push(self.string_value_in(n, cls)),
        }
    }

    /// A string value, also looking at constants of the enclosing class.
    fn string_value_in(&self, n: Node, cls: &str) -> Option<String> {
        self.string_value(n).or_else(|| (n.kind() == "identifier").then(|| self.syms?.const_str(&format!("{cls}.{}", self.t(n))).map(str::to_string)).flatten())
    }
}

/// Join URL pieces: a leading unknown piece (base address) is dropped, later
/// unknown pieces become `{p}`, scheme and host are removed.
pub(crate) fn url_from_pieces(pieces: Vec<Option<String>>) -> Option<String> {
    if !pieces.iter().any(|p| p.as_deref().is_some_and(|s| !s.is_empty())) {
        return None;
    }
    let mut out = String::new();
    let mut seen = false;
    for p in pieces {
        match p {
            Some(s) => {
                seen |= !s.is_empty();
                out.push_str(&s);
            }
            None if !seen => {}
            None => out.push_str("{p}"),
        }
    }
    if let Some(i) = out.find("://") {
        let after = &out[i + 3..];
        out = after.find('/').map(|j| after[j..].to_string()).unwrap_or_else(|| "/".into());
    }
    if !out.starts_with('/') && !out.is_empty() && !out.contains("://") && seen && out.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        // relative URIs used with a configured BaseAddress: "api/orders"
        out.insert(0, '/');
    }
    out.starts_with('/').then_some(out)
}

fn collect_types<'t>(ctx: &Ctx, n: Node<'t>, f: &mut dyn FnMut(&str, &str, Node<'t>)) {
    fn rec<'t>(ctx: &Ctx, n: Node<'t>, prefix: &str, f: &mut dyn FnMut(&str, &str, Node<'t>)) {
        for d in named_children(n) {
            match d.kind() {
                k if TYPE_DECLS.contains(&k) => {
                    let Some(name) = field(d, "name") else { continue };
                    let name = text(name, ctx.src);
                    let qn = if prefix.is_empty() { name.to_string() } else { format!("{prefix}.{name}") };
                    f(name, &qn, d);
                    if let Some(b) = field(d, "body") {
                        rec(ctx, b, &qn, f);
                    }
                }
                "namespace_declaration" => {
                    let ns = field(d, "name").map(|x| text(x, ctx.src)).unwrap_or("");
                    let p = if prefix.is_empty() { ns.to_string() } else { format!("{prefix}.{ns}") };
                    if let Some(b) = field(d, "body") {
                        rec(ctx, b, &p, f);
                    }
                }
                "file_scoped_namespace_declaration" => {}
                "declaration_list" => rec(ctx, d, prefix, f),
                _ => {}
            }
        }
    }
    // A file-scoped namespace applies to the whole file.
    let file_ns = named_children(n)
        .into_iter()
        .find(|c| c.kind() == "file_scoped_namespace_declaration")
        .and_then(|c| field(c, "name"))
        .map(|x| text(x, ctx.src).to_string());
    rec(ctx, n, file_ns.as_deref().unwrap_or(""), f);
}

fn attributes<'t>(n: Node<'t>, src: &str) -> Vec<(String, Node<'t>)> {
    named_children(n)
        .into_iter()
        .filter(|c| c.kind() == "attribute_list")
        .flat_map(named_children)
        .filter(|a| a.kind() == "attribute")
        .filter_map(|a| {
            let name = text(field(a, "name")?, src);
            let simple = name.rsplit('.').next().unwrap_or(name).trim_end_matches("Attribute").to_string();
            Some((simple, a))
        })
        .collect()
}

fn attribute_string(a: Node, ctx: &Ctx) -> Option<String> {
    let args = named_children(a).into_iter().find(|c| c.kind() == "attribute_argument_list")?;
    named_children(args)
        .into_iter()
        .filter(|x| x.kind() == "attribute_argument")
        .find_map(|x| named_children(x).into_iter().last().and_then(|v| ctx.string_value(v)))
}

fn has_modifier(n: Node, src: &str, m: &str) -> bool {
    named_children(n).into_iter().any(|c| c.kind() == "modifier" && text(c, src) == m)
}

struct Member<'t> {
    name: String,
    node: Node<'t>,
    ty: Option<Node<'t>>,
    wire: Option<String>,
}

/// Fields, properties and positional record parameters of a type.
fn members<'t>(d: Node<'t>, ctx: &Ctx) -> Vec<Member<'t>> {
    let wire = |n: Node| -> Option<String> {
        let attrs = attributes(n, ctx.src);
        if attrs.iter().any(|(a, _)| a == "JsonIgnore") {
            return Some(String::new());
        }
        attrs.iter().find(|(a, _)| a == "JsonPropertyName" || a == "JsonProperty" || a == "DataMember").and_then(|(_, a)| attribute_string(*a, ctx))
    };
    let mut out = Vec::new();
    if let Some(ps) = named_children(d).into_iter().find(|c| c.kind() == "parameter_list") {
        for p in named_children(ps).into_iter().filter(|p| p.kind() == "parameter") {
            if let Some(n) = field(p, "name") {
                out.push(Member { name: ctx.t(n).to_string(), node: p, ty: field(p, "type"), wire: wire(p) });
            }
        }
    }
    let Some(body) = field(d, "body") else { return out };
    for m in named_children(body) {
        match m.kind() {
            "property_declaration" if !has_modifier(m, ctx.src, "static") => {
                if let Some(n) = field(m, "name") {
                    out.push(Member { name: ctx.t(n).to_string(), node: m, ty: field(m, "type"), wire: wire(m) });
                }
            }
            "field_declaration" if !has_modifier(m, ctx.src, "static") && !has_modifier(m, ctx.src, "const") => {
                let Some(vd) = named_children(m).into_iter().find(|c| c.kind() == "variable_declaration") else { continue };
                for v in named_children(vd).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    if let Some(n) = field(v, "name") {
                        out.push(Member { name: ctx.t(n).to_string(), node: m, ty: field(vd, "type"), wire: wire(m) });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// String constants of a type: `const string X = "…"`, `static readonly string X = … ?? "…"`.
fn constants<'t>(d: Node<'t>, ctx: &Ctx) -> Vec<(String, Node<'t>)> {
    let mut out = Vec::new();
    let Some(body) = field(d, "body") else { return out };
    for m in named_children(body).into_iter().filter(|m| m.kind() == "field_declaration") {
        if !(has_modifier(m, ctx.src, "const") || has_modifier(m, ctx.src, "static")) {
            continue;
        }
        let Some(vd) = named_children(m).into_iter().find(|c| c.kind() == "variable_declaration") else { continue };
        for v in named_children(vd).into_iter().filter(|c| c.kind() == "variable_declarator") {
            if let (Some(n), Some(val)) = (field(v, "name"), named_children(v).into_iter().last()) {
                if val.id() != field(v, "name").map(|x| x.id()).unwrap_or(0) {
                    out.push((ctx.t(n).to_string(), val));
                }
            }
        }
    }
    out
}

fn base_types<'t>(d: Node<'t>) -> Vec<Node<'t>> {
    named_children(d)
        .into_iter()
        .filter(|c| c.kind() == "base_list")
        .flat_map(named_children)
        .filter(|b| matches!(b.kind(), "identifier" | "qualified_name" | "generic_name"))
        .collect()
}

/// `Oteldemo.CartService.CartServiceBase` -> `CartService`
fn grpc_base(name: &str) -> Option<String> {
    let last = name.rsplit('.').next()?;
    last.strip_suffix("Base").filter(|s| !s.is_empty()).map(str::to_string)
}

/// `Oteldemo.CartService.CartServiceClient` -> `CartService`
fn grpc_client(name: &str) -> Option<String> {
    let last = name.rsplit('.').next()?;
    last.strip_suffix("Client").filter(|s| !s.is_empty() && s.ends_with("Service")).map(str::to_string)
}

fn file_main(file: &str) -> String {
    format!("{}#Main", strip_ext(file))
}

// ---------------------------------------------------------------- pass 1

pub fn declare(_svc: &Service, file: &str, root: Node, src: &str) -> Decls {
    let ctx = Ctx::new(root, src, None);
    let mut out = Vec::new();
    collect_types(&ctx, root, &mut |_, qn, d| {
        let mut sym = Sym::new(SymKind::Type);
        for m in members(d, &ctx) {
            sym.fields.insert(m.name.clone(), format!("{qn}.{}", m.name));
            if let Some(t) = m.ty.and_then(|t| ctx.type_of(t)) {
                sym.field_types.insert(m.name.clone(), t);
            }
        }
        sym.is_abstract = d.kind() == "interface_declaration" || has_modifier(d, src, "abstract");
        for b in base_types(d) {
            let name = if b.kind() == "generic_name" { named_children(b).first().map(|x| ctx.t(*x)).unwrap_or("") } else { ctx.t(b) };
            sym.supers.push(ctx.type_candidates(name));
        }
        out.push((qn.to_string(), sym));
        if let Some(body) = field(d, "body") {
            for m in named_children(body) {
                match m.kind() {
                    "method_declaration" => {
                        let Some(n) = field(m, "name") else { continue };
                        let mut s = Sym::new(SymKind::Method);
                        s.returns = field(m, "returns").and_then(|t| ctx.type_of(t));
                        out.push((format!("{qn}.{}", ctx.t(n)), s));
                    }
                    "constructor_declaration" => {
                        let mut s = Sym::new(SymKind::Method);
                        s.returns = Some(qn.to_string());
                        out.push((format!("{qn}.{}", qn.rsplit('.').next().unwrap_or(qn)), s));
                    }
                    _ => {}
                }
            }
        }
        for (c, v) in constants(d, &ctx) {
            if let Some(val) = ctx.string_value(v) {
                let mut s = Sym::new(SymKind::Const);
                s.value = Some(val);
                out.push((format!("{qn}.{c}"), s));
            }
        }
    });
    if named_children(root).iter().any(|c| c.kind() == "global_statement") {
        out.push((file_main(file), Sym::new(SymKind::Function)));
    }
    out
}

// ---------------------------------------------------------------- pass 2

struct TypeInfo {
    qn: String,
    /// member name -> declared type
    members: HashMap<String, String>,
    grpc_service: Option<String>,
    /// member name -> gRPC service of a client
    clients: HashMap<String, String>,
    route_base: String,
}

pub fn extract(svc: &Service, syms: &SymbolTable, file: &str, root: Node, src: &str) -> FileFragment {
    let ctx = Ctx::new(root, src, Some(syms));
    let mut em = Emit::new(&svc.name, Lang::CSharp, file);
    let mut decls = Vec::new();
    collect_types(&ctx, root, &mut |_, qn, d| decls.push((qn.to_string(), d)));

    for (qn, d) in decls {
        let tid = em.def(NodeKind::Type, &qn, line(d), end_line(d), ctx.t(d));
        let simple = qn.rsplit('.').next().unwrap_or(&qn).to_string();
        let attrs = attributes(d, src);
        let route_base = attrs
            .iter()
            .find(|(a, _)| a == "Route")
            .and_then(|(_, a)| attribute_string(*a, &ctx))
            .map(|r| r.replace("[controller]", &simple.strip_suffix("Controller").unwrap_or(&simple).to_ascii_lowercase()))
            .unwrap_or_default();
        let grpc_service = base_types(d).into_iter().find_map(|b| grpc_base(ctx.t(b))).filter(|s| syms_has_service(syms, s));
        let mut info = TypeInfo { qn: qn.clone(), members: HashMap::new(), grpc_service, clients: HashMap::new(), route_base };
        for m in members(d, &ctx) {
            let fid = em.field(tid, &format!("{qn}.{}", m.name), line(m.node), m.wire.as_deref(), ctx.t(m.node));
            if let Some(t) = m.ty.and_then(|t| ctx.type_of(t)) {
                let tt = em.id(NodeKind::Type, &t);
                em.edge(fid, tt, EdgeKind::UsesType);
                info.members.insert(m.name.clone(), t);
            }
            if let Some(svc) = m.ty.and_then(|t| grpc_client(ctx.t(t))) {
                info.clients.insert(m.name.clone(), svc);
            }
        }
        let Some(body) = field(d, "body") else { continue };
        for m in named_children(body) {
            let (mq, kind) = match m.kind() {
                "method_declaration" => match field(m, "name") {
                    Some(n) => (format!("{qn}.{}", ctx.t(n)), NodeKind::Method),
                    None => continue,
                },
                "constructor_declaration" => (format!("{qn}.{simple}"), NodeKind::Method),
                _ => continue,
            };
            let mid = em.def(kind, &mq, line(m), end_line(m), ctx.t(m));
            em.dispatch(mid, syms.dispatch_to(&mq));
            let mname = mq.rsplit('.').next().unwrap_or("").to_string();
            // gRPC server method
            if let Some(svc_name) = &info.grpc_service {
                if let Some(rpc) = proto::lookup(syms, &proto::grpc_by_service(svc_name, &mname)) {
                    let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                    em.edge(mid, ep, EdgeKind::Exposes);
                }
            }
            // ASP.NET controller action
            for (a, an) in attributes(m, src) {
                if let Some((_, verb)) = CONTROLLER_VERBS.iter().find(|(n, _)| *n == a) {
                    let tmpl = attribute_string(an, &ctx).unwrap_or_default();
                    let path = join_route(&info.route_base, &tmpl);
                    let ep = em.contract(NodeKind::Endpoint, &endpoint_key(verb, &path));
                    em.edge(mid, ep, EdgeKind::Exposes);
                    for p in field(m, "parameters").map(named_children).unwrap_or_default() {
                        let body_param = attributes(p, src).iter().any(|(a, _)| a == "FromBody") || verb != &"GET";
                        if let Some(t) = field(p, "type").and_then(|t| ctx.type_of(t)).filter(|_| body_param) {
                            let tt = em.id(NodeKind::Type, &t);
                            em.edge_c(ep, tt, EdgeKind::Payload, Confidence::Contract, Some(format!("{mname}({t} …)")));
                        }
                    }
                    if let Some(t) = field(m, "returns").and_then(|t| ctx.type_of(t)) {
                        let tt = em.id(NodeKind::Type, &t);
                        em.edge_c(ep, tt, EdgeKind::Payload, Confidence::Contract, Some(format!("{mname} returns {t}")));
                    }
                }
            }
            analyze(&ctx, &mut em, m, mid, &mq, &info);
        }
    }
    // Top-level statements
    let globals: Vec<Node> = named_children(root).into_iter().filter(|c| c.kind() == "global_statement").collect();
    if let (Some(first), Some(last)) = (globals.first(), globals.last()) {
        let q = file_main(file);
        let fid = em.def(NodeKind::Function, &q, line(*first), end_line(*last), &globals.iter().map(|g| ctx.t(*g)).collect::<String>());
        let info =
            TypeInfo { qn: strip_ext(file).to_string(), members: HashMap::new(), grpc_service: None, clients: HashMap::new(), route_base: String::new() };
        for g in globals {
            analyze(&ctx, &mut em, g, fid, &q, &info);
        }
    }
    em.done()
}

fn syms_has_service(syms: &SymbolTable, svc: &str) -> bool {
    proto::lookup(syms, &proto::grpc_service_key(svc)).is_some()
}

fn join_route(base: &str, tmpl: &str) -> String {
    if tmpl.starts_with('/') || tmpl.starts_with("~/") {
        return tmpl.trim_start_matches('~').to_string();
    }
    let b = base.trim_matches('/');
    let t = tmpl.trim_matches('/');
    match (b.is_empty(), t.is_empty()) {
        (true, _) => format!("/{t}"),
        (false, true) => format!("/{b}"),
        (false, false) => format!("/{b}/{t}"),
    }
}

/// Walk a method (or top-level statement) body.
fn analyze(ctx: &Ctx, em: &mut Emit, m: Node, mid: NodeId, own: &str, ti: &TypeInfo) {
    let syms = ctx.syms.expect("extract pass");
    let mut env: HashMap<String, String> = HashMap::new();
    let mut proto_env: HashMap<String, String> = HashMap::new();
    let mut clients: HashMap<String, String> = HashMap::new();
    let mut shadow: BTreeSet<String> = BTreeSet::new();
    let mut topics_sub: Vec<String> = Vec::new();
    let mut topics_pub: Vec<String> = Vec::new();
    let mut decodes: Vec<(NodeId, String)> = Vec::new();
    let mut requests: Vec<(String, String)> = Vec::new();
    let mut req_payloads: Vec<(NodeId, String)> = Vec::new();

    let bind = |name: &str,
                ty: Option<Node>,
                value: Option<Node>,
                env: &mut HashMap<String, String>,
                proto_env: &mut HashMap<String, String>,
                clients: &mut HashMap<String, String>| {
        let declared = ty.filter(|t| t.kind() != "implicit_type");
        // var order = OrderResult.Parser.ParseFrom(bytes)
        if let Some(v) = value.filter(|v| v.kind() == "invocation_expression") {
            let f = ctx.t(field(v, "function").unwrap_or(v));
            if let Some(msg) = f.strip_suffix(".Parser.ParseFrom").and_then(|t| ctx.proto_msg(t)) {
                proto_env.insert(name.to_string(), msg);
                return;
            }
        }
        let tname = declared.map(|t| ctx.t(t).to_string()).or_else(|| {
            let v = value?;
            let v = if v.kind() == "await_expression" { named_children(v).into_iter().next()? } else { v };
            (v.kind() == "object_creation_expression").then(|| field(v, "type").map(|t| ctx.t(t).to_string())).flatten()
        });
        if let Some(tn) = tname {
            let tnode = declared.or_else(|| value.and_then(|v| field(v, "type")));
            if let Some(t) = tnode.and_then(|t| ctx.type_of(t)) {
                env.insert(name.to_string(), t);
            } else if let Some(msg) = ctx.proto_msg(tn.split('<').next().unwrap_or(&tn)) {
                proto_env.insert(name.to_string(), msg);
            }
            if let Some(svc) = grpc_client(&tn) {
                clients.insert(name.to_string(), svc);
            }
        }
    };

    if let Some(ps) = field(m, "parameters") {
        for p in named_children(ps).into_iter().filter(|p| p.kind() == "parameter") {
            if let Some(n) = field(p, "name") {
                shadow.insert(ctx.t(n).to_string());
                bind(ctx.t(n), field(p, "type"), None, &mut env, &mut proto_env, &mut clients);
            }
        }
    }
    let mut nodes = Vec::new();
    walk(m, &mut |n| {
        nodes.push(n);
        true
    });
    let use_type = |em: &mut Emit, t: &str| {
        let id = em.id(NodeKind::Type, t);
        em.edge(mid, id, EdgeKind::UsesType);
    };
    // receiver type of an expression
    let recv_type = |env: &HashMap<String, String>, e: Node| -> Option<String> {
        match e.kind() {
            "identifier" => {
                let n = ctx.t(e);
                env.get(n).cloned().or_else(|| ti.members.get(n).cloned()).or_else(|| syms.field_type(&ti.qn, n).map(str::to_string))
            }
            "this_expression" => Some(ti.qn.clone()),
            "member_access_expression" if field(e, "expression").is_some_and(|x| x.kind() == "this_expression") => {
                field(e, "name").and_then(|n| ti.members.get(ctx.t(n)).cloned())
            }
            _ => None,
        }
    };
    for n in nodes {
        match n.kind() {
            "variable_declaration" => {
                let ty = field(n, "type");
                for v in named_children(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    let Some(name) = field(v, "name") else { continue };
                    shadow.insert(ctx.t(name).to_string());
                    let value = named_children(v).into_iter().rev().find(|c| c.id() != name.id());
                    bind(ctx.t(name), ty, value, &mut env, &mut proto_env, &mut clients);
                }
                if let Some(t) = ty.and_then(|t| ctx.type_of(t)) {
                    use_type(em, &t);
                }
            }
            "object_creation_expression" => {
                if let Some(t) = field(n, "type").and_then(|t| ctx.type_of(t)) {
                    use_type(em, &t);
                    let ctor = format!("{t}.{}", t.rsplit('.').next().unwrap_or(&t));
                    if syms.is_callable(&ctor) && ctor != own {
                        let id = em.id(NodeKind::Method, &ctor);
                        em.edge(mid, id, EdgeKind::Calls);
                    }
                }
            }
            "invocation_expression" => {
                let Some(func) = field(n, "function") else { continue };
                let args: Vec<Node> = field(n, "arguments")
                    .map(|a| named_children(a).into_iter().filter_map(|x| named_children(x).into_iter().last()).collect())
                    .unwrap_or_default();
                let (recv, name_node) = match func.kind() {
                    "member_access_expression" => (field(func, "expression"), field(func, "name")),
                    "identifier" | "generic_name" => (None, Some(func)),
                    _ => (None, None),
                };
                let Some(name_node) = name_node else { continue };
                let (mname, type_args) = if name_node.kind() == "generic_name" {
                    let kids = named_children(name_node);
                    (kids.first().map(|x| ctx.t(*x)).unwrap_or(""), kids.iter().find(|k| k.kind() == "type_argument_list").copied())
                } else {
                    (ctx.t(name_node), None)
                };
                let type_arg = type_args.and_then(|ta| named_children(ta).into_iter().next());
                // resolve the call
                let owner = match recv {
                    None => Some(ti.qn.clone()),
                    Some(r) => {
                        recv_type(&env, r).or_else(|| (r.kind() == "identifier" && !shadow.contains(ctx.t(r))).then(|| ctx.resolve_type(ctx.t(r))).flatten())
                    }
                };
                if let Some(o) = &owner {
                    let q = format!("{o}.{mname}");
                    if syms.is_callable(&q) && q != own {
                        let id = em.id(NodeKind::Method, &q);
                        em.edge(mid, id, EdgeKind::Calls);
                    }
                }
                let recv_name = recv.map(|r| ctx.t(r)).unwrap_or("");
                let recv_simple = recv_name.rsplit('.').next().unwrap_or("").trim_start_matches('_').to_ascii_lowercase();
                // gRPC client
                let client_svc = recv.and_then(|r| match r.kind() {
                    "identifier" => clients.get(ctx.t(r)).or_else(|| ti.clients.get(ctx.t(r))).cloned(),
                    "member_access_expression" => field(r, "name").and_then(|x| ti.clients.get(ctx.t(x))).cloned(),
                    _ => None,
                });
                if let Some(svc) = client_svc {
                    let rpc_name = mname.strip_suffix("Async").unwrap_or(mname);
                    if let Some(rpc) = proto::lookup(syms, &proto::grpc_by_service(&svc, rpc_name)) {
                        let ep = em.contract(NodeKind::Endpoint, &proto::grpc_key(rpc));
                        em.edge(mid, ep, EdgeKind::Requests);
                    }
                }
                // HTTP client
                let is_http_client = owner.as_deref().is_some_and(|o| o.ends_with("HttpClient"))
                    || recv.is_some_and(|r| {
                        r.kind() == "identifier"
                            && !ti.members.contains_key(ctx.t(r))
                            && !env.contains_key(ctx.t(r))
                            && (recv_simple.contains("http") || recv_simple.contains("client"))
                    })
                    || recv_simple == "httpclient";
                if let Some((_, verb)) = HTTP_CLIENT_METHODS.iter().find(|(m, _)| *m == mname).filter(|_| is_http_client || recv_simple.contains("http")) {
                    if let Some(url) = args.first().and_then(|a| ctx.url_value(*a, &ti.qn)) {
                        requests.push((verb.to_string(), url));
                        if let Some(t) = type_arg.and_then(|t| ctx.type_of(t)) {
                            let tt = em.id(NodeKind::Type, &t);
                            req_payloads.push((tt, format!("{mname}<{t}>")));
                        }
                        if let Some(body) = args.get(1) {
                            if let Some(t) = recv_type(&env, *body) {
                                let tt = em.id(NodeKind::Type, &t);
                                req_payloads.push((tt, format!("{mname}(…, {t})")));
                            }
                        }
                    }
                }
                // minimal APIs: app.MapGet("/p", handler)
                if let Some((_, verb)) = MINIMAL_API.iter().find(|(m, _)| *m == mname) {
                    if let Some(path) = args.first().and_then(|a| ctx.string_value(*a)) {
                        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(verb, &path));
                        // a method group names the handler; a lambda is served by this function
                        let handler = args.get(1).filter(|h| matches!(h.kind(), "identifier" | "member_access_expression")).and_then(|h| {
                            let name = ctx.t(*h).rsplit('.').next().unwrap_or("");
                            let o = if h.kind() == "member_access_expression" {
                                field(*h, "expression").and_then(|x| ctx.resolve_type(ctx.t(x)))
                            } else {
                                Some(ti.qn.clone())
                            };
                            o.map(|o| format!("{o}.{name}")).filter(|q| syms.is_callable(q))
                        });
                        let hid = handler.map(|h| em.id(NodeKind::Method, &h)).unwrap_or(mid);
                        em.edge(hid, ep, EdgeKind::Exposes);
                    }
                }
                // messaging
                let lower = mname.to_ascii_lowercase();
                if lower == "subscribe" {
                    for a in args.iter().take(1) {
                        let items = if matches!(a.kind(), "array_creation_expression" | "implicit_array_creation_expression" | "collection_expression") {
                            descendants_of_kind(*a, "string_literal").into_iter().chain(descendants_of_kind(*a, "identifier")).collect()
                        } else {
                            vec![*a]
                        };
                        topics_sub.extend(items.into_iter().filter_map(|i| ctx.string_value_in(i, &ti.qn)));
                    }
                } else if lower == "produce" || lower == "produceasync" || is_publish(mname) {
                    if let Some(t) = args.first().and_then(|a| ctx.string_value_in(*a, &ti.qn)) {
                        topics_pub.push(t);
                    }
                }
                // payload decoding: OrderResult.Parser.ParseFrom(bytes), JsonSerializer.Deserialize<T>(…)
                if mname == "ParseFrom" {
                    if let Some(msg) = recv.and_then(|r| field(r, "expression")).and_then(|x| ctx.proto_msg(ctx.t(x))) {
                        decodes.push((proto::proto_id(NodeKind::Type, &msg), format!("{msg}.Parser.ParseFrom(…)")));
                    }
                }
                if mname == "Deserialize" || mname == "DeserializeAsync" {
                    if let Some(t) = type_arg.and_then(|t| ctx.type_of(t)) {
                        decodes.push((em.id(NodeKind::Type, &t), format!("JsonSerializer.{mname}<{t}>")));
                    }
                }
            }
            "member_access_expression" => {
                if n.parent().is_some_and(|p| p.kind() == "invocation_expression" && field(p, "function").is_some_and(|f| f.id() == n.id())) {
                    continue;
                }
                let (Some(e), Some(name)) = (field(n, "expression"), field(n, "name")) else { continue };
                let name = ctx.t(name);
                if e.kind() == "identifier" {
                    if let Some(msg) = proto_env.get(ctx.t(e)) {
                        if let Some(fq) = proto::field_of(syms, msg, name) {
                            em.edge(mid, proto::proto_id(NodeKind::Field, fq), EdgeKind::References);
                        }
                        continue;
                    }
                }
                if let Some(t) = recv_type(&env, e) {
                    if let Some(fq) = syms.field(&t, name) {
                        let id = em.id(NodeKind::Field, fq);
                        em.edge(mid, id, EdgeKind::References);
                    }
                }
            }
            "identifier" => {
                // own members used by bare name
                let name = ctx.t(n);
                if shadow.contains(name)
                    || n.parent()
                        .is_some_and(|p| matches!(p.kind(), "member_access_expression" | "variable_declarator" | "parameter" | "invocation_expression"))
                {
                    continue;
                }
                if let Some(fq) = syms.field(&ti.qn, name) {
                    let id = em.id(NodeKind::Field, fq);
                    em.edge(mid, id, EdgeKind::References);
                }
            }
            _ => {}
        }
    }
    for t in topics_sub {
        let c = em.contract(NodeKind::Topic, &topic_key(&t));
        em.edge(mid, c, EdgeKind::Subscribes);
        for (ty, ev) in &decodes {
            em.edge_c(c, *ty, EdgeKind::Payload, Confidence::Contract, Some(format!("{ev} in subscriber of {t}")));
        }
    }
    for t in topics_pub {
        let c = em.contract(NodeKind::Topic, &topic_key(&t));
        em.edge(mid, c, EdgeKind::Publishes);
    }
    let conf = if requests.len() == 1 { Confidence::Contract } else { Confidence::Heuristic };
    for (verb, path) in requests {
        let ep = em.contract(NodeKind::Endpoint, &endpoint_key(&verb, &path));
        em.edge(mid, ep, EdgeKind::Requests);
        for (t, ev) in &req_payloads {
            em.edge_c(ep, *t, EdgeKind::Payload, conf, Some(format!("{ev}, client of {verb} {path}")));
        }
    }
}
