//! Small tree-sitter helpers shared by all language modules.

use tree_sitter::Node;

pub fn text<'a>(n: Node, src: &'a str) -> &'a str {
    &src[n.byte_range()]
}

pub fn line(n: Node) -> u32 {
    n.start_position().row as u32 + 1
}

pub fn end_line(n: Node) -> u32 {
    n.end_position().row as u32 + 1
}

pub fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

pub fn named_children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

pub fn children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.children(&mut c).collect()
}

/// Pre-order walk; `f` returns `false` to skip a node's children.
pub fn walk<'t>(n: Node<'t>, f: &mut dyn FnMut(Node<'t>) -> bool) {
    if f(n) {
        for c in children(n) {
            walk(c, f);
        }
    }
}

/// All descendants (including `n`) of the given kind.
pub fn descendants_of_kind<'t>(n: Node<'t>, kind: &str) -> Vec<Node<'t>> {
    let mut v = Vec::new();
    walk(n, &mut |x| {
        if x.kind() == kind {
            v.push(x);
        }
        true
    });
    v
}

/// Strip one layer of matching quotes / backticks.
pub fn unquote(s: &str) -> &str {
    let s = s.trim();
    for q in ['"', '\'', '`'] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return &s[1..s.len() - 1];
        }
    }
    s
}

/// Join a directory and a relative import (`./x`, `../y/z`) into a normalised
/// `/`-separated path.
pub fn join_rel(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

pub fn strip_ext(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if !ext.contains('/') => stem,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join_rel("src/components", "../api/orders"), "src/api/orders");
        assert_eq!(join_rel("src/components", "./StatusBadge"), "src/components/StatusBadge");
        assert_eq!(strip_ext("src/a.test.tsx"), "src/a.test");
        assert_eq!(dirname("src/a.ts"), "src");
        assert_eq!(dirname("a.ts"), "");
        assert_eq!(unquote("\"x\""), "x");
    }
}
