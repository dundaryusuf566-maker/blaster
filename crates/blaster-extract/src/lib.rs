//! # blaster-extract
//!
//! tree-sitter extractors (Go, TypeScript/TSX/JavaScript, Python, Rust, Java,
//! Kotlin, C#) and a
//! protobuf contract parser turning source files into
//! [`blaster_core::FileFragment`]s, in two passes per service:
//!
//! 1. **declare** – cheap scan of a file's declarations (types and their
//!    fields, functions and their return types, string constants) into a
//!    per-service [`symbols::SymbolTable`];
//! 2. **extract** – full walk of the file, resolving identifiers, imports,
//!    local variable types, HTTP routes / clients, topic publishers /
//!    subscribers and (de)serialisation sites against that table.
//!
//! Output for `examples/shopfront` must equal the golden fragments in
//! `blaster_core::demo` (see `tests/conformance.rs`).

mod csharp;
mod emit;
mod go;
mod java;
mod kotlin;
pub mod project;
pub mod proto;
mod python;
mod rust_lang;
pub mod symbols;
mod typescript;
mod util;

pub use project::{discover_services, list_source_files, read_source, Indexer, Service, SKIP_DIRS};

use blaster_core::model::Lang;
use blaster_core::store::FileFragment;
use symbols::{Decls, SymbolTable};
use tree_sitter::{Language, Parser, Tree};

/// Language of a path, by extension (including `.proto`, which has no grammar).
pub fn lang_of_path(path: &str) -> Option<Lang> {
    if path.ends_with(".proto") {
        return Some(Lang::Proto);
    }
    lang_for_path(path).map(|(l, _)| l)
}

/// Language and grammar for a path, by extension.
pub fn lang_for_path(path: &str) -> Option<(Lang, Language)> {
    if path.ends_with(".d.ts") {
        return None;
    }
    Some(match path.rsplit('.').next()? {
        "go" => (Lang::Go, tree_sitter_go::LANGUAGE.into()),
        "ts" | "mts" | "cts" => (Lang::TypeScript, tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" => (Lang::TypeScript, tree_sitter_typescript::LANGUAGE_TSX.into()),
        // JavaScript is parsed with the TSX grammar (a superset for our purposes).
        "js" | "jsx" | "mjs" | "cjs" => (Lang::TypeScript, tree_sitter_typescript::LANGUAGE_TSX.into()),
        "py" => (Lang::Python, tree_sitter_python::LANGUAGE.into()),
        "rs" => (Lang::Rust, tree_sitter_rust::LANGUAGE.into()),
        "java" => (Lang::Java, tree_sitter_java::LANGUAGE.into()),
        // `.kts` files are Gradle build scripts, not service code.
        "kt" => (Lang::Kotlin, tree_sitter_kotlin_ng::LANGUAGE.into()),
        "cs" => (Lang::CSharp, tree_sitter_c_sharp::LANGUAGE.into()),
        _ => return None,
    })
}

pub fn parse(path: &str, src: &str) -> Option<Tree> {
    let (_, lang) = lang_for_path(path)?;
    let mut p = Parser::new();
    p.set_language(&lang).ok()?;
    p.parse(src, None)
}

/// Declarations of one file (pass 1).
pub fn declare_file(svc: &Service, file: &str, src: &str) -> Decls {
    if svc.lang == Lang::Proto {
        return proto::declare(src);
    }
    let Some(tree) = parse(file, src) else { return vec![] };
    let root = tree.root_node();
    match svc.lang {
        Lang::Go => go::declare(svc, file, root, src),
        Lang::TypeScript => typescript::declare(svc, file, root, src),
        Lang::Python => python::declare(svc, file, root, src),
        Lang::Rust => rust_lang::declare(svc, file, root, src),
        Lang::Java => java::declare(svc, file, root, src),
        Lang::Kotlin => kotlin::declare(svc, file, root, src),
        Lang::CSharp => csharp::declare(svc, file, root, src),
        _ => vec![],
    }
}

/// Graph fragment of one file (pass 2).
pub fn extract_file(svc: &Service, syms: &SymbolTable, file: &str, src: &str) -> FileFragment {
    if svc.lang == Lang::Proto {
        return proto::extract(file, src);
    }
    let Some(tree) = parse(file, src) else {
        return FileFragment { file: file.to_string(), ..Default::default() };
    };
    let root = tree.root_node();
    match svc.lang {
        Lang::Go => go::extract(svc, syms, file, root, src),
        Lang::TypeScript => typescript::extract(svc, syms, file, root, src),
        Lang::Python => python::extract(svc, syms, file, root, src),
        Lang::Rust => rust_lang::extract(svc, syms, file, root, src),
        Lang::Java => java::extract(svc, syms, file, root, src),
        Lang::Kotlin => kotlin::extract(svc, syms, file, root, src),
        Lang::CSharp => csharp::extract(svc, syms, file, root, src),
        _ => FileFragment { file: file.to_string(), ..Default::default() },
    }
}
