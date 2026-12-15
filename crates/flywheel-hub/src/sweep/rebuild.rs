use super::Kind;
use std::path::{Path, PathBuf};

pub const EVAL_CACHE_LOCK: &str = "validate.lock";
pub const SCRATCH_LEFTOVER_PREFIX: &str = ".scratch-wiped-";
const MAX_DEPTH: usize = 8;
const GO_MAX_DEPTH: usize = 16;

fn is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

pub fn tagged(dir: &Path) -> bool {
    is_file(&dir.join("CACHEDIR.TAG"))
        && std::fs::read_to_string(dir.join("CACHEDIR.TAG"))
            .is_ok_and(|t| t.starts_with(super::CACHEDIR_SIGNATURE))
}

pub fn kind_of(dir: &Path) -> Option<Kind> {
    let cargo_layout = is_dir(&dir.join("debug")) || is_dir(&dir.join("release"));
    if is_file(&dir.join(".rustc_info.json")) || (tagged(dir) && cargo_layout) {
        return Some(Kind::CargoTarget);
    }
    if tagged(dir) {
        return Some(Kind::TaggedCache);
    }
    if dir.file_name().is_some_and(|n| n == "node_modules") {
        return Some(Kind::NodeModules);
    }
    if is_file(&dir.join("pyvenv.cfg")) {
        return Some(Kind::PythonVenv);
    }
    if go_mod_cache(dir) {
        return Some(Kind::GoModules);
    }
    None
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name().is_some_and(|n| n == name)
}

fn entries(dir: &Path) -> Option<Vec<(PathBuf, bool)>> {
    let read = std::fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for entry in read {
        let entry = entry.ok()?;
        let dir = entry.file_type().ok()?.is_dir();
        out.push((entry.path(), dir));
    }
    Some(out)
}

fn has_version_dir(dir: &Path, depth: usize) -> bool {
    if depth > GO_MAX_DEPTH {
        return false;
    }
    entries(dir).is_some_and(|children| {
        children
            .iter()
            .filter(|(_, d)| *d)
            .any(|(p, _)| named(p, "@v") || has_version_dir(p, depth + 1))
    })
}

fn module_version(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split_once('@'))
        .is_some_and(|(name, version)| !name.is_empty() && !version.is_empty())
}

fn module_tree(dir: &Path, depth: usize) -> bool {
    if depth > GO_MAX_DEPTH {
        return false;
    }
    match entries(dir) {
        Some(children) if !children.is_empty() => children
            .iter()
            .all(|(p, d)| *d && (module_version(p) || module_tree(p, depth + 1))),
        _ => false,
    }
}

fn go_mod_cache(dir: &Path) -> bool {
    let download = dir.join("cache").join("download");
    if !is_dir(&download) {
        return false;
    }
    if named(dir, "mod") && dir.parent().is_some_and(|p| named(p, "pkg")) {
        return true;
    }
    if !has_version_dir(&download, 0) {
        return false;
    }
    entries(dir).is_some_and(|children| {
        children
            .iter()
            .all(|(p, d)| *d && (named(p, "cache") || module_tree(p, 0)))
    })
}

pub fn in_artifacts(root: &Path) -> Vec<(PathBuf, Kind)> {
    let mut found = Vec::new();
    if crate::artifacts::real_dir(root).is_err() {
        return found;
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = entry.path();
            let leftover = depth == 0
                && entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(SCRATCH_LEFTOVER_PREFIX);
            if leftover {
                found.push((path, Kind::ScratchLeftover));
            } else if let Some(kind) = kind_of(&path) {
                found.push((path, kind));
            } else if depth + 1 < MAX_DEPTH {
                stack.push((path, depth + 1));
            }
        }
    }
    found.sort();
    found
}

fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    if !is_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

pub fn in_eval_cache(cache: &Path) -> Vec<(PathBuf, Kind)> {
    let mut found: Vec<(PathBuf, Kind)> = child_dirs(&cache.join("target"))
        .into_iter()
        .map(|d| (d, Kind::EvalTarget))
        .collect();
    for set in child_dirs(&cache.join("validate")) {
        found.extend(
            child_dirs(&set)
                .into_iter()
                .map(|d| (d, Kind::EvalValidate)),
        );
    }
    found
}

pub fn eval_caches(flywheel_home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = flywheel_home else {
        return Vec::new();
    };
    child_dirs(&home.join("projects"))
        .into_iter()
        .map(|p| p.join("evals").join("cache"))
        .filter(|c| is_dir(c))
        .collect()
}

pub fn eval_lock(cache: &Path, create: bool) -> Result<Option<std::fs::File>, String> {
    let path = cache.join(EVAL_CACHE_LOCK);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "an eval holds {} (fw eval set validate is running)",
            path.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}
