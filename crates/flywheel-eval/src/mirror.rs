use std::path::Path;

use crate::git::{self, GitError};

pub const MIRROR_BRANCH: &str = "eval/base";

pub fn base_mirror(
    repo: &Path,
    base: &str,
    pin: Option<&str>,
    dest: &Path,
) -> Result<(), GitError> {
    let fs_error = |what: &str, path: &Path, e: std::io::Error| GitError {
        args: what.into(),
        dir: path.display().to_string(),
        detail: e.to_string(),
    };
    let parent = dest.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(parent).map_err(|e| fs_error("mkdir", parent, e))?;
    let lock_path = dest.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| fs_error("open", &lock_path, e))?;
    lock.lock().map_err(|e| fs_error("lock", &lock_path, e))?;
    build_mirror(repo, base, pin, dest)
}

fn build_mirror(repo: &Path, base: &str, pin: Option<&str>, dest: &Path) -> Result<(), GitError> {
    if dest.join(".git").exists()
        && git::rev_parse(dest, MIRROR_BRANCH).ok().as_deref() == Some(base)
    {
        return Ok(());
    }
    if dest.exists() {
        let _ = std::fs::remove_dir_all(dest);
    }
    std::fs::create_dir_all(dest).map_err(|e| GitError {
        args: "mkdir".into(),
        dir: dest.display().to_string(),
        detail: e.to_string(),
    })?;
    git::run(dest, &["init", "--quiet", "-b", "eval/init"])?;
    let temp = format!("refs/flywheel/eval-fetch/{}", &base[..base.len().min(12)]);
    let source_ref = match pin {
        Some(pin) => pin.to_owned(),
        None => {
            git::update_ref(repo, &temp, base)?;
            temp.clone()
        }
    };
    let fetched = git::run(
        dest,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            &repo.display().to_string(),
            &format!("{source_ref}:refs/heads/{MIRROR_BRANCH}"),
        ],
    );
    if pin.is_none() {
        let _ = git::run(repo, &["update-ref", "-d", &temp]);
    }
    fetched?;
    git::run(dest, &["checkout", "--quiet", "--force", MIRROR_BRANCH])?;
    Ok(())
}

pub fn future_free(dir: &Path, base: &str) -> Result<bool, GitError> {
    let beyond = git::run(dir, &["rev-list", "--all", "--not", base])?;
    Ok(beyond.trim().is_empty())
}

pub fn trial_clone(mirror: &Path, dest: &Path) -> Result<(), GitError> {
    if dest.exists() {
        let _ = std::fs::remove_dir_all(dest);
    }
    let parent = dest.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(parent).map_err(|e| GitError {
        args: "mkdir".into(),
        dir: parent.display().to_string(),
        detail: e.to_string(),
    })?;
    git::run(
        parent,
        &[
            "clone",
            "--quiet",
            "--local",
            "--no-tags",
            "--branch",
            MIRROR_BRANCH,
            &mirror.display().to_string(),
            &dest.display().to_string(),
        ],
    )?;
    git::run(dest, &["remote", "remove", "origin"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    #[test]
    fn a_mirror_holds_the_base_and_its_past_only() {
        let repo = TempRepo::new();
        let old = repo.commit("old", &[("f", "1")]);
        let base = repo.commit("base", &[("f", "2")]);
        let future = repo.commit("future answer", &[("f", "3")]);
        repo.git(&["tag", "v-future", &future]);
        let dir = tempfile::tempdir().unwrap();
        let mirror = dir.path().join("mirror");
        base_mirror(repo.path(), &base, None, &mirror).unwrap();
        assert!(future_free(&mirror, &base).unwrap());
        assert!(git::ok(&mirror, &["cat-file", "-e", &old]));
        assert!(
            !git::ok(&mirror, &["cat-file", "-e", &future]),
            "no future objects"
        );
        assert!(
            git::run(repo.path(), &["for-each-ref", "refs/flywheel"])
                .unwrap()
                .is_empty()
        );
        base_mirror(repo.path(), &base, None, &mirror).unwrap();
        let trial = dir.path().join("trial");
        trial_clone(&mirror, &trial).unwrap();
        assert_eq!(git::rev_parse(&trial, "HEAD").unwrap(), base);
        assert!(git::run(&trial, &["remote"]).unwrap().is_empty());
        assert!(future_free(&trial, &base).unwrap());
        assert!(!future_free(repo.path(), &base).unwrap());
    }

    #[test]
    fn parallel_trials_of_one_task_share_one_mirror() {
        let repo = TempRepo::new();
        repo.commit("old", &[("f", "1")]);
        let base = repo.commit("base", &[("f", "2")]);
        let dir = tempfile::tempdir().unwrap();
        let mirror = dir.path().join("mirrors/task-base");
        let path = repo.path().to_owned();
        std::thread::scope(|s| {
            let runs: Vec<_> = (0..4)
                .map(|_| s.spawn(|| base_mirror(&path, &base, None, &mirror)))
                .collect();
            for run in runs {
                run.join().unwrap().unwrap();
            }
        });
        assert_eq!(git::rev_parse(&mirror, MIRROR_BRANCH).unwrap(), base);
    }
}
