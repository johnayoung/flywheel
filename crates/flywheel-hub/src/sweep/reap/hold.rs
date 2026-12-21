use super::{Reason, git_dir};
use crate::git::WorktreeRef;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub const LOCK_REASON: &str = "flywheel worktree reaper";

static HELD: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn held() -> std::sync::MutexGuard<'static, BTreeSet<PathBuf>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn mark() -> String {
    format!("{LOCK_REASON} pid {}", std::process::id())
}

fn owner(text: &str) -> Option<u32> {
    text.trim()
        .strip_prefix(LOCK_REASON)?
        .strip_prefix(" pid ")?
        .parse()
        .ok()
}

fn stale(admin: &Path, text: &str) -> Option<bool> {
    let pid = owner(text)?;
    Some(if pid == std::process::id() {
        !held().contains(admin)
    } else {
        !crate::daemon::process_alive(pid)
    })
}

fn head_lock(admin: &Path) -> PathBuf {
    admin.join("HEAD.lock")
}

fn drop_head_lock(admin: &Path, text: &str) -> Result<(), String> {
    let lock = head_lock(admin);
    match std::fs::read_to_string(&lock) {
        Ok(found) if found == text => std::fs::remove_file(&lock)
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .map_err(|e| format!("{}: {e}", lock.display())),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", lock.display())),
    }
}

fn unlock(repo: &Path, path: &Path) -> Result<(), String> {
    match crate::git::git_answer(repo, &["worktree", "unlock", &path.to_string_lossy()]) {
        Ok((true, _)) => Ok(()),
        Ok((false, _)) => Err(format!("git worktree unlock {} failed", path.display())),
        Err(e) => Err(format!("git: {e}")),
    }
}

pub fn recover(repo: &Path, path: &Path) -> Result<(), String> {
    let Some(admin) = git_dir(path) else {
        return Ok(());
    };
    let marked = head_lock(&admin);
    if let Ok(text) = std::fs::read_to_string(&marked)
        && stale(&admin, &text) == Some(true)
    {
        drop_head_lock(&admin, &text)?;
    }
    let Ok(text) = std::fs::read_to_string(admin.join("locked")) else {
        return Ok(());
    };
    if stale(&admin, &text) == Some(true) {
        unlock(repo, path)?;
    }
    Ok(())
}

pub struct Hold {
    repo: PathBuf,
    path: PathBuf,
    admin: PathBuf,
    text: String,
    locked: Cell<bool>,
    head: Cell<bool>,
}

impl Hold {
    pub fn take(worktree: &WorktreeRef) -> Result<Hold, (Reason, String)> {
        let path = &worktree.path;
        let Some(admin) = git_dir(path) else {
            return Err((Reason::Uncertain, "cannot read its .git file".into()));
        };
        if !held().insert(admin.clone()) {
            return Err((
                Reason::Locked,
                "another reap in this hub holds it".to_owned(),
            ));
        }
        let hold = Hold {
            repo: worktree.repo.clone(),
            path: path.clone(),
            admin,
            text: mark(),
            locked: Cell::new(false),
            head: Cell::new(false),
        };
        match crate::git::git_answer(
            &hold.repo,
            &[
                "worktree",
                "lock",
                "--reason",
                &hold.text,
                &path.to_string_lossy(),
            ],
        ) {
            Ok((true, _)) => hold.locked.set(true),
            refused => {
                let why = match refused {
                    Err(e) => format!("git: {e}"),
                    Ok(_) => "git worktree lock refused".to_owned(),
                };
                let reason = if hold.admin.join("locked").exists() {
                    Reason::Locked
                } else {
                    Reason::Uncertain
                };
                return Err((reason, why));
            }
        }
        let lock = head_lock(&hold.admin);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .map_err(|e| {
                (
                    Reason::Locked,
                    format!("cannot hold {}: {e}", lock.display()),
                )
            })?;
        hold.head.set(true);
        file.write_all(hold.text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| (Reason::Uncertain, format!("{}: {e}", lock.display())))?;
        Ok(hold)
    }

    pub fn is_ours(&self, text: &str) -> bool {
        text == self.text
    }

    pub fn release_lock(&self) -> Result<(), String> {
        unlock(&self.repo, &self.path)?;
        self.locked.set(false);
        Ok(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if self.head.get() {
            drop_head_lock(&self.admin, &self.text).ok();
        }
        if self.locked.get() {
            let ours = std::fs::read_to_string(self.admin.join("locked"))
                .is_ok_and(|text| text.trim() == self.text);
            if ours {
                unlock(&self.repo, &self.path).ok();
            }
        }
        held().remove(&self.admin);
    }
}
