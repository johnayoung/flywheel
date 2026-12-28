mod hold;

use super::{Kept, Reason, Tree, ago, in_use, is_linked, procs, prune};
use crate::close::Merged;
use crate::git::WorktreeRef;
use crate::util::Canonical;
use chrono::{DateTime, Utc};
use hold::Hold;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const REAPED_EVENT: &str = "build.worktree_reaped";
pub const CLOSER: &str = "worktree-reaper";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reapable {
    #[serde(flatten)]
    pub worktree: WorktreeRef,
    pub merged: Merged,
    pub head: String,
    #[serde(skip)]
    link: Link,
    pub newest: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reaped {
    #[serde(flatten)]
    pub worktree: WorktreeRef,
    pub branch_deleted: bool,
    pub idle_secs: u64,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Forgotten {
    pub change: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Reap {
    pub idle: String,
    pub candidates: Vec<Reapable>,
    pub kept: Vec<Kept>,
    pub removed: Vec<Reaped>,
    pub skipped: Vec<Kept>,
    pub forgotten: Vec<Forgotten>,
    pub errors: Vec<String>,
}

fn short(base: &str) -> &str {
    base.strip_prefix("refs/heads/")
        .or_else(|| base.strip_prefix("refs/remotes/"))
        .unwrap_or(base)
}

fn git_dir(worktree: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let dir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if dir.is_relative() {
        worktree.join(dir)
    } else {
        dir
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub(crate) created: DateTime<Utc>,
    #[cfg(unix)]
    inode: u64,
    gitdir: PathBuf,
}

impl Link {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let file = path.join(".git");
        let meta = std::fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            created: meta.created().or_else(|_| meta.modified()).ok()?.into(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&meta),
            gitdir: git_dir(path)?,
        })
    }
}

fn ignored(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let (ok, out) = crate::git::git_answer(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored",
            "--untracked-files=normal",
        ],
    )?;
    if !ok {
        return Err(format!("git status failed in {}", dir.display()));
    }
    Ok(out
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("!! "))
        .map(|path| dir.join(path.trim_end_matches('/')))
        .collect())
}

fn lock_text(path: &Path) -> Result<Option<String>, (Reason, String)> {
    let Some(admin) = git_dir(path) else {
        return Err((Reason::Uncertain, "cannot read its .git file".into()));
    };
    let lock = admin.join("locked");
    if std::fs::symlink_metadata(&lock).is_err() {
        return Ok(None);
    }
    Ok(Some(
        std::fs::read_to_string(&lock)
            .unwrap_or_default()
            .trim()
            .to_owned(),
    ))
}

fn held_by(why: &str) -> (Reason, String) {
    (
        Reason::Locked,
        match why {
            "" => "git worktree lock holds it".to_owned(),
            why => format!("git worktree lock holds it: {why}"),
        },
    )
}

fn locked(path: &Path) -> Option<(Reason, String)> {
    match lock_text(path) {
        Err(held) => Some(held),
        Ok(None) => None,
        Ok(Some(why)) => Some(held_by(&why)),
    }
}

fn unresolved(worktree: &WorktreeRef) -> Option<(Reason, String)> {
    (!crate::git::resolves(&worktree.repo, &worktree.base)).then(|| {
        (
            Reason::Uncertain,
            format!("base {} does not resolve", worktree.base),
        )
    })
}

fn first_kept(dir: &Path, ignored: &Path) -> Option<PathBuf> {
    let mut stack = vec![ignored.to_path_buf()];
    let mut found: Option<PathBuf> = None;
    while let Some(at) = stack.pop() {
        if prune::rebuildable(dir, &at) {
            continue;
        }
        let is_dir = std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir());
        match std::fs::read_dir(&at) {
            Ok(entries) if is_dir => stack.extend(entries.flatten().map(|e| e.path())),
            _ => found = Some(found.map_or(at.clone(), |f| f.min(at))),
        }
    }
    found
}

fn precious(dir: &Path, ignored: &[PathBuf]) -> Option<(Reason, String)> {
    ignored
        .iter()
        .filter_map(|path| first_kept(dir, path))
        .min()
        .map(|path| {
            (
                Reason::IgnoredFiles,
                format!(
                    "ignored {} is not build output; removing would delete it",
                    path.strip_prefix(dir).unwrap_or(&path).display()
                ),
            )
        })
}

pub fn newest_base<'a>(
    path: &Path,
    records: impl IntoIterator<Item = (bool, DateTime<Utc>, &'a WorktreeRef)>,
) -> Option<String> {
    records
        .into_iter()
        .filter(|(_, _, w)| w.path == path || w.path.canonical().is_ok_and(|p| p == path))
        .max_by_key(|(live, at, _)| (*live, *at))
        .map(|(_, _, w)| w.base.clone())
}

fn last_change(
    dir: &Path,
    cutoff: SystemTime,
    skip: &[PathBuf],
) -> Result<(SystemTime, bool), String> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut stack = vec![dir.to_path_buf()];
    if let Some(admin) = git_dir(dir) {
        stack.extend([admin.join("HEAD"), admin.join("logs/HEAD")]);
    }
    while let Some(at) = stack.pop() {
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", at.display())),
        };
        let modified = meta
            .modified()
            .map_err(|e| format!("{}: {e}", at.display()))?;
        newest = newest.max(modified);
        if modified > cutoff {
            return Ok((newest, false));
        }
        if meta.is_dir() && at.starts_with(dir) {
            let entries = std::fs::read_dir(&at).map_err(|e| format!("{}: {e}", at.display()))?;
            for entry in entries {
                let path = entry.map_err(|e| format!("{}: {e}", at.display()))?.path();
                if !skip.contains(&path) {
                    stack.push(path);
                }
            }
        }
    }
    Ok((newest, true))
}

pub struct Survey<'a> {
    pub repos: &'a [PathBuf],
    pub bases: &'a dyn Fn(&Path, &str, &Link) -> Option<String>,
    pub sessions: &'a dyn Fn(&Path) -> Option<String>,
    pub idle: Duration,
    pub now: DateTime<Utc>,
}

fn judge(
    tree: &Tree,
    look: &Survey<'_>,
    scan: &procs::Scan,
    now: DateTime<Utc>,
    wall: SystemTime,
) -> Result<Reapable, (Reason, String)> {
    if !is_linked(&tree.path) {
        return Err((Reason::NotLinked, "not a linked worktree".into()));
    }
    if let Err(e) = hold::recover(&tree.repo, &tree.path) {
        return Err((
            Reason::Uncertain,
            format!("cannot clear a stale reaper lock: {e}"),
        ));
    }
    if let Some(held) = in_use(&tree.path, scan, look.sessions, now).or_else(|| locked(&tree.path))
    {
        return Err(held);
    }
    let Some(branch) = tree.branch.clone() else {
        return Err((
            Reason::Detached,
            "detached HEAD: no branch to tell merged".into(),
        ));
    };
    let link = Link::read(&tree.path)
        .ok_or_else(|| (Reason::Uncertain, "cannot identify worktree".into()))?;
    let base = match (look.bases)(&tree.path, &branch, &link) {
        Some(base) => base,
        None => match &tree.default {
            Ok(Some(default)) => short(default).to_owned(),
            Ok(None) => {
                return Err((
                    Reason::Uncertain,
                    "no recorded base and no default branch to compare with".into(),
                ));
            }
            Err(e) => return Err((Reason::Uncertain, format!("git: {e}"))),
        },
    };
    if short(&base) == branch {
        return Err((
            Reason::OnBase,
            format!("it has its base branch {branch} checked out"),
        ));
    }
    let worktree = WorktreeRef {
        link: Some(link.clone()),
        repo: tree.repo.clone(),
        path: tree.path.clone(),
        branch,
        base,
    };
    if let Some(held) = unresolved(&worktree) {
        return Err(held);
    }
    let list = crate::close::checklist(&tree.path, Some(&worktree), Vec::new());
    if let Some(why) = list.cannot_remove {
        return Err((Reason::Dirty, why));
    }
    let not_merged = |why: String| {
        Err((
            Reason::Unmerged,
            format!(
                "branch {} not merged into {} ({why})",
                worktree.branch, worktree.base
            ),
        ))
    };
    let merged = match list.merged {
        Some(m @ Merged::Ancestor) => m,
        Some(Merged::PatchEquivalent { commits }) => {
            return not_merged(format!(
                "{} squashed or rebased in, not ancestors",
                crate::util::plural(commits as usize, "commit")
            ));
        }
        Some(Merged::Unmerged { commits }) => {
            return not_merged(format!(
                "{} it lacks",
                crate::util::plural(commits as usize, "commit")
            ));
        }
        Some(Merged::BaseMissing) | None => {
            return Err((
                Reason::Uncertain,
                format!(
                    "git: cannot tell whether {} is merged into {}",
                    worktree.branch, worktree.base
                ),
            ));
        }
    };
    let skip = ignored(&tree.path).map_err(|e| (Reason::Uncertain, e))?;
    if let Some(held) = precious(&tree.path, &skip) {
        return Err(held);
    }
    let cutoff = wall
        .checked_sub(look.idle)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let (newest, idle) = last_change(&tree.path, cutoff, &skip)
        .map_err(|e| (Reason::Uncertain, format!("walk: {e}")))?;
    if !idle {
        return Err((
            Reason::Fresh,
            format!(
                "changed {} ago; a merged worktree goes after {} idle",
                ago(newest, wall),
                crate::share::format_ttl(look.idle)
            ),
        ));
    }
    Ok(Reapable {
        link,
        worktree,
        merged,
        head: tree.head.clone(),
        newest: DateTime::<Utc>::from(newest),
    })
}

pub fn survey(look: &Survey<'_>) -> Reap {
    let now = look.now;
    let wall = SystemTime::from(now);
    let (trees, _, errors) = super::trees(look.repos);
    let scan = procs::Scan::take();
    let mut reap = Reap {
        idle: crate::share::format_ttl(look.idle),
        errors,
        ..Reap::default()
    };
    for tree in &trees {
        match judge(tree, look, &scan, now, wall) {
            Ok(found) => reap.candidates.push(found),
            Err((reason, detail)) => reap.kept.push(Kept {
                path: tree.path.clone(),
                reason,
                detail,
            }),
        }
    }
    reap.candidates.sort_by(|a, b| {
        a.newest
            .cmp(&b.newest)
            .then_with(|| a.worktree.path.cmp(&b.worktree.path))
    });
    reap
}

fn moved(worktree: &WorktreeRef, head: &str) -> Option<(Reason, String)> {
    let path = &worktree.path;
    let read = |args: &[&str]| match crate::git::git_answer(path, args) {
        Ok((true, out)) => Ok(Some(out.trim().to_owned())),
        Ok((false, _)) => Ok(None),
        Err(e) => Err((Reason::Uncertain, format!("git: {e}"))),
    };
    let surveyed = format!("refs/heads/{}", worktree.branch);
    let (symbolic, commit) = match (
        read(&["symbolic-ref", "-q", "HEAD"]),
        read(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]),
    ) {
        (Ok(symbolic), Ok(commit)) => (symbolic, commit),
        (Err(held), _) | (_, Err(held)) => return Some(held),
    };
    if symbolic.as_deref() != Some(surveyed.as_str()) {
        return Some((
            Reason::Uncertain,
            format!(
                "HEAD moved since the survey: {} is no longer checked out ({})",
                worktree.branch,
                symbolic.map_or_else(
                    || "detached".to_owned(),
                    |s| s.trim_start_matches("refs/heads/").to_owned()
                )
            ),
        ));
    }
    (commit.as_deref() != Some(head)).then(|| {
        (
            Reason::Uncertain,
            format!(
                "HEAD moved since the survey: {} was at {head}, now {}",
                worktree.branch,
                commit.as_deref().unwrap_or("nothing")
            ),
        )
    })
}

fn last_look(
    worktree: &WorktreeRef,
    head: &str,
    sessions: &dyn Fn(&Path) -> Option<String>,
    hold: &Hold,
) -> Option<(Reason, String)> {
    let path = &worktree.path;
    let foreign = match lock_text(path) {
        Err(held) => Some(held),
        Ok(Some(why)) if hold.is_ours(&why) => None,
        Ok(Some(why)) => Some(held_by(&why)),
        Ok(None) => Some((
            Reason::Uncertain,
            "the reaper's worktree lock was released by someone else".into(),
        )),
    };
    foreign
        .or_else(|| moved(worktree, head))
        .or_else(|| unresolved(worktree))
        .or_else(|| {
            (!crate::git::is_ancestor(
                &worktree.repo,
                &format!("refs/heads/{}", worktree.branch),
                &format!("{}^{{commit}}", worktree.base),
            ))
            .then(|| {
                (
                    Reason::Unmerged,
                    format!(
                        "branch {} not merged into {}",
                        worktree.branch, worktree.base
                    ),
                )
            })
        })
        .or_else(|| match ignored(path) {
            Ok(found) => precious(path, &found),
            Err(e) => Some((Reason::Uncertain, e)),
        })
        .or_else(|| in_use(path, &procs::Scan::take(), sessions, Utc::now()))
}

pub fn execute(
    reap: &mut Reap,
    state_dir: &Path,
    sessions: &dyn Fn(&Path) -> Option<String>,
    removed: &mut dyn FnMut(&Reaped),
) {
    let picked = reap.candidates.clone();
    for c in picked {
        let hold = match Hold::take(&c.worktree) {
            Ok(hold) => hold,
            Err((reason, detail)) => {
                reap.skipped.push(Kept {
                    path: c.worktree.path.clone(),
                    reason,
                    detail: format!("cannot hold it for removal: {detail}"),
                });
                continue;
            }
        };
        if Link::read(&c.worktree.path).as_ref() != Some(&c.link) {
            reap.skipped.push(Kept {
                path: c.worktree.path.clone(),
                reason: Reason::Uncertain,
                detail: "worktree changed since the survey".into(),
            });
            continue;
        }
        let held = RefCell::new(None);
        let look = || match last_look(&c.worktree, &c.head, sessions, &hold) {
            Some(kept) => {
                let why = kept.1.clone();
                *held.borrow_mut() = Some(kept);
                Err(why)
            }
            None => hold.release_lock(),
        };
        let removal = crate::git::remove_keeping_work(&c.worktree, state_dir, &look);
        drop(hold);
        match removal {
            Ok(done) => {
                let gone = Reaped {
                    branch_deleted: done.branch_deleted,
                    idle_secs: u64::try_from((Utc::now() - c.newest).num_seconds()).unwrap_or(0),
                    detail: format!(
                        "removed {}; branch {} {}{}",
                        done.path.display(),
                        done.branch,
                        if done.branch_deleted {
                            "deleted (fully merged)"
                        } else {
                            "kept"
                        },
                        done.build_dir
                            .as_deref()
                            .map(|said| format!("; {said}"))
                            .unwrap_or_default()
                    ),
                    worktree: c.worktree,
                };
                removed(&gone);
                reap.removed.push(gone);
            }
            Err(why) => {
                let (reason, detail) = held.take().unwrap_or((Reason::Uncertain, why));
                reap.skipped.push(Kept {
                    path: c.worktree.path.clone(),
                    reason,
                    detail,
                });
            }
        }
    }
}

pub fn summary(reap: &Reap, dry_run: bool) -> String {
    if dry_run {
        format!(
            "would remove {} of {} worktrees",
            reap.candidates.len(),
            reap.candidates.len() + reap.kept.len()
        )
    } else {
        format!("removed {} worktrees", reap.removed.len())
    }
}

#[cfg(test)]
mod tests;
