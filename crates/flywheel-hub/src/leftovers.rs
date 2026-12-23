use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

pub const MAX_LEFTOVERS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leftover {
    pub path: String,
    pub stamp: String,
}

pub fn unchanged(dir: &Path, known: &[Leftover], untracked: &[String]) -> Vec<Leftover> {
    let there: HashSet<&str> = untracked.iter().map(String::as_str).collect();
    known
        .iter()
        .filter(|l| there.contains(l.path.as_str()))
        .filter(|l| stamp(dir, &l.path).is_some_and(|now| now == l.stamp))
        .cloned()
        .collect()
}

pub fn after_run(
    dir: &Path,
    before: &[String],
    known: &[Leftover],
    after: &[String],
) -> Vec<Leftover> {
    let known: HashSet<&str> = known.iter().map(|l| l.path.as_str()).collect();
    let theirs: HashSet<&str> = before
        .iter()
        .map(String::as_str)
        .filter(|p| !known.contains(p))
        .collect();
    let made: Vec<Leftover> = after
        .iter()
        .filter(|p| !theirs.contains(p.as_str()))
        .filter_map(|p| {
            Some(Leftover {
                path: p.clone(),
                stamp: stamp(dir, p)?,
            })
        })
        .take(MAX_LEFTOVERS + 1)
        .collect();
    if made.len() > MAX_LEFTOVERS {
        return Vec::new();
    }
    made
}

fn stamp(dir: &Path, path: &str) -> Option<String> {
    if path.ends_with('/') {
        return None;
    }
    let meta = std::fs::symlink_metadata(dir.join(path)).ok()?;
    if meta.is_dir() {
        return None;
    }
    Some(stamp_of(&meta))
}

#[cfg(unix)]
fn stamp_of(meta: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{:x}.{:x}.{:x}.{}.{}.{}.{}",
        meta.ino(),
        meta.mode(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

#[cfg(not(unix))]
fn stamp_of(meta: &std::fs::Metadata) -> String {
    format!("{:x}.{:?}", meta.len(), meta.modified().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    fn named(left: &[Leftover]) -> Vec<&str> {
        left.iter().map(|l| l.path.as_str()).collect()
    }

    #[test]
    fn only_what_a_run_created_is_its_own_until_someone_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("agent.py"), "wip\n").unwrap();
        let before = paths(&["agent.py"]);
        std::fs::write(root.join("cache.pyc"), "one").unwrap();
        std::fs::write(root.join("agent.py"), "touched by the run\n").unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        let after = paths(&["agent.py", "cache.pyc", "nested/", "gone"]);
        let made = after_run(root, &before, &[], &after);
        assert_eq!(named(&made), ["cache.pyc"]);
        assert_eq!(unchanged(root, &made, &after), made);

        std::fs::write(root.join("cache.pyc"), "two").unwrap();
        assert!(unchanged(root, &made, &after).is_empty());
        let again = after_run(root, &after, &made, &after);
        assert_eq!(
            named(&again),
            ["cache.pyc"],
            "its own file, rewritten by it"
        );
        assert!(
            after_run(root, &after, &[], &after).is_empty(),
            "a file rewritten by someone else before the run stays theirs"
        );
        assert!(unchanged(root, &again, &[]).is_empty(), "committed since");
    }

    #[test]
    fn a_run_that_leaves_too_much_claims_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..=MAX_LEFTOVERS).map(|n| format!("f{n}")).collect();
        for name in &names {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        assert!(after_run(dir.path(), &[], &[], &names).is_empty());
        assert_eq!(
            after_run(dir.path(), &[], &[], &names[1..]).len(),
            MAX_LEFTOVERS
        );
    }
}
