use crate::util::Canonical;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const ENV: &str = "CARGO_BUILD_BUILD_DIR";
pub const BASEDIRS_ENV: &str = "SCCACHE_BASEDIRS";
pub const DIR: &str = "builds";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shared {
    pub worktree: PathBuf,
    pub dir: PathBuf,
}

impl Shared {
    pub fn env(&self, basedirs: Option<&OsStr>) -> Vec<(String, String)> {
        let mut bases: Vec<PathBuf> = basedirs
            .map(|v| {
                std::env::split_paths(v)
                    .filter(|p| p.is_absolute())
                    .collect()
            })
            .unwrap_or_default();
        for own in [&self.worktree, &self.dir] {
            if !bases.contains(own) {
                bases.push(own.clone());
            }
        }
        let mut env = vec![(ENV.to_owned(), self.dir.to_string_lossy().into_owned())];
        if let Ok(joined) = std::env::join_paths(&bases) {
            env.push((
                BASEDIRS_ENV.to_owned(),
                joined.to_string_lossy().into_owned(),
            ));
        }
        env
    }
}

pub fn for_cwd(state_dir: &Path, cwd: &Path) -> Option<Shared> {
    let answer = |args: &[&str]| -> Option<PathBuf> {
        match crate::git::git_answer(cwd, args) {
            Ok((true, out)) => PathBuf::from(out.trim()).canonical().ok(),
            _ => None,
        }
    };
    let top = answer(&["rev-parse", "--show-toplevel"])?;
    let git_dir = answer(&["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let common = crate::git::common_dir(cwd).ok()?;
    if git_dir == common || !top.join("Cargo.toml").is_file() {
        return None;
    }
    let dir = dir_for(state_dir, &top);
    Some(Shared { worktree: top, dir })
}

pub fn dir_for(state_dir: &Path, worktree: &Path) -> PathBuf {
    let name: String = worktree
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "worktree".into())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let hash = Sha256::digest(worktree.to_string_lossy().as_bytes());
    let key: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    state_dir.join(DIR).join(format!("{name}-{key}"))
}

pub fn forget(state_dir: &Path, worktree: &Path) -> Option<String> {
    let dir = dir_for(state_dir, worktree);
    if !dir.is_dir() {
        return None;
    }
    Some(match std::fs::remove_dir_all(&dir) {
        Ok(()) => format!("deleted its build dir {}", dir.display()),
        Err(e) => format!("kept its build dir {}: {e}", dir.display()),
    })
}

pub fn all(state_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(state_dir.join(DIR)) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn each_linked_worktree_of_a_cargo_project_gets_a_build_dir_of_its_own() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let main = root.path().join("my repo");
        std::fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::write(main.join("src/lib.rs"), "").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "c"]);
        let one = root.path().join("wt1");
        let two = root.path().join("wt2");
        for wt in [&one, &two] {
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &wt.file_name().unwrap().to_string_lossy(),
                    wt.to_str().unwrap(),
                ],
            );
        }
        assert_eq!(
            for_cwd(&state, &main),
            None,
            "a main checkout keeps its own"
        );
        let found = for_cwd(&state, &one).expect("a linked worktree gets one");
        assert_eq!(for_cwd(&state, &one.join("src")), Some(found.clone()));
        assert_eq!(found.worktree, one.canonical().unwrap());
        let shared = found.dir.clone();
        let other = for_cwd(&state, &two).expect("so does its sibling").dir;
        assert_ne!(
            shared, other,
            "cargo judges freshness by mtime, so two checkouts never share one"
        );
        let leaf = shared.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            leaf.starts_with("wt1-") && leaf.len() == "wt1-".len() + 12,
            "{leaf}"
        );
        assert_eq!(shared.parent().unwrap(), state.join(DIR));

        let plain = root.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        git(&plain, &["init", "-q", "-b", "main"]);
        std::fs::write(plain.join("f"), "x").unwrap();
        git(&plain, &["add", "."]);
        git(&plain, &["commit", "-q", "-m", "c"]);
        let pw = root.path().join("pw");
        git(
            &plain,
            &["worktree", "add", "-q", "-b", "pw", pw.to_str().unwrap()],
        );
        assert_eq!(for_cwd(&state, &pw), None);
        assert_eq!(for_cwd(&state, root.path()), None, "outside any repo");

        std::fs::create_dir_all(&shared).unwrap();
        assert_eq!(all(&state), vec![shared.clone()]);
        let top = one.canonical().unwrap();
        assert!(forget(&state, &top).is_some_and(|s| s.starts_with("deleted")));
        assert!(!shared.exists());
        assert_eq!(forget(&state, &top), None, "nothing left to delete");
    }

    #[test]
    fn sccache_learns_both_paths_that_differ_between_worktrees() {
        let shared = Shared {
            worktree: PathBuf::from("/code/repo.worktrees/a"),
            dir: PathBuf::from("/state/builds/a-0123456789ab"),
        };
        let both = "/code/repo.worktrees/a:/state/builds/a-0123456789ab";
        assert_eq!(
            shared.env(None),
            vec![
                (ENV.to_owned(), "/state/builds/a-0123456789ab".to_owned()),
                (BASEDIRS_ENV.to_owned(), both.to_owned()),
            ]
        );
        let kept = shared.env(Some(OsStr::new("/code:relative:/code/repo.worktrees/a")));
        assert_eq!(
            kept[1].1, "/code:/code/repo.worktrees/a:/state/builds/a-0123456789ab",
            "the operator's own dirs stay first; relative entries and duplicates drop"
        );
    }
}
