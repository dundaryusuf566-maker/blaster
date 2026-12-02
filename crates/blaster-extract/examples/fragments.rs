//! Print the extracted graph fragment of every file of a repo whose path
//! contains FILTER: nodes with spans and wire names, edges with confidence.
//!   cargo run -p blaster-extract --example fragments -- REPO [FILTER]

use blaster_extract::Indexer;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ix = Indexer::scan(std::path::Path::new(&args[1])).expect("scan");
    let filter = args.get(2).cloned().unwrap_or_default();
    for f in ix.extract_all().into_iter().filter(|f| f.file.contains(&filter)) {
        println!("== {}", f.file);
        let name = |id| f.nodes.iter().find(|n| n.id == id).map(|n| n.qualified_name.clone()).unwrap_or_else(|| format!("{id:?}"));
        for n in &f.nodes {
            let span = n.span.map(|s| format!("{}-{}", s.start_line, s.end_line)).unwrap_or_default();
            println!("  {:<8} {} [{}]{}", n.kind.label(), n.qualified_name, span, n.props.get("wire").map(|w| format!(" wire={w}")).unwrap_or_default());
        }
        for e in &f.edges {
            println!(
                "  {} -[{} {}]-> {}{}",
                name(e.src),
                e.kind.rel_type(),
                e.confidence.as_str(),
                name(e.dst),
                e.evidence.as_ref().map(|v| format!("   ({v})")).unwrap_or_default()
            );
        }
    }
}
