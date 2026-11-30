//! The living map's code reader and system model (vision M6): a repo's
//! components and the imports between them, derived from the tracked tree
//! at one commit, so the map matches the code at every commit by
//! construction (no box is drawn by hand; the feasibility replay found
//! hand-drawn boxes owned only 40% of the lines and 62% of drawn arrows had
//! no import behind them).
//!
//! * A **layer** is a package (the nearest directory, the repo root
//!   included, with a `Cargo.toml`, `package.json`, `pyproject.toml`,
//!   `setup.py`, or `go.mod`; a Cargo manifest with no `[package]` or a
//!   `package.json` with `workspaces` is a workspace, no package), else the
//!   file's top-level directory. A layer is named by its directory's last
//!   segment, or its whole path when two packages share that segment.
//! * A **component** is one top-level module of a layer: under a package's
//!   `src/`, its first path segment (`lib.rs` / `main.rs` / `index.*` are
//!   `(root)`); elsewhere in a package, its first directory (`tests`,
//!   `web`); a layer that is no package is one component.
//! * An **edge** is an import from a file of one component to a file of
//!   another: Rust `use` and qualified paths (`crate::`, `super::`,
//!   another package's crate name), JS/TS relative `import` / `require`,
//!   Python relative and absolute `from` / `import` of a module in the tree.
//!
//! Every tracked path has a component ([`Roots::place`]), so every piece of work
//! that changed a file has a box. Pure: the hub reads the tree
//! (`hub::map`), this derives.

use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

/// The manifests that make a directory a package.
const MANIFESTS: [&str; 5] = [
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "go.mod",
];

/// A component of the system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Component {
    /// `<layer>/<name>`.
    pub id: String,
    pub layer: String,
    pub name: String,
    pub files: u32,
    pub lines: u32,
}

/// Imports from one component to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    /// How many (file, imported file) pairs make it.
    pub weight: u32,
}

/// The system at one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Model {
    /// Layers in path order, each with its components by name.
    pub components: Vec<Component>,
    pub edges: Vec<Edge>,
    /// Groups of components that import each other in a cycle.
    pub cycles: Vec<Vec<String>>,
    /// Every tracked path and its component id.
    #[serde(skip)]
    pub files: BTreeMap<String, String>,
    #[serde(skip)]
    pub roots: Roots,
}

/// Where the packages are: each directory holding a package manifest
/// (repo-relative, no trailing slash; `""` for the repo root) and its
/// layer's name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roots(Vec<(String, String)>);

/// `path` relative to package `root`, when it is inside it.
fn under<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if root.is_empty() {
        return Some(path);
    }
    path.strip_prefix(root)?.strip_prefix('/')
}

/// `root` joined with `rest`.
fn join(root: &str, rest: &str) -> String {
    if root.is_empty() {
        rest.to_owned()
    } else {
        format!("{root}/{rest}")
    }
}

impl Roots {
    /// From every tracked path and its text (a manifest whose text was not
    /// read counts as a package).
    pub fn of(sources: &[(String, Option<String>)]) -> Self {
        let mut dirs: Vec<String> = sources
            .iter()
            .filter_map(|(p, text)| {
                let (dir, file) = p.rsplit_once('/').unwrap_or(("", p));
                (MANIFESTS.contains(&file) && !is_workspace(file, text.as_deref()))
                    .then(|| dir.to_owned())
            })
            .collect();
        dirs.sort();
        dirs.dedup();
        let last = |d: &str| d.rsplit('/').next().unwrap_or(d).to_owned();
        let named = dirs
            .iter()
            .map(|d| {
                let name = if d.is_empty() {
                    "(root)".to_owned()
                } else if dirs.iter().filter(|o| last(o) == last(d)).count() > 1 {
                    d.clone()
                } else {
                    last(d)
                };
                (d.clone(), name)
            })
            .collect();
        Self(named)
    }

    /// The package directories.
    pub fn dirs(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(d, _)| d.as_str())
    }

    /// The innermost package holding `path`: (its directory, layer name).
    fn of_path(&self, path: &str) -> Option<&(String, String)> {
        self.0
            .iter()
            .filter(|(d, _)| under(d, path).is_some())
            .max_by_key(|(d, _)| d.len())
    }

    /// The layer and component a path belongs to.
    pub fn place(&self, path: &str) -> (String, String) {
        let Some((root, layer)) = self.of_path(path) else {
            return match path.split_once('/') {
                Some((top, _)) => (top.to_owned(), top.to_owned()),
                None => ("(root)".to_owned(), "(root)".to_owned()),
            };
        };
        (
            layer.clone(),
            component_name(under(root, path).unwrap_or(path)),
        )
    }
}

/// A manifest that only groups packages: a Cargo manifest with no
/// `[package]`, a `package.json` with `workspaces`.
fn is_workspace(file: &str, text: Option<&str>) -> bool {
    let Some(text) = text else { return false };
    match file {
        "Cargo.toml" => {
            toml::from_str::<toml::Value>(text).is_ok_and(|v| v.get("package").is_none())
        }
        "package.json" => serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|v| v.get("workspaces").is_some()),
        _ => false,
    }
}

/// The component of a path relative to its package.
fn component_name(rest: &str) -> String {
    match rest.strip_prefix("src/") {
        Some(inner) => {
            let first = inner.split('/').next().unwrap_or(inner);
            let stem = first.split('.').next().unwrap_or(first);
            if inner.contains('/') {
                first.to_owned()
            } else if matches!(stem, "lib" | "main" | "index" | "mod" | "__init__") {
                "(root)".to_owned()
            } else {
                stem.to_owned()
            }
        }
        None => match rest.split_once('/') {
            Some((dir, _)) => dir.to_owned(),
            None => "(root)".to_owned(),
        },
    }
}

/// Derive the model from every tracked path's text (`None` for a binary or
/// unread file: it is placed, not parsed).
pub fn derive(sources: &[(String, Option<String>)]) -> Model {
    let roots = Roots::of(sources);
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut components: BTreeMap<String, Component> = BTreeMap::new();
    for (path, text) in sources {
        let (layer, name) = roots.place(path);
        let id = format!("{layer}/{name}");
        let entry = components.entry(id.clone()).or_insert_with(|| Component {
            id: id.clone(),
            layer,
            name,
            files: 0,
            lines: 0,
        });
        entry.files += 1;
        entry.lines += text
            .as_deref()
            .map_or(0, |t| u32::try_from(t.lines().count()).unwrap_or(u32::MAX));
        files.insert(path.clone(), id);
    }
    let resolver = Resolver::new(sources, &roots);
    let mut weights: BTreeMap<(String, String), u32> = BTreeMap::new();
    for (path, text) in sources {
        let Some(text) = text else { continue };
        let from = &files[path];
        let mut seen = BTreeSet::new();
        for target in resolver.imports(path, text) {
            if target == *path || !seen.insert(target.clone()) {
                continue;
            }
            let Some(to) = files.get(&target) else {
                continue;
            };
            if to != from {
                *weights.entry((from.clone(), to.clone())).or_default() += 1;
            }
        }
    }
    let edges: Vec<Edge> = weights
        .into_iter()
        .map(|((from, to), weight)| Edge { from, to, weight })
        .collect();
    let cycles = cycles(&edges);
    let mut components: Vec<Component> = components.into_values().collect();
    components.sort_by(|a, b| a.layer.cmp(&b.layer).then(a.name.cmp(&b.name)));
    Model {
        components,
        edges,
        cycles,
        files,
        roots,
    }
}

/// The components of `paths` (each once, in order): where a change to
/// them lands on the map. A path not in the tree yet is placed by its name.
pub fn components_of(model: &Model, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in paths {
        let id = model.files.get(path).cloned().unwrap_or_else(|| {
            let (layer, name) = model.roots.place(path);
            format!("{layer}/{name}")
        });
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// What a change did to the structure: components and imports it added
/// or removed, the import cycles it made (sharing no component with a
/// cycle before), and the components it pulled into a cycle that already
/// was (modules of one crate commonly form one cycle through its root, so
/// joining it is a note, not a new loop).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Drift {
    pub added_components: Vec<String>,
    pub removed_components: Vec<String>,
    /// `from -> to`.
    pub added_edges: Vec<String>,
    pub removed_edges: Vec<String>,
    pub new_cycles: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub joined_cycles: Vec<String>,
}

impl Drift {
    pub fn is_empty(&self) -> bool {
        self.added_components.is_empty()
            && self.removed_components.is_empty()
            && self.added_edges.is_empty()
            && self.removed_edges.is_empty()
            && self.new_cycles.is_empty()
            && self.joined_cycles.is_empty()
    }
}

/// The structural difference from `before` to `after`.
pub fn diff(before: &Model, after: &Model) -> Drift {
    let ids =
        |m: &Model| -> BTreeSet<String> { m.components.iter().map(|c| c.id.clone()).collect() };
    let edges = |m: &Model| -> BTreeSet<String> {
        m.edges
            .iter()
            .map(|e| format!("{} -> {}", e.from, e.to))
            .collect()
    };
    let (was, now) = (ids(before), ids(after));
    let (was_e, now_e) = (edges(before), edges(after));
    let cyclic: BTreeSet<&String> = before.cycles.iter().flatten().collect();
    let mut new_cycles = Vec::new();
    let mut joined_cycles = Vec::new();
    for cycle in &after.cycles {
        if cycle.iter().any(|id| cyclic.contains(id)) {
            joined_cycles.extend(cycle.iter().filter(|id| !cyclic.contains(id)).cloned());
        } else {
            new_cycles.push(cycle.clone());
        }
    }
    Drift {
        added_components: now.difference(&was).cloned().collect(),
        removed_components: was.difference(&now).cloned().collect(),
        added_edges: now_e.difference(&was_e).cloned().collect(),
        removed_edges: was_e.difference(&now_e).cloned().collect(),
        new_cycles,
        joined_cycles,
    }
}

/// Import cycles between components (strongly connected groups of two or
/// more), the largest first.
fn cycles(edges: &[Edge]) -> Vec<Vec<String>> {
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for e in edges {
        adj.entry(&e.from).or_default().push(&e.to);
        adj.entry(&e.to).or_default();
    }
    // Tarjan, iteratively.
    let nodes: Vec<&str> = adj.keys().copied().collect();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut low: HashMap<&str, usize> = HashMap::new();
    let mut on: BTreeSet<&str> = BTreeSet::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut next = 0usize;
    for start in nodes {
        if index.contains_key(start) {
            continue;
        }
        let mut work: Vec<(&str, usize)> = vec![(start, 0)];
        index.insert(start, next);
        low.insert(start, next);
        next += 1;
        stack.push(start);
        on.insert(start);
        while let Some((v, i)) = work.pop() {
            let succ = &adj[v];
            if i < succ.len() {
                work.push((v, i + 1));
                let w = succ[i];
                if !index.contains_key(w) {
                    index.insert(w, next);
                    low.insert(w, next);
                    next += 1;
                    stack.push(w);
                    on.insert(w);
                    work.push((w, 0));
                } else if on.contains(w) {
                    let lw = index[w];
                    let lv = low.get_mut(v).expect("visited");
                    *lv = (*lv).min(lw);
                }
                continue;
            }
            if low[v] == index[v] {
                let mut group = Vec::new();
                while let Some(w) = stack.pop() {
                    on.remove(w);
                    group.push(w.to_owned());
                    if w == v {
                        break;
                    }
                }
                if group.len() > 1 {
                    group.sort();
                    out.push(group);
                }
            }
            if let Some(&(parent, _)) = work.last() {
                let lv = low[v];
                let lp = low.get_mut(parent).expect("visited");
                *lp = (*lp).min(lv);
            }
        }
    }
    out.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    out
}

/// Resolves a file's imports to tracked paths.
struct Resolver {
    /// Rust: crate name (`flywheel_core`) -> its package root.
    crates: HashMap<String, String>,
    /// Rust: (package root, module path) -> file.
    rust_mods: HashMap<(String, Vec<String>), String>,
    /// Rust: file -> (package root, module path).
    rust_files: HashMap<String, (String, Vec<String>)>,
    /// Python: file -> its longest dotted module name.
    py_files: HashMap<String, String>,
    /// Every tracked path.
    paths: BTreeSet<String>,
    /// Python: dotted module -> file.
    py_mods: HashMap<String, String>,
}

impl Resolver {
    fn new(sources: &[(String, Option<String>)], roots: &Roots) -> Self {
        let mut crates = HashMap::new();
        let mut rust_mods = HashMap::new();
        let mut py_mods = HashMap::new();
        for (path, text) in sources {
            let dir = match path.strip_suffix("Cargo.toml") {
                Some("") => Some(""),
                Some(d) => d.strip_suffix('/'),
                None => None,
            };
            if let Some(dir) = dir
                && let Some(name) = text.as_deref().and_then(cargo_package_name)
            {
                crates.insert(name.replace('-', "_"), dir.to_owned());
            }
            if let Some((root, module)) = rust_module(path, roots) {
                rust_mods.insert((root, module), path.clone());
            }
            if let Some(stem) = path.strip_suffix(".py") {
                let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
                // Importable from the repo root, a package root, or a src/.
                let mut bases = vec![String::new()];
                for root in roots.dirs() {
                    bases.push(join(root, ""));
                    bases.push(join(root, "src/"));
                }
                bases.push("src/".to_owned());
                for base in bases {
                    if let Some(rel) = stem.strip_prefix(base.as_str()) {
                        py_mods.insert(rel.replace('/', "."), path.clone());
                    }
                }
            }
        }
        let rust_files = rust_mods
            .iter()
            .map(|(key, path)| (path.clone(), key.clone()))
            .collect();
        let mut py_files: HashMap<String, String> = HashMap::new();
        for (module, path) in &py_mods {
            let longest = py_files.entry(path.clone()).or_default();
            if module.len() > longest.len() {
                longest.clone_from(module);
            }
        }
        Self {
            crates,
            rust_mods,
            rust_files,
            py_files,
            paths: sources.iter().map(|(p, _)| p.clone()).collect(),
            py_mods,
        }
    }

    fn imports(&self, path: &str, text: &str) -> Vec<String> {
        let ext = path.rsplit('.').next().unwrap_or("");
        match ext {
            "rs" => self.rust_imports(path, text),
            "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "mts" | "cts" => {
                self.js_imports(path, text)
            }
            "py" => self.py_imports(path, text),
            _ => Vec::new(),
        }
    }

    fn rust_imports(&self, path: &str, text: &str) -> Vec<String> {
        let Some((root, module)) = self.rust_files.get(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for reference in rust_paths(text) {
            if let Some(target) = self.resolve_rust(&reference, root, module) {
                out.push(target);
            }
        }
        out
    }

    fn resolve_rust(&self, reference: &str, root: &str, module: &[String]) -> Option<String> {
        let mut segs: Vec<&str> = reference
            .split("::")
            .filter(|s| !s.is_empty() && *s != "*")
            .collect();
        let first = *segs.first()?;
        let mut krate = root.to_owned();
        let base: Vec<String> = match first {
            "crate" => {
                segs.remove(0);
                Vec::new()
            }
            "self" => {
                segs.remove(0);
                module.to_vec()
            }
            "super" => {
                let mut base = module.to_vec();
                while segs.first() == Some(&"super") {
                    segs.remove(0);
                    base.pop();
                }
                base
            }
            name if self.crates.get(name).is_some_and(|r| r != root) => {
                krate = self.crates[name].clone();
                segs.remove(0);
                Vec::new()
            }
            name => {
                let mut sibling = module.to_vec();
                sibling.push(name.to_owned());
                if !self.rust_mods.contains_key(&(root.to_owned(), sibling)) {
                    return None;
                }
                module.to_vec()
            }
        };
        let full: Vec<String> = base
            .into_iter()
            .chain(segs.iter().map(|s| (*s).to_owned()))
            .collect();
        (0..=full.len())
            .rev()
            .find_map(|k| self.rust_mods.get(&(krate.clone(), full[..k].to_vec())))
            .cloned()
    }

    fn js_imports(&self, path: &str, text: &str) -> Vec<String> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(
                r#"(?:\bfrom\s*|\bimport\s*\(?\s*|\brequire\s*\(\s*)['"](\.{1,2}/[^'"]+)['"]"#,
            )
            .expect("a valid pattern")
        });
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let mut out = Vec::new();
        for spec in re.captures_iter(text).filter_map(|c| c.get(1)) {
            let joined = normalize(dir, spec.as_str());
            let candidates = [
                joined.clone(),
                format!("{joined}.js"),
                format!("{joined}.mjs"),
                format!("{joined}.ts"),
                format!("{joined}.tsx"),
                format!("{joined}.jsx"),
                format!("{joined}/index.js"),
                format!("{joined}/index.ts"),
            ];
            if let Some(hit) = candidates.into_iter().find(|c| self.paths.contains(c)) {
                out.push(hit);
            }
        }
        out
    }

    fn py_imports(&self, path: &str, text: &str) -> Vec<String> {
        static RE: OnceLock<(Regex, Regex)> = OnceLock::new();
        let (from_re, import_re) = RE.get_or_init(|| {
            (
                Regex::new(r"(?m)^\s*from\s+(\.*)([\w.]*)\s+import\s+([\w, ()*]+)")
                    .expect("a valid pattern"),
                Regex::new(r"(?m)^\s*import\s+([\w.]+(?:\s*,\s*[\w.]+)*)")
                    .expect("a valid pattern"),
            )
        });
        let here = self.py_files.get(path).cloned().unwrap_or_default();
        let package: Vec<&str> = {
            let mut parts: Vec<&str> = here.split('.').filter(|s| !s.is_empty()).collect();
            if !path.ends_with("__init__.py") {
                parts.pop();
            }
            parts
        };
        let mut wanted: Vec<String> = Vec::new();
        for c in from_re.captures_iter(text) {
            let dots = c.get(1).map_or(0, |m| m.as_str().len());
            let module = c.get(2).map_or("", |m| m.as_str());
            let base = if dots == 0 {
                module.to_owned()
            } else {
                let keep = package.len().saturating_sub(dots - 1);
                let mut parts: Vec<&str> = package[..keep].to_vec();
                if !module.is_empty() {
                    parts.push(module);
                }
                parts.join(".")
            };
            // `from pkg import mod` may name a submodule.
            for name in c.get(3).map_or("", |m| m.as_str()).split(',') {
                let name =
                    name.trim_matches(|ch: char| ch.is_whitespace() || ch == '(' || ch == ')');
                let name = name.split_whitespace().next().unwrap_or("");
                if !name.is_empty() && name != "*" {
                    wanted.push(if base.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{base}.{name}")
                    });
                }
            }
            wanted.push(base);
        }
        for c in import_re.captures_iter(text) {
            wanted.extend(c[1].split(',').map(|s| s.trim().to_owned()));
        }
        let mut out = Vec::new();
        for module in wanted {
            let mut parts: Vec<&str> = module.split('.').filter(|s| !s.is_empty()).collect();
            while !parts.is_empty() {
                if let Some(hit) = self.py_mods.get(&parts.join(".")) {
                    out.push(hit.clone());
                    break;
                }
                parts.pop();
            }
        }
        out
    }
}

/// `[package] name = "..."` of a Cargo manifest.
fn cargo_package_name(text: &str) -> Option<String> {
    let value: toml::Value = toml::from_str(text).ok()?;
    value
        .get("package")?
        .get("name")?
        .as_str()
        .map(str::to_owned)
}

/// A Rust file's package root and module path (`src/a/b.rs` and
/// `src/a/b/mod.rs` are `[a, b]`; `src/lib.rs` and `src/main.rs` are `[]`).
fn rust_module(path: &str, roots: &Roots) -> Option<(String, Vec<String>)> {
    let stem = path.strip_suffix(".rs")?;
    let (root, rel) = roots
        .dirs()
        .filter_map(|r| Some((r, under(r, stem)?.strip_prefix("src/")?)))
        .max_by_key(|(r, _)| r.len())?;
    let mut segs: Vec<String> = rel.split('/').map(str::to_owned).collect();
    if segs.last().is_some_and(|s| s == "mod") {
        segs.pop();
    } else if segs == ["lib"] || segs == ["main"] {
        segs.clear();
    }
    Some((root.to_owned(), segs))
}

/// The paths a Rust file names: each `use` tree expanded (across lines,
/// `as` renames dropped), and every `a::b` path in its code (comments,
/// strings, char literals, and `#[cfg(test)] mod` blocks left out).
fn rust_paths(text: &str) -> Vec<String> {
    static RE: OnceLock<(Regex, Regex, Regex, Regex, Regex)> = OnceLock::new();
    let (tests, noise, uses, rename, path) = RE.get_or_init(|| {
        let p = |s: &str| Regex::new(s).expect("a valid pattern");
        (
            p(r"(?s)#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+\s*\{.*"),
            // One pass, so whichever opens first wins (`"//"`, `'"'`).
            p(concat!(
                r"(?s)/\*.*?\*/|//[^\n]*",
                r####"|r###"(?:.*?)"###|r##"(?:.*?)"##|r#"(?:.*?)"#|r"[^"]*""####,
                r#"|"(?:\\.|[^"\\])*""#,
                r"|'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'",
            )),
            p(r"\buse\s+([^;]+);"),
            p(r"\s+as\s+\w+"),
            p(r"\b[A-Za-z_]\w*(?:\s*::\s*[A-Za-z_]\w*)+"),
        )
    });
    let text = tests.replace(text, " ");
    let text = noise.replace_all(&text, " ");
    let mut out = Vec::new();
    for tree in uses.captures_iter(&text) {
        let tree = rename.replace_all(&tree[1], "");
        let compact: String = tree.chars().filter(|c| !c.is_whitespace()).collect();
        out.extend(expand_use(compact.trim_start_matches("::")));
    }
    let code = uses.replace_all(&text, " ");
    for m in path.find_iter(&code) {
        out.push(m.as_str().chars().filter(|c| !c.is_whitespace()).collect());
    }
    out
}

/// `a::{b, c::{d}}` -> `a::b`, `a::c::d`.
fn expand_use(tree: &str) -> Vec<String> {
    let Some(open) = tree.find('{') else {
        return vec![tree.split(" as ").next().unwrap_or(tree).to_owned()];
    };
    let prefix = &tree[..open];
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut current = String::new();
    let mut closed = false;
    for ch in tree[open..].chars() {
        match ch {
            '{' => {
                depth += 1;
                if depth == 1 {
                    continue;
                }
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    parts.push(std::mem::take(&mut current));
                    closed = true;
                    break;
                }
            }
            ',' if depth == 1 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    if !closed {
        // A path before a block (`impl X for a::B {`), not a use tree.
        return vec![prefix.trim_end_matches(':').to_owned()];
    }
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .flat_map(|p| expand_use(&p).into_iter().map(|x| format!("{prefix}{x}")))
        .collect()
}

/// `dir` joined with a relative spec, `.` and `..` folded.
fn normalize(dir: &str, spec: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in spec.split('/') {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn src(files: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), Some((*t).to_owned())))
            .collect()
    }

    #[test]
    fn a_path_is_placed_in_its_package_and_top_level_module() {
        let roots = Roots::of(&src(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            ("web/package.json", "{}"),
            ("crates/core/src/lib.rs", ""),
        ]));
        assert_eq!(roots.dirs().collect::<Vec<_>>(), ["crates/core", "web"]);
        let at = |p: &str| roots.place(p);
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(at("crates/core/src/lib.rs"), pair("core", "(root)"));
        assert_eq!(at("crates/core/src/task.rs"), pair("core", "task"));
        assert_eq!(
            at("crates/core/src/harness/mod.rs"),
            pair("core", "harness")
        );
        assert_eq!(at("crates/core/src/harness/x.rs"), pair("core", "harness"));
        assert_eq!(at("crates/core/tests/it/main.rs"), pair("core", "tests"));
        assert_eq!(at("crates/core/Cargo.toml"), pair("core", "(root)"));
        assert_eq!(at("web/src/index.ts"), pair("web", "(root)"));
        assert_eq!(at("docs/hub/api.md"), pair("docs", "docs"));
        assert_eq!(at("README.md"), pair("(root)", "(root)"));
    }

    #[test]
    fn rust_imports_across_modules_and_crates_become_edges_and_cycles() {
        let model = derive(&src(&[
            ("Cargo.toml", "[workspace]\nmembers = []\n"),
            ("crates/core/Cargo.toml", "[package]\nname = \"fw-core\"\n"),
            ("crates/core/src/lib.rs", "pub mod task;\npub mod store;\n"),
            (
                "crates/core/src/task.rs",
                "use crate::store::{Store, open};\n// use crate::nothing;\nfn f() { let s = \"crate::lies\"; }\n",
            ),
            ("crates/core/src/store.rs", "use super::task::Task;\n"),
            ("crates/hub/Cargo.toml", "[package]\nname = \"fw-hub\"\n"),
            (
                "crates/hub/src/main.rs",
                "use fw_core::task;\nfn main() { fw_core::store::open(); }\n#[cfg(test)]\nmod tests { use fw_core::nope; }\n",
            ),
        ]));
        let ids: Vec<&str> = model.components.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "(root)/(root)",
                "core/(root)",
                "core/store",
                "core/task",
                "hub/(root)"
            ]
        );
        let edges: Vec<(&str, &str)> = model
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            edges,
            [
                ("core/store", "core/task"),
                ("core/task", "core/store"),
                ("hub/(root)", "core/store"),
                ("hub/(root)", "core/task"),
            ]
        );
        assert_eq!(
            model.cycles,
            [vec!["core/store".to_owned(), "core/task".to_owned()]]
        );
        assert_eq!(
            components_of(
                &model,
                &[
                    "crates/hub/src/new_mod.rs".into(),
                    "crates/core/src/task.rs".into()
                ]
            ),
            ["hub/new_mod", "core/task"],
            "a new file is placed by its path"
        );
    }

    #[test]
    fn js_and_python_relative_and_absolute_imports_resolve() {
        let model = derive(&src(&[
            ("app/package.json", "{}"),
            (
                "app/src/index.ts",
                "import { a } from './util/a';\nconst b = require(\"./b\");\n",
            ),
            ("app/src/util/a.ts", "export const a = 1;\n"),
            ("app/src/b.js", "module.exports = 2;\n"),
            ("svc/pyproject.toml", "[project]\nname='svc'\n"),
            ("svc/src/svc/__init__.py", ""),
            (
                "svc/src/svc/api.py",
                "from .db import conn\nfrom svc import models\n",
            ),
            ("svc/src/svc/db.py", "import os\n"),
            ("svc/src/svc/models.py", ""),
        ]));
        let edges: Vec<(&str, &str)> = model
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(edges, [("app/(root)", "app/b"), ("app/(root)", "app/util")]);
        // Python modules under one package directory share a component.
        assert!(
            model
                .components
                .iter()
                .any(|c| c.id == "svc/svc" && c.files == 4)
        );
    }

    #[test]
    fn a_root_package_is_a_layer_and_packages_sharing_a_name_keep_their_paths() {
        let model = derive(&src(&[
            ("Cargo.toml", "[package]\nname = \"tool\"\n"),
            ("src/main.rs", "mod a;\nmod b;\nuse crate::a::run;\n"),
            ("src/a.rs", "use super::b::B;\n"),
            ("src/b.rs", "pub struct B;\n"),
            ("docs/x.md", "x\n"),
            ("apps/web/package.json", "{}"),
            ("apps/web/src/index.js", ""),
            ("tools/web/package.json", "{}"),
            ("tools/web/src/index.js", ""),
            ("site/package.json", "{\"workspaces\": [\"*\"]}"),
        ]));
        let ids: Vec<&str> = model.components.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "(root)/(root)",
                "(root)/a",
                "(root)/b",
                "(root)/docs",
                "(root)/site",
                "apps/web/(root)",
                "tools/web/(root)"
            ]
        );
        let edges: Vec<(&str, &str)> = model
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            edges,
            [("(root)/(root)", "(root)/a"), ("(root)/a", "(root)/b")]
        );
    }

    #[test]
    fn multi_line_use_trees_and_literals_are_read_as_the_compiler_would() {
        let paths = rust_paths(concat!(
            "use crate::{\n    store::Store,\n    lease::{self as l, Lease},\n};\n",
            "fn f() { let q = '\"'; let r = r#\"crate::fake\"#; crate::task::run(); }\n",
            "fn g<'a>(x: &'a str) { let s = \"use crate::nope;\"; }\n",
        ));
        assert_eq!(
            paths,
            [
                "crate::store::Store",
                "crate::lease::self",
                "crate::lease::Lease",
                "crate::task::run"
            ]
        );
    }

    #[test]
    fn a_change_that_closes_an_import_loop_is_drift_and_one_inside_a_loop_is_not() {
        let base = [
            ("Cargo.toml", "[package]\nname = \"t\"\n"),
            ("src/lib.rs", "mod a;\nmod b;\nmod c;\n"),
            ("src/a.rs", "use crate::b::B;\n"),
            ("src/b.rs", "pub struct B;\n"),
            ("src/c.rs", "pub struct C;\n"),
        ];
        let before = derive(&src(&base));
        let mut next = base;
        next[3] = ("src/b.rs", "use crate::a::A;\npub struct B;\n");
        let looped = derive(&src(&next));
        let drift = diff(&before, &looped);
        assert_eq!(drift.added_edges, ["(root)/b -> (root)/a"]);
        assert_eq!(
            drift.new_cycles,
            [vec!["(root)/a".to_owned(), "(root)/b".to_owned()]]
        );
        // A module pulled into the loop joins it: a note, no new cycle.
        let mut again = next;
        again[4] = ("src/c.rs", "use crate::a::A;\n");
        again[2] = ("src/a.rs", "use crate::b::B;\nfn f() { crate::c::g(); }\n");
        let joined = diff(&looped, &derive(&src(&again)));
        assert!(joined.new_cycles.is_empty());
        assert_eq!(joined.joined_cycles, ["(root)/c"]);
        assert!(diff(&looped, &looped).is_empty());
    }

    #[test]
    fn use_trees_expand() {
        assert_eq!(
            expand_use("a::{b,c::{d,e},f}"),
            ["a::b", "a::c::d", "a::c::e", "a::f"]
        );
        assert_eq!(expand_use("a::B{"), ["a::B"]);
        assert_eq!(normalize("a/b", "../c/./d"), "a/c/d");
    }
}
