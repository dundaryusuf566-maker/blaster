//! Protocol Buffers / gRPC contracts (`.proto`), parsed without a grammar.
//!
//! A `.proto` file is the contract itself, so its nodes belong to the
//! pseudo-service [`PROTO_SERVICE`] whatever directory it lives in:
//!
//! * `message M` → `Type pkg.M` (nested: `pkg.Outer.Inner`), fields →
//!   `Field pkg.M.field` with the proto field name as wire name, `USES_TYPE`
//!   to message / enum field types; `enum E` → `Type pkg.E`;
//! * `rpc Method(Req) returns (Resp)` in `service S` → contract
//!   `GRPC /pkg.S/Method` with `PAYLOAD` to both messages;
//! * every message is also a contract `PROTO /pkg.M` with `PAYLOAD` to the
//!   message. Generated code (Go `*.pb.go`, ts-proto) attaches its own types
//!   to the same contract, and the linker bridges the fields; proto names
//!   and generated names (`user_id` ↔ `userId`) are a deterministic mapping,
//!   so those bridges are contract-strength, not heuristic.
//!
//! The declare pass publishes lookup keys (see [`grpc_by_method`],
//! [`grpc_by_service`], [`proto_message`]) that the language extractors use
//! to recognise servers, clients and generated types. Proto declarations are
//! visible to every service.

use crate::emit::Emit;
use crate::symbols::{Decls, Sym, SymKind, SymbolTable};
use blaster_core::contract::fold_name;
use blaster_core::model::{Confidence, EdgeKind, Lang, NodeId, NodeKind};
use blaster_core::store::FileFragment;
use std::collections::BTreeMap;

/// Service name of every proto node.
pub const PROTO_SERVICE: &str = "proto";

/// `GRPC /pkg.Service/Method`
pub fn grpc_key(full: &str) -> String {
    format!("GRPC /{full}")
}

/// `PROTO /pkg.Message`
pub fn proto_key(msg: &str) -> String {
    format!("PROTO /{msg}")
}

/// Lookup key: rpc by method name and request message simple name (Go servers
/// and clients see both). Value: `pkg.Service/Method`.
pub fn grpc_by_method(method: &str, request_simple: &str) -> String {
    format!("@grpc.m.{}.{}", fold_name(method), fold_name(request_simple))
}

/// Lookup key: rpc by service and method name (`CartServiceClient.getCart`,
/// `AdServiceImplBase.getAds`, `RecommendationServiceServicer`).
pub fn grpc_by_service(service_simple: &str, method: &str) -> String {
    format!("@grpc.s.{}.{}", fold_name(service_simple), fold_name(method))
}

/// Key present when a proto declares a service of this simple name.
pub fn grpc_service_key(service_simple: &str) -> String {
    format!("@grpc.svc.{service_simple}")
}

/// Lookup key: request message of `pkg.Service/Method`.
pub fn grpc_request(full: &str) -> String {
    format!("@grpc.req.{full}")
}

/// Lookup key: message by its generated simple name (`Outer_Inner` too).
pub fn proto_message(simple: &str) -> String {
    format!("@proto.msg.{}", fold_name(simple))
}

/// Id of a proto node, for references from other languages.
pub fn proto_id(kind: NodeKind, qn: &str) -> NodeId {
    NodeId::code(kind, Lang::Proto, PROTO_SERVICE, qn)
}

/// Resolve a lookup key published by the declare pass.
pub fn lookup<'a>(syms: &'a SymbolTable, key: &str) -> Option<&'a str> {
    syms.const_str(key)
}

/// Key under which a proto message is visible to other services. Messages
/// are not published under their plain name there: `shop.AdRequest` must not
/// be mistaken for a Java class `shop.AdRequest` in a package of that name.
pub fn foreign_type(msg: &str) -> String {
    format!("@proto.type.{msg}")
}

/// Proto declarations as seen from a code service (see [`foreign_type`]).
pub fn for_code_services(decls: &Decls) -> Decls {
    decls.iter().map(|(q, s)| if s.kind == SymKind::Type { (foreign_type(q), s.clone()) } else { (q.clone(), s.clone()) }).collect()
}

/// The proto field of message `msg` matching a generated accessor name
/// (`contextKeys`, `context_keys`, `ContextKeys`), by folded name.
pub fn field_of<'a>(syms: &'a SymbolTable, msg: &str, name: &str) -> Option<&'a str> {
    let want = fold_name(name);
    syms.get(&foreign_type(msg)).or_else(|| syms.get(msg))?.fields.iter().find(|(f, _)| fold_name(f) == want).map(|(_, q)| q.as_str())
}

// ---------------------------------------------------------------- parsing

#[derive(Debug, Clone, PartialEq)]
struct Tok {
    s: String,
    line: u32,
}

fn tokenize(src: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let b: Vec<char> = src.chars().collect();
    let (mut i, mut line) = (0usize, 1u32);
    while i < b.len() {
        let c = b[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && b.get(i + 1) == Some(&'*') {
            i += 2;
            while i < b.len() && !(b[i] == '*' && b.get(i + 1) == Some(&'/')) {
                if b[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            i += 2;
        } else if c == '"' || c == '\'' {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != c {
                if b[i] == '\\' {
                    i += 1;
                }
                if i < b.len() && b[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            i += 1;
            out.push(Tok { s: b[start..i.min(b.len())].iter().collect(), line });
        } else if c.is_alphanumeric() || c == '_' || c == '.' {
            let start = i;
            while i < b.len() && (b[i].is_alphanumeric() || b[i] == '_' || b[i] == '.') {
                i += 1;
            }
            out.push(Tok { s: b[start..i].iter().collect(), line });
        } else {
            out.push(Tok { s: c.to_string(), line });
            i += 1;
        }
    }
    out
}

#[derive(Debug, Default)]
struct Msg {
    qn: String,
    start: u32,
    end: u32,
    is_enum: bool,
    /// (name, type as written, line)
    fields: Vec<(String, String, u32)>,
}

#[derive(Debug)]
struct Rpc {
    service: String,
    method: String,
    req: String,
    resp: String,
    line: u32,
}

#[derive(Debug, Default)]
struct ProtoFile {
    package: String,
    msgs: Vec<Msg>,
    rpcs: Vec<Rpc>,
}

struct P {
    t: Vec<Tok>,
    i: usize,
}

impl P {
    fn peek(&self) -> &str {
        self.t.get(self.i).map(|t| t.s.as_str()).unwrap_or("")
    }
    fn line(&self) -> u32 {
        self.t.get(self.i).or_else(|| self.t.last()).map(|t| t.line).unwrap_or(1)
    }
    fn next(&mut self) -> String {
        let s = self.peek().to_string();
        self.i += 1;
        s
    }
    fn done(&self) -> bool {
        self.i >= self.t.len()
    }
    /// Skip to after the next `;` at this nesting level, or over a `{…}` block.
    fn skip_statement(&mut self) {
        let mut depth = 0i32;
        while !self.done() {
            let s = self.next();
            match s.as_str() {
                "{" => depth += 1,
                "}" => {
                    depth -= 1;
                    if depth <= 0 {
                        return;
                    }
                }
                ";" if depth == 0 => return,
                _ => {}
            }
        }
    }
    fn skip_block(&mut self) {
        // positioned on "{"
        let mut depth = 0i32;
        while !self.done() {
            match self.next().as_str() {
                "{" => depth += 1,
                "}" => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse(src: &str) -> ProtoFile {
    let mut p = P { t: tokenize(src), i: 0 };
    let mut f = ProtoFile::default();
    while !p.done() {
        match p.peek() {
            "package" => {
                p.next();
                f.package = p.next();
                p.skip_statement();
            }
            "message" => {
                p.next();
                let prefix = f.package.clone();
                parse_message(&mut p, &prefix, &mut f.msgs);
            }
            "enum" => {
                p.next();
                let prefix = f.package.clone();
                parse_enum(&mut p, &prefix, &mut f.msgs);
            }
            "service" => {
                p.next();
                parse_service(&mut p, &f.package.clone(), &mut f.rpcs);
            }
            "{" => p.skip_block(),
            _ => p.skip_statement(),
        }
    }
    f
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

fn parse_enum(p: &mut P, prefix: &str, out: &mut Vec<Msg>) {
    let start = p.line();
    let name = p.next();
    let qn = join(prefix, &name);
    if p.peek() == "{" {
        p.skip_block();
    }
    let end = p.t.get(p.i.saturating_sub(1)).map(|t| t.line).unwrap_or(start);
    out.push(Msg { qn, start, end, is_enum: true, fields: vec![] });
}

fn parse_message(p: &mut P, prefix: &str, out: &mut Vec<Msg>) {
    let start = p.line();
    let name = p.next();
    let qn = join(prefix, &name);
    let mut msg = Msg { qn: qn.clone(), start, ..Default::default() };
    if p.peek() != "{" {
        return;
    }
    p.next();
    parse_body(p, &qn, &mut msg, out);
    msg.end = p.t.get(p.i.saturating_sub(1)).map(|t| t.line).unwrap_or(start);
    out.push(msg);
}

/// Message body up to and including its closing `}`.
fn parse_body(p: &mut P, qn: &str, msg: &mut Msg, out: &mut Vec<Msg>) {
    while !p.done() {
        match p.peek() {
            "}" => {
                p.next();
                return;
            }
            "message" => {
                p.next();
                parse_message(p, qn, out);
            }
            "enum" => {
                p.next();
                parse_enum(p, qn, out);
            }
            "oneof" => {
                p.next();
                p.next(); // name
                if p.peek() == "{" {
                    p.next();
                    parse_body(p, qn, msg, out);
                }
            }
            "option" | "reserved" | "extensions" | "extend" | ";" => p.skip_statement(),
            "map" => {
                let line = p.line();
                p.next();
                // map < K , V > name = n ;
                let mut ty = String::new();
                while !p.done() && p.peek() != ">" {
                    let s = p.next();
                    if s != "<" && s != "," {
                        ty = s;
                    }
                }
                p.next();
                let name = p.next();
                msg.fields.push((name, ty, line));
                p.skip_statement();
            }
            _ => {
                // [label] type name = number [opts] ;
                let line = p.line();
                let mut words = Vec::new();
                while !p.done() && !matches!(p.peek(), "=" | ";" | "}" | "{") {
                    words.push(p.next());
                }
                if p.peek() == "=" && words.len() >= 2 {
                    let name = words[words.len() - 1].clone();
                    let ty = words[words.len() - 2].clone();
                    msg.fields.push((name, ty, line));
                }
                if p.peek() == "}" {
                    continue;
                }
                p.skip_statement();
            }
        }
    }
}

fn parse_service(p: &mut P, pkg: &str, out: &mut Vec<Rpc>) {
    let name = p.next();
    if p.peek() != "{" {
        return;
    }
    p.next();
    while !p.done() {
        match p.peek() {
            "}" => {
                p.next();
                return;
            }
            "rpc" => {
                let line = p.line();
                p.next();
                let method = p.next();
                let mut types = Vec::new();
                // ( [stream] Req ) returns ( [stream] Resp )
                while !p.done() && types.len() < 2 && !matches!(p.peek(), ";" | "{" | "}") {
                    if p.next() == "(" {
                        let mut ty = String::new();
                        while !p.done() && p.peek() != ")" {
                            let s = p.next();
                            if s != "stream" {
                                ty = s;
                            }
                        }
                        p.next();
                        types.push(ty);
                    }
                }
                if types.len() == 2 {
                    out.push(Rpc { service: join(pkg, &name), method, req: types[0].clone(), resp: types[1].clone(), line });
                }
                if p.peek() == "{" {
                    p.skip_block();
                } else {
                    p.skip_statement();
                }
            }
            "{" => p.skip_block(),
            _ => p.skip_statement(),
        }
    }
}

/// Resolve a type reference as written inside `scope` (protobuf scoping:
/// innermost scope outwards, `.a.b.C` is absolute).
fn resolve(known: &BTreeMap<String, bool>, scope: &str, ty: &str) -> Option<String> {
    if let Some(abs) = ty.strip_prefix('.') {
        return known.contains_key(abs).then(|| abs.to_string());
    }
    let mut s = scope.to_string();
    loop {
        let cand = join(&s, ty);
        if known.contains_key(&cand) {
            return Some(cand);
        }
        if s.is_empty() {
            return known.contains_key(ty).then(|| ty.to_string());
        }
        s = s.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or_default();
    }
}

fn simple_generated_name(qn: &str, package: &str) -> String {
    // pkg.Outer.Inner -> Outer_Inner (Go and ts-proto naming)
    let rel = qn.strip_prefix(&format!("{package}.")).unwrap_or(qn);
    rel.replace('.', "_")
}

/// gRPC's own protocols (`grpc.health.v1`, `grpc.reflection.v1`, ...) are
/// implemented by every server and called by every load balancer: linking
/// them would connect every service to every other one.
pub fn infrastructure(package: &str) -> bool {
    package == "grpc" || package.starts_with("grpc.")
}

// ---------------------------------------------------------------- passes

pub fn declare(src: &str) -> Decls {
    let f = parse(src);
    let mut out = Vec::new();
    let known: BTreeMap<String, bool> = f.msgs.iter().map(|m| (m.qn.clone(), m.is_enum)).collect();
    for m in &f.msgs {
        let mut s = Sym::new(SymKind::Type);
        for (name, _, _) in &m.fields {
            s.fields.insert(name.clone(), format!("{}.{name}", m.qn));
        }
        out.push((m.qn.clone(), s));
        if !m.is_enum {
            let mut c = Sym::new(SymKind::Const);
            c.value = Some(m.qn.clone());
            out.push((proto_message(&simple_generated_name(&m.qn, &f.package)), c));
        }
    }
    for r in f.rpcs.iter().filter(|_| !infrastructure(&f.package)) {
        let full = format!("{}/{}", r.service, r.method);
        let svc_simple = r.service.rsplit('.').next().unwrap_or(&r.service);
        let req = resolve(&known, &f.package, &r.req).unwrap_or_else(|| r.req.trim_start_matches('.').to_string());
        let req_simple = req.rsplit('.').next().unwrap_or(&req).to_string();
        for key in [grpc_by_method(&r.method, &req_simple), grpc_by_service(svc_simple, &r.method), grpc_service_key(svc_simple)] {
            let mut c = Sym::new(SymKind::Const);
            c.value = Some(full.clone());
            out.push((key, c));
        }
        let mut c = Sym::new(SymKind::Const);
        c.value = Some(req);
        out.push((grpc_request(&full), c));
    }
    out
}

pub fn extract(file: &str, src: &str) -> FileFragment {
    let f = parse(src);
    let mut em = Emit::new(PROTO_SERVICE, Lang::Proto, file);
    let lines: Vec<&str> = src.lines().collect();
    let body = |a: u32, b: u32| -> String { lines.get(a as usize - 1..(b as usize).min(lines.len())).map(|l| l.join("\n")).unwrap_or_default() };
    let known: BTreeMap<String, bool> = f.msgs.iter().map(|m| (m.qn.clone(), m.is_enum)).collect();
    for m in &f.msgs {
        let tid = em.def(NodeKind::Type, &m.qn, m.start, m.end.max(m.start), &body(m.start, m.end.max(m.start)));
        if !m.is_enum {
            let c = em.contract(NodeKind::Endpoint, &proto_key(&m.qn));
            em.edge_c(c, tid, EdgeKind::Payload, Confidence::Exact, Some(format!("message {}", m.qn)));
        }
        for (name, ty, line) in &m.fields {
            let fid = em.field(tid, &format!("{}.{name}", m.qn), *line, Some(name), &body(*line, *line));
            if let Some(t) = resolve(&known, &m.qn, ty) {
                let tt = em.id(NodeKind::Type, &t);
                em.edge(fid, tt, EdgeKind::UsesType);
            }
        }
    }
    for r in f.rpcs.iter().filter(|_| !infrastructure(&f.package)) {
        let full = format!("{}/{}", r.service, r.method);
        let ep = em.contract(NodeKind::Endpoint, &grpc_key(&full));
        for (ty, role) in [(&r.req, "request"), (&r.resp, "response")] {
            if let Some(t) = resolve(&known, &r.service, ty) {
                let tt = em.id(NodeKind::Type, &t);
                em.edge_c(ep, tt, EdgeKind::Payload, Confidence::Exact, Some(format!("rpc {}({}) {role}, line {}", r.method, r.req, r.line)));
            }
        }
    }
    em.done()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r#"
syntax = "proto3";
// comment with message Fake { }
package shop.v1;

import "google/protobuf/timestamp.proto";
option go_package = "x/y";

service CartService {
  rpc AddItem(AddItemRequest) returns (Empty) {}
  rpc Watch(stream GetCartRequest) returns (stream Cart);
}

message CartItem {
  string product_id = 1;
  int32  quantity = 2 [deprecated = true];
}

message Cart {
  string user_id = 1;
  repeated CartItem items = 2;
  map<string, Money> totals = 3;
  oneof promo { string code = 4; Discount discount = 5; }
  message Discount { int64 cents = 1; }
  enum Status { OPEN = 0; CLOSED = 1; }
  Status status = 6;
  reserved 9, 10;
}
message AddItemRequest { string user_id = 1; CartItem item = 2; }
message GetCartRequest { string user_id = 1; }
message Empty {}
message Money { string currency_code = 1; int64 units = 2; }
"#;

    #[test]
    fn parses_messages_fields_nested_and_rpcs() {
        let f = parse(SRC);
        assert_eq!(f.package, "shop.v1");
        let names: Vec<&str> = f.msgs.iter().map(|m| m.qn.as_str()).collect();
        for n in ["shop.v1.CartItem", "shop.v1.Cart", "shop.v1.Cart.Discount", "shop.v1.Cart.Status", "shop.v1.Empty"] {
            assert!(names.contains(&n), "{n} in {names:?}");
        }
        assert!(!names.iter().any(|n| n.contains("Fake")), "comments are ignored");
        let cart = f.msgs.iter().find(|m| m.qn == "shop.v1.Cart").unwrap();
        let fields: Vec<&str> = cart.fields.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(fields, ["user_id", "items", "totals", "code", "discount", "status"]);
        assert_eq!(f.rpcs.len(), 2);
        assert_eq!((f.rpcs[1].req.as_str(), f.rpcs[1].resp.as_str()), ("GetCartRequest", "Cart"), "stream keyword skipped");
    }

    #[test]
    fn emits_contracts_and_lookup_keys() {
        let frag = extract("pb/shop.proto", SRC);
        let has = |q: &str| frag.nodes.iter().any(|n| n.qualified_name == q);
        assert!(has("GRPC /shop.v1.CartService/AddItem") && has("PROTO /shop.v1.Cart") && has("shop.v1.Cart.items"));
        let wire = frag.nodes.iter().find(|n| n.qualified_name == "shop.v1.Cart.user_id").unwrap().props.get("wire").cloned();
        assert_eq!(wire.as_deref(), Some("user_id"));
        // field -> nested type resolution
        let disc = proto_id(NodeKind::Type, "shop.v1.Cart.Discount");
        assert!(frag.edges.iter().any(|e| e.kind == EdgeKind::UsesType && e.dst == disc));
        let decls = declare(SRC);
        let get = |k: &str| decls.iter().find(|(q, _)| q == k).and_then(|(_, s)| s.value.clone());
        assert_eq!(get(&grpc_by_method("AddItem", "AddItemRequest")).as_deref(), Some("shop.v1.CartService/AddItem"));
        assert_eq!(get(&grpc_by_service("CartService", "addItem")).as_deref(), Some("shop.v1.CartService/AddItem"));
        assert_eq!(get(&proto_message("Cart_Discount")).as_deref(), Some("shop.v1.Cart.Discount"));
        assert_eq!(get(&grpc_request("shop.v1.CartService/Watch")).as_deref(), Some("shop.v1.GetCartRequest"));
    }

    #[test]
    fn survives_garbage() {
        for s in ["", "message", "message {", "service S { rpc", "message A { map<string", "}}}}", "\"unterminated"] {
            let _ = extract("x.proto", s);
            let _ = declare(s);
        }
    }
}
