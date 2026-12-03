//! Per-service symbol table built in the *declare* pass and consulted in the
//! *extract* pass. It is what lets one file resolve `store.Find` to the
//! `internal/store.Find` declared in another file, or `o.TotalCents` to a field.

use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymKind {
    Type,
    Function,
    Method,
    /// String constant (topic names, routes). `value` holds the string.
    Const,
    /// Rust module / Python package path.
    Module,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sym {
    pub kind: SymKind,
    /// field name -> field qualified name (types only)
    pub fields: BTreeMap<String, String>,
    /// field name -> the field's type, where the language needs it to resolve
    /// `x.field.method()` (Go)
    pub field_types: BTreeMap<String, String>,
    /// resolved return / value type (functions)
    pub returns: Option<String>,
    /// constant value
    pub value: Option<String>,
    /// Declared supertypes (types only): one entry per `extends` /
    /// `implements` clause, as candidate qualified names in resolution order.
    pub supers: Vec<Vec<String>>,
    /// Interface or abstract class: has no behaviour of its own to dispatch to.
    pub is_abstract: bool,
    /// Go interfaces: method names a type needs to satisfy it (structural).
    pub interface_methods: Vec<String>,
}

impl Sym {
    pub fn new(kind: SymKind) -> Sym {
        Sym {
            kind,
            fields: BTreeMap::new(),
            field_types: BTreeMap::new(),
            returns: None,
            value: None,
            supers: Vec::new(),
            is_abstract: false,
            interface_methods: Vec::new(),
        }
    }
}

/// A method that a call through a supertype can reach at run time.
#[derive(Debug, Clone, PartialEq)]
pub struct Dispatch {
    /// `Interface.method` (or the overridden base method)
    pub from: String,
    /// concrete methods of that name in subtypes of its owner
    pub implementations: usize,
    /// the owner is an interface / abstract class
    pub abstract_owner: bool,
}

pub type Decls = Vec<(String, Sym)>;

#[derive(Debug, Default, Clone)]
pub struct SymbolTable {
    syms: HashMap<String, Sym>,
    by_file: HashMap<String, Decls>,
    /// Derived by [`SymbolTable::finish`]: `Sub.method` -> methods it implements
    /// or overrides in its supertypes.
    dispatch: HashMap<String, Vec<Dispatch>>,
}

impl SymbolTable {
    /// Replace the declarations of one file. Returns `true` if anything
    /// changed (callers then re-extract the whole service).
    pub fn replace_file(&mut self, file: &str, decls: Decls) -> bool {
        if self.by_file.get(file) == Some(&decls) {
            return false;
        }
        if let Some(old) = self.by_file.remove(file) {
            for (qn, _) in old {
                self.syms.remove(&qn);
            }
        }
        for (qn, s) in &decls {
            self.syms.insert(qn.clone(), s.clone());
        }
        self.by_file.insert(file.to_string(), decls);
        true
    }

    pub fn get(&self, qn: &str) -> Option<&Sym> {
        self.syms.get(qn)
    }

    pub fn kind(&self, qn: &str) -> Option<SymKind> {
        self.get(qn).map(|s| s.kind)
    }

    pub fn is_type(&self, qn: &str) -> bool {
        self.kind(qn) == Some(SymKind::Type)
    }

    pub fn is_callable(&self, qn: &str) -> bool {
        matches!(self.kind(qn), Some(SymKind::Function | SymKind::Method))
    }

    pub fn is_module(&self, qn: &str) -> bool {
        self.kind(qn) == Some(SymKind::Module)
    }

    pub fn field(&self, type_qn: &str, name: &str) -> Option<&str> {
        self.get(type_qn).and_then(|s| s.fields.get(name)).map(String::as_str)
    }

    pub fn field_type(&self, type_qn: &str, name: &str) -> Option<&str> {
        self.get(type_qn).and_then(|s| s.field_types.get(name)).map(String::as_str)
    }

    pub fn returns(&self, fn_qn: &str) -> Option<&str> {
        self.get(fn_qn).and_then(|s| s.returns.as_deref())
    }

    pub fn const_str(&self, qn: &str) -> Option<&str> {
        self.get(qn).filter(|s| s.kind == SymKind::Const).and_then(|s| s.value.as_deref())
    }

    pub fn len(&self) -> usize {
        self.syms.len()
    }

    /// Methods in supertypes that `method_qn` implements or overrides
    /// (after [`SymbolTable::finish`]).
    pub fn dispatch_to(&self, method_qn: &str) -> &[Dispatch] {
        self.dispatch.get(method_qn).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Rebuild what is derived from all declarations together: the type
    /// hierarchy (declared `extends` / `implements`, and Go's structural
    /// interfaces) and, for each method, the supertype methods a call can
    /// dispatch from. Call after declarations change.
    pub fn finish(&mut self) {
        // owner type -> its method names
        let mut methods: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for (qn, s) in &self.syms {
            if s.kind == SymKind::Method {
                if let Some((owner, name)) = qn.rsplit_once('.') {
                    methods.entry(owner).or_default().insert(name);
                }
            }
        }
        // direct supertypes
        let mut parents: HashMap<&str, Vec<&str>> = HashMap::new();
        for (qn, s) in &self.syms {
            if s.kind != SymKind::Type {
                continue;
            }
            for alts in &s.supers {
                if let Some(p) = alts.iter().find(|a| self.is_type(a) && *a != qn) {
                    parents.entry(qn).or_default().push(p);
                }
            }
        }
        let interfaces: Vec<(&str, &Sym)> =
            self.syms.iter().filter(|(_, s)| s.kind == SymKind::Type && !s.interface_methods.is_empty()).map(|(q, s)| (q.as_str(), s)).collect();
        if !interfaces.is_empty() {
            for (t, ms) in &methods {
                if self.get(t).is_some_and(|s| s.kind == SymKind::Type && s.interface_methods.is_empty()) {
                    for (i, s) in &interfaces {
                        if s.interface_methods.iter().all(|m| ms.contains(m.as_str())) {
                            parents.entry(t).or_default().push(i);
                        }
                    }
                }
            }
        }
        // ancestors of every type with methods (cycle-safe)
        let ancestors = |t: &str| -> Vec<&str> {
            let mut out: Vec<&str> = Vec::new();
            let mut stack: Vec<&str> = parents.get(t).cloned().unwrap_or_default();
            while let Some(a) = stack.pop() {
                if a == t || out.contains(&a) {
                    continue;
                }
                out.push(a);
                stack.extend(parents.get(a).cloned().unwrap_or_default());
            }
            out
        };
        let mut pairs: Vec<(String, String)> = Vec::new(); // (sub method, super method)
        let mut count: HashMap<String, usize> = HashMap::new();
        for (t, ms) in &methods {
            let concrete = self.get(t).is_some_and(|s| s.kind == SymKind::Type && !s.is_abstract && s.interface_methods.is_empty());
            if !concrete {
                continue;
            }
            for a in ancestors(t) {
                let Some(ams) = methods.get(a) else { continue };
                for m in ms.iter().filter(|m| ams.contains(*m)) {
                    let from = format!("{a}.{m}");
                    *count.entry(from.clone()).or_default() += 1;
                    pairs.push((format!("{t}.{m}"), from));
                }
            }
        }
        let mut dispatch: HashMap<String, Vec<Dispatch>> = HashMap::new();
        for (sub, from) in pairs {
            let owner = from.rsplit_once('.').map(|(o, _)| o).unwrap_or("");
            let abstract_owner = self.get(owner).is_some_and(|s| s.is_abstract || !s.interface_methods.is_empty());
            let implementations = count[&from];
            dispatch.entry(sub).or_default().push(Dispatch { from, implementations, abstract_owner });
        }
        for v in dispatch.values_mut() {
            v.sort_by(|a, b| a.from.cmp(&b.from));
        }
        self.dispatch = dispatch;
    }

    pub fn is_empty(&self) -> bool {
        self.syms.is_empty()
    }
}

/// Common method names used to detect messaging and HTTP serving.
pub const PUBLISH_METHODS: &[&str] = &["send", "publish", "produce", "send_message", "sendmessage", "writemessages", "emit"];
pub const SUBSCRIBE_METHODS: &[&str] = &["subscribe", "consume"];

pub fn is_publish(m: &str) -> bool {
    PUBLISH_METHODS.contains(&m.to_ascii_lowercase().as_str())
}

pub fn is_subscribe(m: &str) -> bool {
    SUBSCRIBE_METHODS.contains(&m.to_ascii_lowercase().as_str())
}
