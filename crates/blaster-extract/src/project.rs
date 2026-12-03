//! Service discovery and two-pass (declare → extract) indexing of a repo.

use crate::proto::PROTO_SERVICE;
use crate::symbols::{Decls, SymbolTable};
use crate::{declare_file, extract_file, lang_of_path};
use blaster_core::model::Lang;
use blaster_core::store::FileFragment;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    pub lang: Lang,
    /// Repo-relative root directory (`/`-separated, no trailing slash).
    pub root: String,
    /// Go module path from `go.mod`.
    pub go_module: Option<String>,
}

impl Service {
    /// Path of `file` (repo-relative) relative to the service root.
    pub fn rel<'a>(&self, file: &'a str) -> &'a str {
        if self.root.is_empty() {
            file
        } else {
            file.strip_prefix(&self.root).map(|s| s.trim_start_matches('/')).unwrap_or(file)
        }
    }

    pub fn owns(&self, file: &str) -> bool {
        self.root.is_empty() || file.starts_with(&format!("{}/", self.root))
    }
}

/// Directories never indexed (dependencies, build output, virtualenvs).
pub const SKIP_DIRS: &[&str] = &["node_modules", "target", "vendor", ".git", "dist", "build", "__pycache__", ".venv", "venv"];

/// Find service roots by their manifests.
pub fn discover_services(repo: &Path) -> std::io::Result<Vec<Service>> {
    let mut out = Vec::new();
    visit_dirs(repo, repo, &mut |dir, rel| {
        let has = |f: &str| dir.join(f).is_file();
        let name = service_name(dir);
        let svc = if has("go.mod") {
            let module = std::fs::read_to_string(dir.join("go.mod"))
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.trim().strip_prefix("module ").map(|m| m.trim().to_string())));
            Some(Service { name, lang: Lang::Go, root: rel.to_string(), go_module: module })
        } else if has("package.json") || has("tsconfig.json") {
            Some(Service { name, lang: Lang::TypeScript, root: rel.to_string(), go_module: None })
        } else if has("pyproject.toml") || has("setup.py") || has("requirements.txt") {
            Some(Service { name, lang: Lang::Python, root: rel.to_string(), go_module: None })
        } else if has("pom.xml") || has("build.gradle") || has("build.gradle.kts") {
            // Kotlin when the project has Kotlin sources and no Java ones
            let lang = if jvm_lang_is_kotlin(dir) { Lang::Kotlin } else { Lang::Java };
            Some(Service { name, lang, root: rel.to_string(), go_module: None })
        } else if std::fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).any(|e| e.file_name().to_string_lossy().ends_with(".csproj"))).unwrap_or(false) {
            Some(Service { name, lang: Lang::CSharp, root: rel.to_string(), go_module: None })
        } else if has("Cargo.toml") && std::fs::read_to_string(dir.join("Cargo.toml")).map(|s| s.contains("[package]")).unwrap_or(false) {
            Some(Service { name, lang: Lang::Rust, root: rel.to_string(), go_module: None })
        } else {
            None
        };
        if let Some(s) = svc {
            out.push(s);
        }
    })?;
    // `.proto` files are contracts shared by every service: one pseudo-service
    // owns them wherever they are (see `Indexer::service_of`).
    let mut files = Vec::new();
    visit_files(repo, repo, &mut files)?;
    // Code in another language than its service's manifest (a Python script
    // in a Node project, shared code with no manifest of its own) gets an
    // implicit service with the same root, so nothing is silently dropped.
    let repo_name = repo.canonicalize().ok().and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string())).unwrap_or_else(|| "repo".into());
    for f in &files {
        let Some(lang) = lang_of_path(f).filter(|l| *l != Lang::Proto) else { continue };
        let owner = out.iter().filter(|s| s.owns(f)).max_by_key(|s| s.root.len());
        let (root, base) = match owner {
            Some(o) if o.lang == lang => continue,
            Some(o) => (o.root.clone(), o.name.clone()),
            None => (String::new(), repo_name.clone()),
        };
        if out.iter().any(|s| s.root == root && s.lang == lang) {
            continue;
        }
        let name = if out.iter().any(|s| s.name == base) { format!("{base}-{}", lang.as_str()) } else { base };
        out.push(Service { name, lang, root, go_module: None });
    }
    // Deepest root first so nested services win.
    out.sort_by(|a, b| b.root.len().cmp(&a.root.len()).then(a.root.cmp(&b.root)).then(a.name.cmp(&b.name)));
    if files.iter().any(|f| f.ends_with(".proto")) {
        out.push(Service { name: PROTO_SERVICE.to_string(), lang: Lang::Proto, root: String::new(), go_module: None });
    }
    Ok(out)
}

/// A service is named after its directory, unless that name says nothing
/// (`cart/src` is `cart`, `cart/tests` is `cart-tests`).
fn service_name(dir: &Path) -> String {
    let name = dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let parent = dir.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string());
    match (name.as_str(), parent) {
        ("src" | "source" | "app" | "main", Some(p)) => p,
        ("test" | "tests", Some(p)) => format!("{p}-tests"),
        _ => name,
    }
}

/// A Gradle / Maven project whose sources are Kotlin (`src/main/kotlin`, or
/// `.kt` files and no `.java` files).
fn jvm_lang_is_kotlin(dir: &Path) -> bool {
    if dir.join("src/main/kotlin").is_dir() && !dir.join("src/main/java").is_dir() {
        return true;
    }
    let mut files = Vec::new();
    let _ = visit_files(dir, dir, &mut files);
    let kt = files.iter().filter(|f| f.ends_with(".kt")).count();
    kt > 0 && !files.iter().any(|f| f.ends_with(".java"))
}

fn visit_dirs(repo: &Path, dir: &Path, f: &mut dyn FnMut(&Path, &str)) -> std::io::Result<()> {
    let rel = dir.strip_prefix(repo).unwrap_or(dir).to_string_lossy().replace('\\', "/");
    f(dir, &rel);
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                visit_dirs(repo, &p, f)?;
            }
        }
    }
    Ok(())
}

/// Incremental indexer: holds sources and per-service symbol tables.
pub struct Indexer {
    pub root: PathBuf,
    pub services: Vec<Service>,
    symbols: Vec<SymbolTable>,
    /// repo-relative path -> (service index, source)
    sources: BTreeMap<String, (usize, String)>,
    /// Files that were found but not indexed, with the reason.
    skipped: Vec<(String, String)>,
}

/// Files larger than this are almost always generated or vendored.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// A line this long means minified or generated code.
const MAX_LINE_CHARS: usize = 20_000;

/// Read a source file for indexing, or say why it is skipped.
pub fn read_source(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("unreadable: {e}"))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("too large ({} KiB > {} KiB, likely generated)", meta.len() / 1024, MAX_FILE_BYTES / 1024));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("unreadable: {e}"))?;
    let src = String::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())?;
    if src.lines().any(|l| l.len() > MAX_LINE_CHARS) {
        return Err("contains a line longer than 20,000 characters (minified or generated)".into());
    }
    Ok(src)
}

impl Indexer {
    /// Discover services and read + declare every source file.
    pub fn scan(root: &Path) -> std::io::Result<Indexer> {
        let services = discover_services(root)?;
        let mut ix = Indexer {
            root: root.to_path_buf(),
            symbols: vec![SymbolTable::default(); services.len()],
            services,
            sources: BTreeMap::new(),
            skipped: Vec::new(),
        };
        let mut files = Vec::new();
        visit_files(root, root, &mut files)?;
        for rel in files {
            if let Some(si) = ix.service_of(&rel) {
                if lang_of_path(&rel) == Some(ix.services[si].lang) {
                    match read_source(&root.join(&rel)) {
                        Ok(src) => {
                            ix.sources.insert(rel, (si, src));
                        }
                        Err(why) => ix.skipped.push((rel, why)),
                    }
                }
            }
        }
        // Declarations of every file in parallel, recorded in file order.
        let declared: Vec<(String, usize, Decls)> = {
            let files: Vec<(&String, &(usize, String))> = ix.sources.iter().collect();
            files.par_iter().map(|(f, (si, src))| ((*f).clone(), *si, declare_file(&ix.services[*si], f, src))).collect()
        };
        for (f, si, decls) in declared {
            ix.declare(si, &f, decls);
        }
        ix.symbols.par_iter_mut().for_each(|t| t.finish());
        Ok(ix)
    }

    /// Record a file's declarations. Proto declarations are contracts every
    /// service resolves against, so they go into every table. Returns whether
    /// anything changed.
    fn declare(&mut self, si: usize, file: &str, decls: Decls) -> bool {
        if self.services[si].lang == Lang::Proto {
            let foreign = crate::proto::for_code_services(&decls);
            let mut changed = false;
            for (i, t) in self.symbols.iter_mut().enumerate() {
                changed |= t.replace_file(file, if i == si { decls.clone() } else { foreign.clone() });
            }
            changed
        } else {
            self.symbols[si].replace_file(file, decls)
        }
    }

    /// Files found but not indexed, with the reason (too large, not UTF-8, …).
    pub fn skipped(&self) -> &[(String, String)] {
        &self.skipped
    }

    pub fn service_of(&self, file: &str) -> Option<usize> {
        if file.ends_with(".proto") {
            return self.services.iter().position(|s| s.lang == Lang::Proto);
        }
        // The deepest service root that owns the file, in the file's language
        // (see the implicit services in `discover_services`).
        let lang = lang_of_path(file)?;
        let depth = self.services.iter().filter(|s| s.lang != Lang::Proto && s.owns(file)).map(|s| s.root.len()).max()?;
        self.services.iter().position(|s| s.lang == lang && s.root.len() == depth && s.owns(file))
    }

    pub fn files(&self) -> impl Iterator<Item = &String> {
        self.sources.keys()
    }

    pub fn symbols(&self, service: usize) -> &SymbolTable {
        &self.symbols[service]
    }

    pub fn extract(&self, file: &str) -> Option<FileFragment> {
        let (si, src) = self.sources.get(file)?;
        Some(extract_file(&self.services[*si], &self.symbols[*si], file, src))
    }

    /// Fragments of every file, extracted in parallel (files are independent
    /// once the symbol tables are built), in file order.
    pub fn extract_all(&self) -> Vec<FileFragment> {
        let files: Vec<&String> = self.sources.keys().collect();
        files.par_iter().filter_map(|f| self.extract(f)).collect()
    }

    /// A file was saved (`Some(src)`) or deleted (`None`). Returns the
    /// fragments to hand to the store. If the file's *declarations* changed,
    /// every file of the same service is re-extracted (resolution may change);
    /// the store's diff makes unchanged files free.
    pub fn update(&mut self, file: &str, src: Option<String>) -> Vec<FileFragment> {
        let Some(si) = self.service_of(file) else { return vec![] };
        if lang_of_path(file) != Some(self.services[si].lang) {
            return vec![];
        }
        let decls = match &src {
            Some(s) => declare_file(&self.services[si], file, s),
            None => vec![],
        };
        match src {
            Some(s) => {
                self.sources.insert(file.to_string(), (si, s));
            }
            None => {
                self.sources.remove(file);
            }
        }
        let decls_changed = self.declare(si, file, decls);
        if decls_changed {
            if self.services[si].lang == Lang::Proto {
                self.symbols.par_iter_mut().for_each(|t| t.finish());
            } else {
                self.symbols[si].finish();
            }
        }
        let mut out = Vec::new();
        if !self.sources.contains_key(file) {
            out.push(FileFragment { file: file.to_string(), ..Default::default() });
        }
        if decls_changed {
            // A changed proto contract can change resolution in every service.
            let all = self.services[si].lang == Lang::Proto;
            let files: Vec<String> = self.sources.iter().filter(|(_, (s, _))| all || *s == si).map(|(f, _)| f.clone()).collect();
            let frags: Vec<FileFragment> = files.par_iter().filter_map(|f| self.extract(f)).collect();
            out.extend(frags);
        } else if let Some(f) = self.extract(file) {
            out.push(f);
        }
        out
    }
}

/// Repo-relative paths of every file with a supported extension.
pub fn list_source_files(repo: &Path) -> std::io::Result<Vec<String>> {
    let mut v = Vec::new();
    visit_files(repo, repo, &mut v)?;
    Ok(v)
}

fn visit_files(repo: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        if p.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                visit_files(repo, &p, out)?;
            }
        } else if lang_of_path(&name).is_some() {
            out.push(p.strip_prefix(repo).unwrap_or(&p).to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}
