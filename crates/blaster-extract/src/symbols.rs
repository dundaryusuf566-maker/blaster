//! Per-service symbol table built in the *declare* pass and consulted in the
//! *extract* pass. It is what lets one file resolve `store.Find` to the
//! `internal/store.Find` declared in another file, or `o.TotalCents` to a field.

use std::collections::{BTreeMap, HashMap};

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
    /// resolved return / value type (functions)
    pub returns: Option<String>,
    /// constant value
    pub value: Option<String>,
}

impl Sym {
    pub fn new(kind: SymKind) -> Sym {
        Sym { kind, fields: BTreeMap::new(), returns: None, value: None }
    }
}

pub type Decls = Vec<(String, Sym)>;

#[derive(Debug, Default, Clone)]
pub struct SymbolTable {
    syms: HashMap<String, Sym>,
    by_file: HashMap<String, Decls>,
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

    pub fn returns(&self, fn_qn: &str) -> Option<&str> {
        self.get(fn_qn).and_then(|s| s.returns.as_deref())
    }

    pub fn const_str(&self, qn: &str) -> Option<&str> {
        self.get(qn).filter(|s| s.kind == SymKind::Const).and_then(|s| s.value.as_deref())
    }

    pub fn len(&self) -> usize {
        self.syms.len()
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
