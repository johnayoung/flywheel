use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_LISTED: usize = 500;
const MAX_DEPTH: usize = 8;
pub const REMOVED_STAMP: &str = ".removed";
pub const KEEP_AFTER_REMOVAL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub const PRUNE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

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
        if entry.file_name().to_string_lossy().starts_with('.') {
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

pub fn mark_removed(state_dir: &Path, id: &str) {
    let dir = crate::reports::artifacts_dir(state_dir, id);
    if dir.is_dir()
        && let Err(e) = std::fs::write(dir.join(REMOVED_STAMP), b"")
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

fn newest_anywhere(dir: &Path, depth: usize) -> Option<i64> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut newest: Option<i64> = None;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let at = if meta.is_dir() {
            if depth >= 64 {
                continue;
            }
            newest_anywhere(&entry.path(), depth + 1)
        } else {
            meta.modified().ok().map(millis)
        };
        newest = newest.max(at);
    }
    newest
}

fn last_used(dir: &Path) -> Option<SystemTime> {
    if let Ok(stamp) = std::fs::metadata(dir.join(REMOVED_STAMP)) {
        return stamp.modified().ok();
    }
    let newest = newest_anywhere(dir, 0);
    let own = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
    match (newest, own) {
        (Some(ms), Some(own)) => {
            Some(own.max(UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0))))
        }
        (None, own) => own,
        (Some(ms), None) => {
            Some(UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
        }
    }
}

pub fn prune(
    state_dir: &Path,
    exists: &dyn Fn(&str) -> bool,
    now: SystemTime,
    keep: Duration,
) -> Vec<String> {
    let root = state_dir.join(crate::reports::ARTIFACTS_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut pruned = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir || !is_session_id(&name) || exists(&name) {
            continue;
        }
        let dir = entry.path();
        let old = last_used(&dir)
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > keep);
        if !old {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => pruned.push(name),
            Err(e) => eprintln!("fw hub: artifacts of {name}: not pruned: {e}"),
        }
    }
    pruned
}

pub fn spawn_pruner(hub: &std::sync::Arc<crate::hub::Hub>) {
    let weak = std::sync::Arc::downgrade(hub);
    let _ = std::thread::Builder::new()
        .name("hub-artifacts".into())
        .spawn(move || {
            loop {
                let Some(hub) = weak.upgrade() else {
                    break;
                };
                let exists = |id: &str| hub.store().session(id).is_ok();
                let pruned = prune(
                    hub.state_dir(),
                    &exists,
                    SystemTime::now(),
                    KEEP_AFTER_REMOVAL,
                );
                if !pruned.is_empty() {
                    hub.log_hub_event(
                        "artifacts.pruned",
                        None,
                        serde_json::json!({ "sessions": pruned }),
                    );
                }
                drop(hub);
                std::thread::sleep(PRUNE_EVERY);
            }
        });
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
    fn a_listing_is_newest_first_and_skips_dot_files() {
        let state = tempfile::tempdir().unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("review.md"), "abc").unwrap();
        std::fs::write(dir.join("notes/log.txt"), "hello").unwrap();
        std::fs::write(dir.join(REMOVED_STAMP), "").unwrap();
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
    fn only_old_dirs_of_gone_sessions_are_pruned() {
        let state = tempfile::tempdir().unwrap();
        let month = Duration::from_secs(31 * 24 * 60 * 60);
        for id in [A, B] {
            let dir = crate::reports::ensure_artifacts_dir(state.path(), id).unwrap();
            std::fs::write(dir.join("x.md"), "x").unwrap();
            mark_removed(state.path(), id);
        }
        set_old(
            &crate::reports::artifacts_dir(state.path(), A).join(REMOVED_STAMP),
            month,
        );
        let live = "11111111111111111111111111111111";
        let dir = crate::reports::ensure_artifacts_dir(state.path(), live).unwrap();
        std::fs::write(dir.join("old.md"), "x").unwrap();
        set_old(&dir.join("old.md"), month);
        let archive = state
            .path()
            .join(crate::reports::ARTIFACTS_DIR)
            .join("_archive");
        std::fs::create_dir_all(&archive).unwrap();
        set_old(&archive, month);

        let exists = |id: &str| id == live;
        let pruned = prune(state.path(), &exists, SystemTime::now(), KEEP_AFTER_REMOVAL);
        assert_eq!(pruned, [A]);
        assert!(!crate::reports::artifacts_dir(state.path(), A).exists());
        assert!(crate::reports::artifacts_dir(state.path(), B).exists());
        assert!(crate::reports::artifacts_dir(state.path(), live).exists());
        assert!(archive.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_never_followed_or_pruned_through() {
        let state = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.md"), "x").unwrap();
        let month = Duration::from_secs(31 * 24 * 60 * 60);
        let root = state.path().join(crate::reports::ARTIFACTS_DIR);
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(B)).unwrap();
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.join("out")).unwrap();
        std::fs::write(dir.join(REMOVED_STAMP), "").unwrap();
        set_old(&dir.join(REMOVED_STAMP), month);
        assert!(
            list(&dir).files.is_empty(),
            "a link is not listed or walked"
        );
        let none = |_: &str| false;
        assert_eq!(
            prune(state.path(), &none, SystemTime::now(), KEEP_AFTER_REMOVAL),
            [A]
        );
        assert!(root.join(B).exists(), "the link is left alone");
        assert!(
            outside.path().join("keep.md").exists(),
            "nothing outside is touched"
        );
    }

    #[test]
    fn an_orphan_written_only_in_a_dot_dir_is_young() {
        let state = tempfile::tempdir().unwrap();
        let month = Duration::from_secs(31 * 24 * 60 * 60);
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::write(dir.join("old.md"), "x").unwrap();
        set_old(&dir.join("old.md"), month);
        std::fs::create_dir_all(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/fresh"), "x").unwrap();
        set_old(&dir, month);
        let none = |_: &str| false;
        assert!(prune(state.path(), &none, SystemTime::now(), KEEP_AFTER_REMOVAL).is_empty());
    }

    #[test]
    fn an_unstamped_orphan_ages_by_its_newest_file() {
        let state = tempfile::tempdir().unwrap();
        let month = Duration::from_secs(31 * 24 * 60 * 60);
        let dir = crate::reports::ensure_artifacts_dir(state.path(), A).unwrap();
        std::fs::write(dir.join("old.md"), "x").unwrap();
        std::fs::write(dir.join("new.md"), "x").unwrap();
        set_old(&dir.join("old.md"), month);
        set_old(&dir, month);
        let none = |_: &str| false;
        assert!(prune(state.path(), &none, SystemTime::now(), KEEP_AFTER_REMOVAL).is_empty());
        set_old(&dir.join("new.md"), month);
        assert_eq!(
            prune(state.path(), &none, SystemTime::now(), KEEP_AFTER_REMOVAL),
            [A]
        );
    }
}
