use super::{Kept, Reason, Tree, ago, in_use, is_linked, procs};
use crate::close::{CloseChoices, Merged, Outcome, WorktreeChoice};
use crate::git::WorktreeRef;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const REAPED_EVENT: &str = "build.worktree_reaped";
pub const CLOSER: &str = "worktree-reaper";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reapable {
    #[serde(flatten)]
    pub worktree: WorktreeRef,
    pub merged: Merged,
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

fn last_change(dir: &Path, cutoff: SystemTime) -> Result<(SystemTime, bool), String> {
    let skip = ignored(dir)?;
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
    pub bases: &'a dyn Fn(&Path) -> Option<String>,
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
    if let Some(held) = in_use(&tree.path, scan, look.sessions, now) {
        return Err(held);
    }
    let Some(branch) = tree.branch.clone() else {
        return Err((
            Reason::Detached,
            "detached HEAD: no branch to tell merged".into(),
        ));
    };
    let base = match (look.bases)(&tree.path) {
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
        repo: tree.repo.clone(),
        path: tree.path.clone(),
        branch,
        base,
    };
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
        None => {
            return Err((
                Reason::Uncertain,
                format!(
                    "git: cannot tell whether {} is merged into {}",
                    worktree.branch, worktree.base
                ),
            ));
        }
    };
    let cutoff = wall
        .checked_sub(look.idle)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let (newest, idle) =
        last_change(&tree.path, cutoff).map_err(|e| (Reason::Uncertain, format!("walk: {e}")))?;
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
        worktree,
        merged,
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

fn branch_exists(repo: &Path, branch: &str) -> bool {
    crate::git::git_answer(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok_and(|(yes, _)| yes)
}

pub fn execute(
    reap: &mut Reap,
    state_dir: &Path,
    sessions: &dyn Fn(&Path) -> Option<String>,
    removed: &mut dyn FnMut(&Reaped),
) {
    let picked = reap.candidates.clone();
    for c in picked {
        let path = c.worktree.path.clone();
        let skip = |reason: Reason, detail: String| Kept {
            path: path.clone(),
            reason,
            detail,
        };
        if let Some((reason, detail)) = in_use(&path, &procs::Scan::take(), sessions, Utc::now()) {
            reap.skipped.push(skip(reason, detail));
            continue;
        }
        let choices = CloseChoices {
            worktree: Some(WorktreeChoice::Remove),
            ..CloseChoices::default()
        };
        let done = crate::close::apply(
            &choices,
            &path,
            Some(&c.worktree),
            Vec::new(),
            state_dir,
            CLOSER,
            None,
            crate::telemetry::now_ms(),
        );
        match done.worktree {
            Outcome::Done { detail } => {
                let gone = Reaped {
                    branch_deleted: !branch_exists(&c.worktree.repo, &c.worktree.branch),
                    idle_secs: u64::try_from((Utc::now() - c.newest).num_seconds()).unwrap_or(0),
                    worktree: c.worktree,
                    detail,
                };
                removed(&gone);
                reap.removed.push(gone);
            }
            Outcome::Refused { why } => reap.skipped.push(skip(Reason::Uncertain, why)),
            Outcome::Kept => reap
                .skipped
                .push(skip(Reason::Uncertain, "the close kept it".into())),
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
