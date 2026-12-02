//! `blaster diff` – impact report for a git change set (PR mode).
//!
//! 1. `git diff --unified=0` against the merge base of `BASE` gives the
//!    changed line ranges on both sides of every file (plus untracked files).
//! 2. The working tree is indexed (head graph). A second engine has the base
//!    version of the changed files swapped in (base graph) – every other file
//!    is identical, so this is the exact graph at the merge base.
//! 3. Changed symbols = innermost symbols overlapping the new-side ranges
//!    (head) plus symbols overlapping old-side ranges that no longer exist
//!    (base: removed or renamed). Their blast radius is computed in the graph
//!    they live in (modified symbols in both), so a deleted field or a renamed
//!    JSON tag still reports the consumers on the other side of the old link.
//! 4. Every hit is checked against the diff: a PRECISE hit that the change set
//!    does not touch is the thing a reviewer wants to see. `--fail-on-untouched`
//!    turns that into a CI gate.

use crate::engine::{innermost, nodes_in_file, Engine};
use blaster_core::impact::{blast_radius, render_path, ImpactPolicy, PRECISE};
use blaster_core::model::{Node, NodeId};
use blaster_core::store::GraphStore;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One file in the change set. Paths are relative to the indexed root.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileDiff {
    /// Path at the base (None = added).
    pub old_path: Option<String>,
    /// Path in the working tree (None = deleted).
    pub new_path: Option<String>,
    /// Changed line ranges on the base side (inclusive).
    pub old_ranges: Vec<(u32, u32)>,
    /// Changed line ranges in the working tree (inclusive).
    pub new_ranges: Vec<(u32, u32)>,
    /// Pure deletions in the working tree: the gap after line `n`.
    pub new_gaps: Vec<u32>,
}

/// Parse `git diff --unified=0 --no-color` output.
pub fn parse_unified(diff: &str) -> Vec<FileDiff> {
    let mut out: Vec<FileDiff> = Vec::new();
    let strip = |p: &str, prefix: &str| -> Option<String> {
        let p = p.trim_end_matches('\t').trim();
        let p = p.strip_prefix('"').and_then(|q| q.strip_suffix('"')).unwrap_or(p);
        if p == "/dev/null" {
            None
        } else {
            Some(p.strip_prefix(prefix).unwrap_or(p).to_string())
        }
    };
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            out.push(FileDiff::default());
        } else if let (Some(f), Some(rest)) = (out.last_mut(), line.strip_prefix("--- ")) {
            f.old_path = strip(rest, "a/");
        } else if let (Some(f), Some(rest)) = (out.last_mut(), line.strip_prefix("+++ ")) {
            f.new_path = strip(rest, "b/");
        } else if let (Some(f), Some(rest)) = (out.last_mut(), line.strip_prefix("@@ ")) {
            // @@ -a[,b] +c[,d] @@
            let mut parts = rest.split_whitespace();
            let parse = |s: Option<&str>, sign: char| -> Option<(u32, u32)> {
                let s = s?.strip_prefix(sign)?;
                let (start, count) = s.split_once(',').unwrap_or((s, "1"));
                Some((start.parse().ok()?, count.parse().ok()?))
            };
            let (Some((os, oc)), Some((ns, nc))) = (parse(parts.next(), '-'), parse(parts.next(), '+')) else { continue };
            if oc > 0 {
                f.old_ranges.push((os, os + oc - 1));
            }
            if nc > 0 {
                f.new_ranges.push((ns, ns + nc - 1));
            } else {
                f.new_gaps.push(ns);
            }
        } else if let (Some(f), Some(rest)) = (out.last_mut(), line.strip_prefix("rename from ")) {
            f.old_path.get_or_insert_with(|| rest.to_string());
        } else if let (Some(f), Some(rest)) = (out.last_mut(), line.strip_prefix("rename to ")) {
            f.new_path.get_or_insert_with(|| rest.to_string());
        }
    }
    // Binary files and mode-only changes carry no paths: drop them.
    out.retain(|f| f.old_path.is_some() || f.new_path.is_some());
    out
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git").arg("-C").arg(root).args(args).output().map_err(|e| format!("cannot run git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim()));
    }
    String::from_utf8(o.stdout).map_err(|_| format!("git {}: output is not UTF-8", args.join(" ")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Added,
    Modified,
    Removed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Added => "added",
            Status::Modified => "modified",
            Status::Removed => "removed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Changed {
    pub node: Node,
    pub status: Status,
}

#[derive(Debug, Clone)]
pub struct Affected {
    pub node: Node,
    pub confidence: f64,
    pub hops: usize,
    pub because: String,
    pub path: String,
    /// The change set also edits this symbol (or deletes it).
    pub touched: bool,
}

#[derive(Debug, Clone)]
pub struct DiffReport {
    pub base: String,
    pub base_label: String,
    pub files: Vec<FileDiff>,
    pub changed: Vec<Changed>,
    pub affected: Vec<Affected>,
}

impl DiffReport {
    pub fn untouched_precise(&self) -> Vec<&Affected> {
        self.affected.iter().filter(|a| a.confidence >= PRECISE && !a.touched && a.node.file.is_some()).collect()
    }
}

/// Build the report. `base` is any git revision; the comparison point is its
/// merge base with HEAD, so commits that landed on the base branch after the
/// branch point are not reported as changes.
pub fn analyze(root: &Path, base: &str, policy: &ImpactPolicy) -> Result<DiffReport, String> {
    git(root, &["rev-parse", "--show-toplevel"]).map_err(|e| format!("{} is not inside a git repository ({e})", root.display()))?;
    let mb = git(root, &["merge-base", base, "HEAD"]).unwrap_or_else(|_| base.to_string());
    let mb = git(root, &["rev-parse", "--verify", &format!("{}^{{commit}}", mb.trim())])?.trim().to_string();
    let raw = git(root, &["diff", "--unified=0", "--no-color", "--no-ext-diff", "-M", "--relative", &mb, "--", "."])?;
    let mut files = parse_unified(&raw);
    // Untracked files are additions too (local use before committing).
    for f in git(root, &["ls-files", "--others", "--exclude-standard"])?.lines().filter(|l| !l.is_empty()) {
        let n = std::fs::read_to_string(root.join(f)).map(|s| s.lines().count() as u32).unwrap_or(0);
        files.push(FileDiff { new_path: Some(f.to_string()), new_ranges: vec![(1, n.max(1))], ..Default::default() });
    }

    let head = Engine::open(root, None)?;
    let mut base_eng = Engine::open(root, None)?;
    let mut swaps: Vec<(String, Option<String>)> = Vec::new();
    for f in &files {
        if let Some(n) = &f.new_path {
            if f.old_path.as_deref() != Some(n.as_str()) {
                swaps.push((n.clone(), None));
            }
        }
        if let Some(o) = &f.old_path {
            let src = git(root, &["show", &format!("{mb}:./{o}")])?;
            swaps.push((o.clone(), Some(src)));
        }
    }
    base_eng.apply(swaps);

    // Changed symbols.
    let mut changed: BTreeMap<NodeId, Changed> = BTreeMap::new();
    let mut head_seeds = Vec::new();
    let mut base_seeds = Vec::new();
    for f in &files {
        if let Some(p) = &f.new_path {
            let nodes = nodes_in_file(&head.store, p);
            let mut seeds = innermost(&nodes, &f.new_ranges);
            // A pure deletion changes the innermost symbol around the gap.
            let around: Vec<Node> =
                nodes.iter().filter(|n| n.span.is_some_and(|s| f.new_gaps.iter().any(|&g| s.start_line <= g && s.end_line > g))).cloned().collect();
            seeds.extend(innermost(&around, &[(0, u32::MAX)]));
            for n in seeds {
                let status = if base_eng.store.node(n.id).is_some() { Status::Modified } else { Status::Added };
                head_seeds.push(n.id);
                if status == Status::Modified {
                    // Also where it *was* connected: renaming a JSON tag cuts
                    // the bridge in the head graph, but the consumers on the
                    // other side of it are exactly what breaks.
                    base_seeds.push(n.id);
                }
                changed.insert(n.id, Changed { node: n, status });
            }
        }
        if let Some(p) = &f.old_path {
            let nodes = nodes_in_file(&base_eng.store, p);
            for n in innermost(&nodes, &f.old_ranges) {
                if head.store.node(n.id).is_none() {
                    base_seeds.push(n.id);
                    changed.insert(n.id, Changed { node: n, status: Status::Removed });
                }
            }
        }
    }

    // What the diff touches, in the head graph (any overlap, not just innermost).
    let ranges: HashMap<&str, &FileDiff> = files.iter().filter_map(|f| f.new_path.as_deref().map(|p| (p, f))).collect();
    let touched = |n: &Node| -> bool {
        if changed.contains_key(&n.id) || head.store.node(n.id).is_none() {
            return true; // changed itself, or gone from the working tree
        }
        let (Some(file), Some(s)) = (n.file.as_deref(), n.span) else { return false };
        ranges.get(file).is_some_and(|f| {
            f.new_ranges.iter().any(|&(lo, hi)| s.start_line <= hi && s.end_line >= lo) || f.new_gaps.iter().any(|&g| s.start_line <= g && s.end_line > g)
        })
    };

    let mut affected: BTreeMap<NodeId, Affected> = BTreeMap::new();
    for (store, seeds) in [(&head.store, &head_seeds), (&base_eng.store, &base_seeds)] {
        if seeds.is_empty() {
            continue;
        }
        let r = blast_radius(store, seeds, policy);
        for h in r.hits {
            if changed.contains_key(&h.node.id) {
                continue;
            }
            let because =
                h.path.first().and_then(|hop| store.node(if hop.forward { hop.edge.src } else { hop.edge.dst })).map(|n| n.qualified_name).unwrap_or_default();
            let a = Affected { touched: touched(&h.node), path: render_path(store, &h.path), because, confidence: h.confidence, hops: h.depth, node: h.node };
            match affected.get(&a.node.id) {
                Some(b) if b.confidence > a.confidence || (b.confidence == a.confidence && b.hops <= a.hops) => {}
                _ => {
                    affected.insert(a.node.id, a);
                }
            }
        }
    }
    let mut affected: Vec<Affected> = affected.into_values().collect();
    affected.sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then(a.hops.cmp(&b.hops)).then(a.node.qualified_name.cmp(&b.node.qualified_name)));
    let mut changed: Vec<Changed> = changed.into_values().collect();
    changed.sort_by(|a, b| (a.node.file.as_deref(), a.node.span.map(|s| s.start_line)).cmp(&(b.node.file.as_deref(), b.node.span.map(|s| s.start_line))));

    let label = git(root, &["log", "-1", "--format=%h %s", &mb]).map(|s| s.trim().to_string()).unwrap_or_else(|_| mb.clone());
    Ok(DiffReport { base: mb, base_label: label, files, changed, affected })
}

fn loc(n: &Node) -> String {
    match (&n.file, n.span) {
        (Some(f), Some(s)) => format!("{f}:{}", s.start_line),
        (Some(f), None) => f.clone(),
        _ => "contract".to_string(),
    }
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|")
}

pub fn render_markdown(r: &DiffReport, base_ref: &str) -> String {
    let precise: Vec<&Affected> = r.affected.iter().filter(|a| a.confidence >= PRECISE).collect();
    let coarse: Vec<&Affected> = r.affected.iter().filter(|a| a.confidence < PRECISE).collect();
    let untouched = r.untouched_precise();
    let services: BTreeSet<&str> = r.affected.iter().map(|a| a.node.service.as_str()).filter(|s| !s.is_empty()).collect();
    let changed_services: BTreeSet<&str> = r.changed.iter().map(|c| c.node.service.as_str()).filter(|s| !s.is_empty()).collect();
    let cross: BTreeSet<&str> = services.difference(&changed_services).copied().collect();

    let mut s = String::new();
    s.push_str("## Blaster impact report\n\n");
    s.push_str(&format!(
        "Compared with `{}` (merge base of `{}`): {} file(s), {} changed symbol(s), {} affected symbol(s) in {} service(s).\n\n",
        md_escape(&r.base_label),
        md_escape(base_ref),
        r.files.len(),
        r.changed.len(),
        r.affected.len(),
        services.len()
    ));
    if r.changed.is_empty() {
        s.push_str("No indexed symbol is changed by this diff.\n");
        return s;
    }
    if untouched.is_empty() {
        if precise.is_empty() {
            s.push_str("**No precise impact outside the change.**\n\n");
        } else {
            s.push_str(&format!("**All {} precise hit(s) are already part of this change.**\n\n", precise.len()));
        }
    } else {
        s.push_str(&format!("**{} precise hit(s) are not touched by this change.** Check that they still work.", untouched.len()));
        if !cross.is_empty() {
            s.push_str(&format!(" Other services affected: {}.", cross.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ")));
        }
        s.push_str("\n\n");
    }

    s.push_str("### Changed symbols\n\n| Change | Symbol | Service | Location |\n|---|---|---|---|\n");
    for c in &r.changed {
        s.push_str(&format!(
            "| {} | {} `{}` | {} | `{}` |\n",
            c.status.as_str(),
            c.node.kind.label(),
            md_escape(&c.node.qualified_name),
            c.node.service,
            md_escape(&loc(&c.node))
        ));
    }
    let table = |s: &mut String, rows: &[&Affected]| {
        s.push_str("| Confidence | Symbol | Service | Location | In this change | Because of |\n|---|---|---|---|---|---|\n");
        for a in rows {
            s.push_str(&format!(
                "| {:.2} | {} `{}` | {} | `{}` | {} | `{}` |\n",
                a.confidence,
                a.node.kind.label(),
                md_escape(&a.node.qualified_name),
                if a.node.service.is_empty() { "–" } else { &a.node.service },
                md_escape(&loc(&a.node)),
                if a.node.file.is_none() {
                    "–"
                } else if a.touched {
                    "yes"
                } else {
                    "**no**"
                },
                md_escape(&a.because)
            ));
        }
    };
    if !precise.is_empty() {
        s.push_str(&format!("\n### Must change together (confidence ≥ {PRECISE}) – {}\n\n", precise.len()));
        table(&mut s, &precise);
        s.push_str("\n<details><summary>Why (dependency paths)</summary>\n\n");
        for a in &precise {
            s.push_str(&format!("- `{}`: {}\n", md_escape(&a.node.qualified_name), md_escape(&a.path)));
        }
        s.push_str("\n</details>\n");
    }
    if !coarse.is_empty() {
        s.push_str(&format!("\n<details><summary>Worth a look (lower confidence) – {}</summary>\n\n", coarse.len()));
        table(&mut s, &coarse);
        s.push_str("\n</details>\n");
    }
    s.push_str("\n<sub>Generated by Blaster: tree-sitter code graph in Relate, cross-language contracts (HTTP, topics, JSON field names).</sub>\n");
    s
}

pub fn render_json(r: &DiffReport) -> Value {
    let node = |n: &Node| json!({"qname": n.qualified_name, "kind": n.kind.label(), "service": n.service, "lang": n.lang.as_str(), "file": n.file, "line": n.span.map(|s| s.start_line)});
    json!({
        "base": r.base,
        "files": r.files.iter().map(|f| json!({"old": f.old_path, "new": f.new_path})).collect::<Vec<_>>(),
        "changed": r.changed.iter().map(|c| { let mut v = node(&c.node); v["status"] = json!(c.status.as_str()); v }).collect::<Vec<_>>(),
        "affected": r.affected.iter().map(|a| {
            let mut v = node(&a.node);
            v["confidence"] = json!((a.confidence * 1000.0).round() / 1000.0);
            v["precise"] = json!(a.confidence >= PRECISE);
            v["touched"] = json!(a.touched);
            v["hops"] = json!(a.hops);
            v["because"] = json!(a.because);
            v["path"] = json!(a.path);
            v
        }).collect::<Vec<_>>(),
        "untouched_precise": r.untouched_precise().len(),
    })
}

pub fn main(args: &[String]) {
    let mut base = "HEAD".to_string();
    let mut repo = PathBuf::from(".");
    let mut format = "md".to_string();
    let mut out: Option<String> = None;
    let mut fail = false;
    let mut policy = ImpactPolicy::default();
    let mut it = args.iter();
    let mut positional = 0;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--repo" => repo = it.next().map(PathBuf::from).unwrap_or(repo),
            "--format" => format = it.next().cloned().unwrap_or(format),
            "--out" => out = it.next().cloned(),
            "--min-confidence" => policy.min_confidence = it.next().and_then(|v| v.parse().ok()).unwrap_or(policy.min_confidence),
            "--fail-on-untouched" => fail = true,
            s if s.starts_with('-') => {
                eprintln!(
                    "unknown flag {s}\nusage: blaster diff [BASE] [--repo DIR] [--format md|json] [--out FILE] [--min-confidence X] [--fail-on-untouched]"
                );
                std::process::exit(2);
            }
            s => {
                if positional == 0 {
                    base = s.to_string();
                }
                positional += 1;
            }
        }
    }
    let r = match analyze(&repo, &base, &policy) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("blaster diff: {e}");
            std::process::exit(2);
        }
    };
    let text = match format.as_str() {
        "json" => serde_json::to_string_pretty(&render_json(&r)).unwrap_or_default(),
        _ => render_markdown(&r, &base),
    };
    match out {
        Some(p) => {
            if let Err(e) = std::fs::write(&p, &text) {
                eprintln!("blaster diff: write {p}: {e}");
                std::process::exit(2);
            }
        }
        None => println!("{text}"),
    }
    let n = r.untouched_precise().len();
    eprintln!("[blaster] {} changed symbol(s), {} affected, {} precise hit(s) outside the change", r.changed.len(), r.affected.len(), n);
    if fail && n > 0 {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunks_renames_additions_and_deletions() {
        let d = "diff --git a/x.go b/x.go\nindex 1..2 100644\n--- a/x.go\n+++ b/x.go\n@@ -3 +3 @@ a\n-x\n+y\n@@ -10,2 +9,0 @@\n-a\n-b\n@@ -20,0 +18,3 @@\n+c\n\
diff --git a/old.ts b/new.ts\nsimilarity index 90%\nrename from old.ts\nrename to new.ts\n--- a/old.ts\n+++ b/new.ts\n@@ -1 +1 @@\n-a\n+b\n\
diff --git a/gone.py b/gone.py\ndeleted file mode 100644\n--- a/gone.py\n+++ /dev/null\n@@ -1,4 +0,0 @@\n\
diff --git a/moved.rs b/moved2.rs\nsimilarity index 100%\nrename from moved.rs\nrename to moved2.rs\n\
diff --git a/img.png b/img.png\nBinary files differ\n";
        let f = parse_unified(d);
        assert_eq!(f.len(), 4, "{f:?}");
        assert_eq!(f[0].old_ranges, [(3, 3), (10, 11)]);
        assert_eq!(f[0].new_ranges, [(3, 3), (18, 20)]);
        assert_eq!(f[0].new_gaps, [9]);
        assert_eq!((f[1].old_path.as_deref(), f[1].new_path.as_deref()), (Some("old.ts"), Some("new.ts")));
        assert_eq!((f[2].old_path.as_deref(), f[2].new_path.as_deref()), (Some("gone.py"), None));
        assert_eq!(f[2].old_ranges, [(1, 4)]);
        assert_eq!((f[3].old_path.as_deref(), f[3].new_path.as_deref()), (Some("moved.rs"), Some("moved2.rs")));
    }
}
