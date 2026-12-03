//! Print the tree-sitter tree of a file with field names and line numbers.
//!   cargo run -p blaster-extract --example dump -- path/to/file.go

use tree_sitter::{Language, Node, Parser};

fn lang_for(path: &str) -> Language {
    match path.rsplit('.').next().unwrap_or("") {
        "go" => tree_sitter_go::LANGUAGE.into(),
        "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "cs" => tree_sitter_c_sharp::LANGUAGE.into(),
        "kt" | "kts" => tree_sitter_kotlin_ng::LANGUAGE.into(),
        other => panic!("unsupported extension {other}"),
    }
}

fn print(n: Node, src: &str, field: Option<&str>, depth: usize) {
    let text = &src[n.byte_range()];
    let leaf = if n.child_count() == 0 || n.kind().ends_with("literal") || n.kind() == "string" {
        format!("  {:?}", text.chars().take(60).collect::<String>())
    } else {
        String::new()
    };
    if n.is_named() {
        println!(
            "{:indent$}{}{} [{}]{}",
            "",
            field.map(|f| format!("{f}: ")).unwrap_or_default(),
            n.kind(),
            n.start_position().row + 1,
            leaf,
            indent = depth * 2
        );
    }
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            print(c.node(), src, c.field_name(), depth + usize::from(n.is_named()));
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
}

fn main() {
    for path in std::env::args().skip(1) {
        let src = std::fs::read_to_string(&path).expect("read");
        let mut p = Parser::new();
        p.set_language(&lang_for(&path)).unwrap();
        let tree = p.parse(&src, None).unwrap();
        println!("=== {path}");
        print(tree.root_node(), &src, None, 0);
    }
}
