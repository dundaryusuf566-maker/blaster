//! `blaster diff` on a real git repository: the shopfront example committed on
//! `main`, edited on a feature branch.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.path().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

fn git(repo: &Path, args: &[&str]) {
    let s = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.email=ci@blaster", "-c", "user.name=ci", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(s.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&s.stderr));
}

fn edit(repo: &Path, file: &str, from: &str, to: &str) {
    let p = repo.join(file);
    let s = std::fs::read_to_string(&p).unwrap();
    assert!(s.contains(from), "{file} has no {from:?}");
    std::fs::write(&p, s.replacen(from, to, 1)).unwrap();
}

fn diff(repo: &Path, extra: &[&str]) -> (Value, i32) {
    let o = Command::new(env!("CARGO_BIN_EXE_blaster")).args(["diff", "main", "--format", "json", "--repo"]).arg(repo).args(extra).output().unwrap();
    let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stderr)));
    (v, o.status.code().unwrap())
}

fn find<'a>(list: &'a Value, qname: &str) -> Option<&'a Value> {
    list.as_array().unwrap().iter().find(|v| v["qname"] == qname)
}

#[test]
fn pr_mode_reports_cross_language_breakage_and_gates_on_untouched_hits() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("git not installed: skipping");
        return;
    }
    let repo: PathBuf = std::env::temp_dir().join(format!("blaster-diff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&repo);
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/shopfront"), &repo);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["checkout", "-qb", "feature"]);

    // 0. No change: nothing to report, gate passes.
    let (v, code) = diff(&repo, &["--fail-on-untouched"]);
    assert_eq!(v["changed"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(code, 0);

    // 1. Rename the wire name of Order.TotalCents (Go only) and commit it.
    let model = "services/orders-api/internal/model/order.go";
    edit(&repo, model, "json:\"total_cents\"", "json:\"total\"");
    git(&repo, &["commit", "-qam", "rename total_cents"]);
    let (v, code) = diff(&repo, &["--fail-on-untouched"]);
    let c = find(&v["changed"], "internal/model.Order.TotalCents").expect("changed field");
    assert_eq!(c["status"], "modified");
    assert_eq!(v["changed"].as_array().unwrap().len(), 1, "only the field, not the whole struct: {v}");
    // The JSON link is cut in the new graph; the consumers on the other side
    // of the old link are reported anyway, in three other languages.
    for (q, lang) in [
        ("src/types/order#Order.total_cents", "typescript"),
        ("pipeline.schemas.OrderEvent.total_cents", "python"),
        ("crate::events::OrderCreated::amount_cents", "rust"),
    ] {
        let h = find(&v["affected"], q).unwrap_or_else(|| panic!("{q} missing: {v}"));
        assert_eq!(h["lang"], lang);
        assert_eq!(h["precise"], true, "{h}");
        assert_eq!(h["touched"], false, "{h}");
    }
    assert!(v["untouched_precise"].as_u64().unwrap() >= 3);
    assert_eq!(code, 1, "gate fails while consumers are not updated");
    let (_, code) = diff(&repo, &[]);
    assert_eq!(code, 0, "without the gate flag the command succeeds");

    // 2. Update the TypeScript consumer in the working tree (uncommitted):
    //    it now counts as part of the change.
    edit(&repo, "services/web/src/types/order.ts", "total_cents", "total");
    let (v, _) = diff(&repo, &[]);
    let h = find(&v["affected"], "src/types/order#Order.total_cents");
    assert!(h.is_none_or(|h| h["touched"] == true), "{h:?}");
    assert_eq!(find(&v["changed"], "src/types/order#Order.total").map(|c| c["status"].clone()), Some("added".into()), "{v}");

    // 3. Delete a field: reported as removed, with the consumers it breaks.
    edit(&repo, model, "\tCustomerID string `json:\"customer_id\"`\n", "");
    let (v, _) = diff(&repo, &[]);
    assert_eq!(find(&v["changed"], "internal/model.Order.CustomerID").unwrap()["status"], "removed");
    let h = find(&v["affected"], "pipeline.schemas.OrderEvent.customer_id").expect("python consumer of the removed field");
    assert_eq!(h["precise"], true);
    assert_eq!(h["because"], "internal/model.Order.CustomerID");

    // 4. Markdown output for a PR comment.
    let o = Command::new(env!("CARGO_BIN_EXE_blaster")).args(["diff", "main", "--repo"]).arg(&repo).output().unwrap();
    let md = String::from_utf8(o.stdout).unwrap();
    assert!(md.starts_with("## Blaster impact report"), "{md}");
    assert!(md.contains("| removed | Field `internal/model.Order.CustomerID`"), "{md}");
    assert!(md.contains("precise hit(s) are not touched by this change"), "{md}");

    // 5. Not a git repository: clear error, exit 2.
    let o =
        Command::new(env!("CARGO_BIN_EXE_blaster")).args(["diff", "main", "--repo"]).arg(std::env::temp_dir().join("blaster-not-a-repo-xyz")).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&repo);
}
