//! One Cargo build dir per repo, shared by the sessions working in its
//! linked worktrees (part of the build budget).
//!
//! A session the hub starts inside a linked worktree of a Cargo project
//! gets `CARGO_BUILD_BUILD_DIR` naming `<state-dir>/builds/<repo>-<hash>`
//! (cargo 1.91+): its intermediate artifacts go there, its final ones
//! (binaries, `target/debug/<name>`) stay in the worktree's own
//! `target/`, so two worktrees never overwrite each other's binaries.
//! Dependencies are compiled once per repo instead of once per worktree,
//! and the worktrees' `target/` dirs stay small. Cargo's lock on the build
//! dir queues compiles that would touch it at once (it is not held while
//! tests run). The hub owns these dirs: the build sweep reclaims one no
//! process uses ([`crate::sweep`]). A main checkout keeps its own
//! `target/`.

use crate::util::Canonical;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The variable a session gets.
pub const ENV: &str = "CARGO_BUILD_BUILD_DIR";
/// The shared build dirs' parent, in the state dir.
pub const DIR: &str = "builds";

/// The shared build dir for a session working in `cwd`: `Some` when `cwd`
/// is in a linked worktree whose top has a `Cargo.toml`.
pub fn for_cwd(state_dir: &Path, cwd: &Path) -> Option<PathBuf> {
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
    Some(dir_for(state_dir, &common))
}

/// The shared build dir of the repo whose common git dir is `common`:
/// named after its main checkout, keyed by the common dir's path.
pub fn dir_for(state_dir: &Path, common: &Path) -> PathBuf {
    let main = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(common)
    } else {
        common
    };
    let name: String = main
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into())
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
    let hash = Sha256::digest(common.to_string_lossy().as_bytes());
    let key: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    state_dir.join(DIR).join(format!("{name}-{key}"))
}

/// Every shared build dir the hub has handed out.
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
    fn only_a_linked_worktree_of_a_cargo_project_shares_its_repos_build_dir() {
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
        let shared = for_cwd(&state, &one).expect("a linked worktree shares");
        assert_eq!(for_cwd(&state, &two.join("src")), Some(shared.clone()));
        let leaf = shared.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            leaf.starts_with("my_repo-") && leaf.len() == "my_repo-".len() + 12,
            "{leaf}"
        );
        assert_eq!(shared.parent().unwrap(), state.join(DIR));

        // Not a Cargo project: nothing.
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
        assert_eq!(all(&state), vec![shared]);
    }
}
