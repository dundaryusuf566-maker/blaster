//! Robustness: real working trees contain half-typed code (the watcher sees
//! every intermediate save), Windows line endings, binary and generated files.
//! None of that may crash the indexer or change the answer for good files.

use blaster_core::demo::shopfront_fragments;
use blaster_core::model::{Node, NodeId};
use blaster_core::store::{FileFragment, GraphStore, MemStore};
use blaster_extract::{declare_file, extract_file, Indexer};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront")
}

fn copy_dir(from: &Path, to: &Path, map: &dyn Fn(&str, Vec<u8>) -> Vec<u8>) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()), map);
        } else {
            let name = e.file_name().to_string_lossy().to_string();
            std::fs::write(to.join(e.file_name()), map(&name, std::fs::read(&p).unwrap())).unwrap();
        }
    }
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("blaster-robust-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

type Shape = (BTreeMap<NodeId, Node>, BTreeMap<(NodeId, NodeId, String), String>);

fn shape(frags: &[FileFragment]) -> Shape {
    let mut nodes = BTreeMap::new();
    let mut edges = BTreeMap::new();
    for f in frags {
        for n in &f.nodes {
            nodes.insert(n.id, Node { fingerprint: 0, ..n.clone() });
        }
        for e in &f.edges {
            edges.insert((e.src, e.dst, e.kind.rel_type().to_string()), format!("{} {}", e.confidence.as_str(), e.owner));
        }
    }
    (nodes, edges)
}

#[test]
fn crlf_checkout_gives_the_same_graph() {
    let root = temp("crlf");
    copy_dir(&fixture(), &root, &|_, b| String::from_utf8(b).unwrap().replace('\n', "\r\n").into_bytes());
    let ix = Indexer::scan(&root).unwrap();
    assert!(ix.skipped().is_empty(), "{:?}", ix.skipped());
    let got = shape(&ix.extract_all());
    let want = shape(&shopfront_fragments());
    assert_eq!(got.0, want.0, "nodes differ with CRLF");
    assert_eq!(got.1, want.1, "edges differ with CRLF");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn binary_huge_and_minified_files_are_skipped_not_fatal() {
    let root = temp("junk");
    copy_dir(&fixture(), &root, &|_, b| b);
    let web = root.join("services/web/src");
    std::fs::write(web.join("binary.ts"), [0xff, 0xfe, 0x00, 0x41, 0x80, 0x81]).unwrap();
    std::fs::write(web.join("huge.ts"), "export const x = 1;\n".repeat(60_000)).unwrap();
    std::fs::write(web.join("bundle.min.ts"), format!("export const y = \"{}\";\n", "a".repeat(30_000))).unwrap();
    std::fs::write(root.join("services/ml-pipeline/pipeline/latin1.py"), b"name = '\xe9t\xe9'\n").unwrap();

    let ix = Indexer::scan(&root).unwrap();
    let skipped: BTreeMap<String, String> = ix.skipped().iter().cloned().collect();
    assert_eq!(skipped.len(), 4, "{skipped:#?}");
    assert!(skipped["services/web/src/binary.ts"].contains("UTF-8"));
    assert!(skipped["services/web/src/huge.ts"].contains("too large"));
    assert!(skipped["services/web/src/bundle.min.ts"].contains("minified"));
    assert!(skipped["services/ml-pipeline/pipeline/latin1.py"].contains("UTF-8"));

    let mut g = MemStore::new();
    for f in ix.extract_all() {
        g.replace_file(f);
    }
    assert_eq!(g.pending_count(), 0);
    assert_eq!(shape(&ix.extract_all()), shape(&shopfront_fragments()), "good files unaffected");
    let _ = std::fs::remove_dir_all(&root);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const JUNK: &[&str] = &[
    "{",
    "}",
    "(",
    ")",
    "[",
    "]",
    "\"",
    "'",
    "`",
    ":",
    "::",
    ".",
    ",",
    ";",
    "\n",
    "\r\n",
    "\t",
    "#[",
    "@",
    "${",
    "<",
    ">",
    "</",
    "/>",
    "def ",
    "fn ",
    "func ",
    "import ",
    "from ",
    "type ",
    "class ",
    "struct ",
    "interface ",
    "export ",
    "pub ",
    "impl ",
    "use ",
    "json:\"",
    "#[serde(rename = \"",
    "fetch(`",
    "subscribe(",
    "=>",
    "->",
    "\\",
    "😀",
    "ğüşİ",
    "\u{0}",
    "/*",
    "*/",
    "//",
    "#",
];

/// Every intermediate state of a file being typed must be survivable.
#[test]
fn fuzzed_sources_never_crash_the_pipeline() {
    let ix = Indexer::scan(&fixture()).unwrap();
    let files: Vec<String> = ix.files().cloned().collect();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut cases = 0;
    for file in &files {
        let svc = &ix.services[ix.service_of(file).unwrap()];
        let syms = ix.symbols(ix.service_of(file).unwrap());
        let original: Vec<char> = std::fs::read_to_string(fixture().join(file)).unwrap().chars().collect();
        for _ in 0..150 {
            let mut chars = original.clone();
            for _ in 0..1 + rng.below(4) {
                match rng.below(4) {
                    0 if !chars.is_empty() => {
                        let a = rng.below(chars.len());
                        let b = (a + 1 + rng.below(40)).min(chars.len());
                        chars.drain(a..b);
                    }
                    1 => {
                        let at = rng.below(chars.len() + 1);
                        let junk: Vec<char> = JUNK[rng.below(JUNK.len())].chars().collect();
                        chars.splice(at..at, junk);
                    }
                    2 if !chars.is_empty() => chars.truncate(rng.below(chars.len())),
                    _ => {
                        if chars.len() > 2 {
                            let a = rng.below(chars.len() - 1);
                            chars.swap(a, a + 1);
                        }
                    }
                }
            }
            let src: String = chars.into_iter().collect();
            let _ = declare_file(svc, file, &src);
            let frag = extract_file(svc, syms, file, &src);
            // The fragment must also be storable and queryable.
            let mut g = MemStore::new();
            g.replace_file(frag);
            for k in blaster_core::model::NodeKind::ALL {
                for n in g.nodes_of_kind(k) {
                    let _ = blaster_core::impact::blast_radius(&g, &[n.id], &Default::default());
                }
            }
            cases += 1;
        }
    }
    assert_eq!(cases, files.len() * 150);
}

#[test]
fn indexer_survives_files_turning_bad_while_watching() {
    let root = temp("watch");
    copy_dir(&fixture(), &root, &|_, b| b);
    let mut ix = Indexer::scan(&root).unwrap();
    // A save that leaves the file empty, then a deletion, then a recreation.
    let f = "services/web/src/types/order.ts";
    let original = std::fs::read_to_string(root.join(f)).unwrap();
    let a = ix.update(f, Some(String::new()));
    assert!(!a.is_empty());
    let b = ix.update(f, None);
    assert!(b.iter().any(|fr| fr.file == f && fr.nodes.is_empty()));
    let c = ix.update(f, Some(original));
    assert!(c.iter().any(|fr| fr.file == f && !fr.nodes.is_empty()));
    let mut g = MemStore::new();
    for fr in ix.extract_all() {
        g.replace_file(fr);
    }
    assert_eq!(g.pending_count(), 0, "recovered completely");
    let _ = std::fs::remove_dir_all(&root);
}
