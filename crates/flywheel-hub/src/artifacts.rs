use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_LISTED: usize = 500;
const MAX_DEPTH: usize = 8;
const MEASURE_DEPTH: usize = 64;
const MAX_STAMP_BYTES: usize = 256;
pub const REMOVED_STAMP: &str = ".removed";
pub const SCRATCH_DIR: &str = "scratch";
pub const SCRATCH_ENV: &str = "FLYWHEEL_SCRATCH";
const WIPING_PREFIX: &str = ".scratch-wiped-";
pub const MEASURE_EVERY: Duration = Duration::from_secs(10 * 60);
pub const DEFAULT_WARN_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Artifact {
    pub path: String,
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub dir: PathBuf,
    pub files: Vec<Artifact>,
    pub count: usize,
    pub bytes: u64,
    pub truncated: bool,
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn list(dir: &Path) -> Listing {
    let mut files = Vec::new();
    walk(dir, dir, 0, &mut files);
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    let count = files.len();
    let bytes = files.iter().map(|f| f.size).sum();
    files.truncate(MAX_LISTED);
    Listing {
        dir: dir.to_path_buf(),
        truncated: count > files.len(),
        files,
        count,
        bytes,
    }
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<Artifact>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') || (depth == 0 && name == SCRATCH_DIR) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                walk(root, &path, depth + 1, out);
            }
        } else if meta.is_file() {
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            out.push(Artifact {
                path: rel.to_string_lossy().into_owned(),
                size: meta.len(),
                modified: meta.modified().map_or(0, millis),
            });
        }
    }
}

pub fn mark_removed(state_dir: &Path, id: &str, name: &str) {
    let dir = crate::reports::artifacts_dir(state_dir, id);
    if dir.is_dir()
        && let Err(e) = std::fs::write(dir.join(REMOVED_STAMP), name.as_bytes())
    {
        eprintln!("fw hub: artifacts of {id}: not stamped removed: {e}");
    }
}

fn is_session_id(name: &str) -> bool {
    name.len() == 32
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn scratch_dir(artifacts: &Path) -> PathBuf {
    artifacts.join(SCRATCH_DIR)
}

pub fn ensure_scratch(artifacts: &Path) -> std::io::Result<PathBuf> {
    let dir = scratch_dir(artifacts);
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::other(format!(
            "{} is a symlink",
            dir.display()
        )));
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    Ok(dir)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Size {
    pub bytes: u64,
    pub files: u64,
    pub scratch_bytes: u64,
    pub newest: i64,
}

fn add_tree(dir: &Path, depth: usize, into: &mut Size) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        into.newest = into.newest.max(meta.modified().map_or(0, millis));
        if kind.is_dir() {
            if depth < MEASURE_DEPTH {
                add_tree(&entry.path(), depth + 1, into);
            }
        } else if kind.is_file() {
            into.bytes += meta.len();
            into.files += 1;
        }
    }
}

pub fn measure(dir: &Path) -> Size {
    let mut size = Size::default();
    add_tree(dir, 0, &mut size);
    let scratch = scratch_dir(dir);
    if std::fs::symlink_metadata(&scratch).is_ok_and(|m| m.is_dir()) {
        let mut inner = Size::default();
        add_tree(&scratch, 1, &mut inner);
        size.scratch_bytes = inner.bytes;
    }
    size
}

pub fn detach_scratch(artifacts: &Path) -> std::io::Result<Option<PathBuf>> {
    let scratch = scratch_dir(artifacts);
    let Ok(meta) = std::fs::symlink_metadata(&scratch) else {
        return Ok(None);
    };
    if !meta.is_dir() {
        std::fs::remove_file(&scratch)?;
        return Ok(None);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let parked = artifacts.join(format!("{WIPING_PREFIX}{nanos}"));
    std::fs::rename(&scratch, &parked)?;
    Ok(Some(parked))
}

pub fn delete_detached(parked: &Path) -> std::io::Result<u64> {
    let mut freed = Size::default();
    add_tree(parked, 1, &mut freed);
    std::fs::remove_dir_all(parked)?;
    Ok(freed.bytes)
}

pub fn wipe_scratch(artifacts: &Path) -> std::io::Result<u64> {
    match detach_scratch(artifacts)? {
        Some(parked) => delete_detached(&parked),
        None => Ok(0),
    }
}

pub fn finish_wipes(state_dir: &Path) {
    for id in session_dirs(state_dir) {
        let dir = crate::reports::artifacts_dir(state_dir, &id);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let parked = entry
                .file_name()
                .to_string_lossy()
                .starts_with(WIPING_PREFIX)
                && entry.file_type().is_ok_and(|t| t.is_dir());
            if parked && let Err(e) = std::fs::remove_dir_all(entry.path()) {
                eprintln!("fw hub: scratch of {id}: not wiped: {e}");
            }
        }
    }
}

pub fn session_dirs(state_dir: &Path) -> Vec<String> {
    let root = state_dir.join(crate::reports::ARTIFACTS_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| is_session_id(name))
        .collect();
    ids.sort();
    ids
}

pub fn removed_name(dir: &Path) -> Option<String> {
    let mut raw = std::fs::read(dir.join(REMOVED_STAMP)).ok()?;
    raw.truncate(MAX_STAMP_BYTES);
    let name = String::from_utf8_lossy(&raw).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Held {
    Live,
    Removed,
    Orphan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirInfo {
    pub id: String,
    pub name: Option<String>,
    pub held: Held,
    #[serde(flatten)]
    pub size: Size,
    pub warn: bool,
}

#[derive(Debug, Default)]
pub struct Sizes {
    inner: Mutex<(HashMap<String, Size>, Option<i64>)>,
}

impl Sizes {
    pub fn get(&self, id: &str) -> Option<Size> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .get(id)
            .copied()
    }

    pub fn snapshot(&self) -> (HashMap<String, Size>, Option<i64>) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn replace(&self, sizes: HashMap<String, Size>, at: i64) -> HashMap<String, Size> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.1 = Some(at);
        std::mem::replace(&mut inner.0, sizes)
    }

    pub fn set(&self, id: &str, size: Option<Size>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match size {
            Some(size) => inner.0.insert(id.to_owned(), size),
            None => inner.0.remove(id),
        };
    }
}

pub fn measure_all(state_dir: &Path) -> HashMap<String, Size> {
    session_dirs(state_dir)
        .into_iter()
        .map(|id| {
            let size = measure(&crate::reports::artifacts_dir(state_dir, &id));
            (id, size)
        })
        .collect()
}

pub fn now_millis() -> i64 {
    millis(SystemTime::now())
}

pub fn crossed(old: &HashMap<String, Size>, new: &HashMap<String, Size>, warn: u64) -> Vec<String> {
    let mut ids: Vec<String> = new
        .iter()
        .filter(|(id, size)| {
            size.bytes > warn && old.get(*id).is_none_or(|before| before.bytes <= warn)
        })
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "0123456789abcdef0123456789abcdef";
    const B: &str = "fedcba9876543210fedcba9876543210";

    fn set_old(path: &Path, age: Duration) {
        let when = SystemTime::now() - age;
        std::fs::File::options()
            .write(true)
            .open(path)
            .or_else(|_| std::fs::File::open(path))
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[test]
    fn a_listing_is_newest_first_and_skips_dot_files_and_scratch() {
        let state = tempfile::tempdir().unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("review.md"), "abc").unwrap();
        std::fs::write(dir.join("notes/log.txt"), "hello").unwrap();
        std::fs::write(dir.join(REMOVED_STAMP), "").unwrap();
        let scratch = ensure_scratch(&dir).unwrap();
        std::fs::write(scratch.join("db.bin"), "0123456789").unwrap();
        set_old(&dir.join("review.md"), Duration::from_secs(60));
        let listing = list(&dir);
        let paths: Vec<&str> = listing.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["notes/log.txt", "review.md"]);
        assert_eq!(
            (listing.count, listing.bytes, listing.truncated),
            (2, 8, false)
        );
        assert!(list(&state.path().join("missing")).files.is_empty());
    }

    #[test]
    fn a_measure_counts_everything_and_names_the_scratch_share() {
        let state = tempfile::tempdir().unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::write(dir.join("review.md"), "abc").unwrap();
        std::fs::create_dir_all(dir.join(".venv/lib")).unwrap();
        std::fs::write(dir.join(".venv/lib/x.py"), "12").unwrap();
        let scratch = ensure_scratch(&dir).unwrap();
        std::fs::create_dir_all(scratch.join("ch/data")).unwrap();
        std::fs::write(scratch.join("ch/data/part"), "0123456789").unwrap();
        let size = measure(&dir);
        assert_eq!((size.bytes, size.files, size.scratch_bytes), (15, 3, 10));
        assert!(size.newest > 0);
        assert_eq!(measure(&state.path().join("missing")), Size::default());
    }

    #[test]
    fn wiping_scratch_frees_it_and_keeps_the_paperwork() {
        let state = tempfile::tempdir().unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::write(dir.join("HANDOVER.txt"), "keep").unwrap();
        assert_eq!(wipe_scratch(&dir).unwrap(), 0, "no scratch is no error");
        let scratch = ensure_scratch(&dir).unwrap();
        std::fs::create_dir_all(scratch.join("venv")).unwrap();
        std::fs::write(scratch.join("venv/a"), "12345").unwrap();
        assert_eq!(wipe_scratch(&dir).unwrap(), 5);
        assert!(!scratch.exists());
        assert!(dir.join("HANDOVER.txt").exists());
        let scratch = ensure_scratch(&dir).unwrap();
        std::fs::write(scratch.join("db"), "x").unwrap();
        let parked = detach_scratch(&dir).unwrap().unwrap();
        let fresh = ensure_scratch(&dir).unwrap();
        assert!(
            fresh.is_dir() && !fresh.join("db").exists(),
            "a relaunch gets a new one"
        );
        finish_wipes(state.path());
        assert!(!parked.exists() && fresh.is_dir() && dir.join("HANDOVER.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_never_followed_measured_or_wiped_through() {
        let state = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.md"), "x").unwrap();
        let root = state.path().join(crate::reports::ARTIFACTS_DIR);
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(B)).unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.join("out")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.join(SCRATCH_DIR)).unwrap();
        assert!(
            list(&dir).files.is_empty(),
            "a link is not listed or walked"
        );
        assert_eq!(measure(&dir).bytes, 0);
        assert_eq!(
            session_dirs(state.path()),
            [A],
            "a linked dir is no session dir"
        );
        assert!(ensure_scratch(&dir).is_err());
        wipe_scratch(&dir).unwrap();
        assert!(
            outside.path().join("keep.md").exists(),
            "nothing outside is touched"
        );
    }

    #[test]
    fn a_removed_stamp_names_the_session_and_crossings_are_new_only() {
        let state = tempfile::tempdir().unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        assert_eq!(removed_name(&dir), None);
        mark_removed(state.path(), A, "claude 7");
        assert_eq!(removed_name(&dir).as_deref(), Some("claude 7"));
        let big = |bytes| Size {
            bytes,
            ..Size::default()
        };
        let old = HashMap::from([(A.to_owned(), big(20)), (B.to_owned(), big(5))]);
        let new = HashMap::from([(A.to_owned(), big(30)), (B.to_owned(), big(11))]);
        assert_eq!(crossed(&old, &new, 10), [B]);
    }
}
