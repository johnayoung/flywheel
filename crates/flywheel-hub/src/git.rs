//! Git for hub sessions: the sibling worktrees agent sessions can run in
//! (`<repo-parent>/<repo>.worktrees/<task>` on branch `<prefix><task>`,
//! never nested inside the repo), and the branch / dirty / ahead badges
//! sessions show.
//!
//! Every function here runs `git` (blocking): call off the async
//! executor. Badges are read through [`GitWatch`], a cache a background
//! thread refreshes (on agent status reports and on a slow timer), so
//! listing sessions never runs git.

use crate::review::runner;
use crate::util::Canonical;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

/// Longest task name (it is a directory and a branch name).
pub const MAX_TASK_CHARS: usize = 64;
/// How often the badges of running sessions are re-read without a nudge.
pub const SLOW_REFRESH: Duration = Duration::from_secs(20);
/// A nudged directory read this recently is not read again.
const NUDGE_DEBOUNCE: Duration = Duration::from_millis(750);
/// At most this many local branches are offered as bases.
const MAX_BRANCHES: usize = 200;

/// A session's worktree: where it runs, the workspace folder (repo) it
/// was cut from, and the branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRef {
    /// The workspace folder (a git work tree) the worktree belongs to.
    pub repo: PathBuf,
    /// The worktree's directory (canonical).
    pub path: PathBuf,
    pub branch: String,
    /// What the branch was cut from: a branch name, or a commit when the
    /// repo's HEAD was detached. Ahead/behind and "unmerged" count against
    /// it.
    pub base: String,
}

impl WorktreeRef {
    /// A repo of its own ([`clone_guarded`]), not a linked worktree of
    /// `repo`: its branch lives only there.
    pub fn is_clone(&self) -> bool {
        self.repo == self.path
    }
}

/// What [`plan`] resolved for a new worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreePlan {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// Cut the branch at this commit (of `base`) rather than at `base`'s
    /// tip when it is created: `base` stays what the worktree merges into.
    #[serde(skip)]
    pub start: Option<String>,
}

/// A directory's git state, as badges show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatus {
    /// The checked-out branch; `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Tracked files with changes (staged or not), conflicts included.
    pub dirty: u32,
    /// Untracked files (ignored ones not counted).
    pub untracked: u32,
    /// Commits on HEAD not in `against`, and the other way round.
    pub ahead: u32,
    pub behind: u32,
    /// What ahead/behind count against: a worktree's base, else the
    /// branch's upstream; `None` (counts 0) when there is neither.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub against: Option<String>,
}

/// Whether a worktree can be removed without losing work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovalCheck {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// The directory is gone already (only git's record is left).
    pub missing: bool,
    pub dirty: u32,
    pub untracked: u32,
    /// Commits on the branch that its base does not have.
    pub unmerged: u32,
}

impl RemovalCheck {
    /// Why removing it would lose work (`None`: it would not).
    pub fn refusal(&self) -> Option<String> {
        self.refusal_advising("commit and merge them first, or force the removal")
    }

    /// [`Self::refusal`] with `advice` on what to do about it.
    pub fn refusal_advising(&self, advice: &str) -> Option<String> {
        let mut why = Vec::new();
        if self.dirty > 0 {
            why.push(plural(self.dirty, "uncommitted change"));
        }
        if self.untracked > 0 {
            why.push(plural(self.untracked, "untracked file"));
        }
        if self.unmerged > 0 {
            why.push(format!(
                "{} not in {}",
                plural(self.unmerged, "commit"),
                self.base
            ));
        }
        (!why.is_empty()).then(|| {
            // Mirrors what a forced [`remove`] does with the branch.
            let branch = if self.unmerged > 0 {
                format!("the branch {} is kept", self.branch)
            } else {
                format!(
                    "the branch {} is deleted too, as it has no commits beyond {}",
                    self.branch, self.base
                )
            };
            format!(
                "worktree {} has {}; {advice} (uncommitted work is lost; {branch})",
                self.path.display(),
                why.join(" and "),
            )
        })
    }
}

/// What [`remove`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Removed {
    pub path: PathBuf,
    pub branch: String,
    /// The branch was deleted too (it had nothing its base lacks); else it
    /// is kept so no commit is lost.
    pub branch_deleted: bool,
}

fn plural(n: u32, word: &str) -> String {
    crate::util::plural(n as usize, word)
}

/// How long one git call may take: a hung network filesystem or a stuck
/// lock must not hang a worktree's creation or the badge watcher.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// stdout kept per call.
const GIT_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// Run `git -C dir args...` through the review runner (bounded in time
/// and output, never prompting, at most a few at once): its trimmed
/// stdout, or its stderr as the error.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_with(dir, args, false)
}

/// `-c` settings of a guarded git call: no hook, fsmonitor or global
/// attributes file runs code from a repo an untrusted agent can write.
const GUARD_CONFIG: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.attributesFile=/dev/null",
];
/// The environment of a guarded git call: no global or system config
/// (where a filter driver, an alias or hooks could be planted).
const GUARD_ENV: [(&str, &str); 2] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

/// The argv and environment of `git -C dir args...`, guarded or not.
fn git_spec(
    dir: &Path,
    args: &[&str],
    guarded: bool,
) -> (Vec<String>, &'static [(&'static str, &'static str)]) {
    let mut full = vec!["-C".to_owned(), dir.to_string_lossy().into_owned()];
    if guarded {
        full.extend(GUARD_CONFIG.iter().map(|a| (*a).to_owned()));
    }
    full.extend(args.iter().map(|a| (*a).to_owned()));
    (full, if guarded { &GUARD_ENV } else { &[] })
}

/// [`git`], guarded (see [`guarded_answer`]) when `guarded`.
fn git_with(dir: &Path, args: &[&str], guarded: bool) -> Result<String, String> {
    let (full, env) = git_spec(dir, args, guarded);
    let output = runner::run(&runner::Spec {
        program: "git",
        // `-C` names the directory, so a missing one is git's error.
        dir: Path::new("/"),
        args: full,
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
        env,
    })
    .map_err(|e| format!("cannot run git: {e}"))?;
    if output.success() {
        return Ok(output.stdout_text().trim_end().to_owned());
    }
    if output.timed_out {
        return Err(format!(
            "git {} timed out after {}s",
            args.join(" "),
            GIT_TIMEOUT.as_secs()
        ));
    }
    let message = output.error_text().replace('\n', "; ");
    Err(if message.is_empty() {
        format!("git {} failed ({:?})", args.join(" "), output.code)
    } else {
        message
    })
}

/// Whether `git -C dir args...` succeeds (its output discarded).
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git(dir, args).is_ok()
}

/// `git -C dir args...` as an answer: `Ok(true, stdout)` on exit 0,
/// `Ok(false, _)` on exit 1 (a "no" from `merge-base --is-ancestor`,
/// `symbolic-ref -q`), `Err` for anything else (git missing, timed out,
/// killed, or a real failure) -- where "no" and "broken" must not blur.
pub fn git_answer(dir: &Path, args: &[&str]) -> Result<(bool, String), String> {
    answer_with(dir, args, false)
}

/// [`git_answer`] for a repo an untrusted (sandboxed) agent can write:
/// hooks, fsmonitor, and global and system config are off, so nothing it
/// planted runs in the hub.
pub fn guarded_answer(dir: &Path, args: &[&str]) -> Result<(bool, String), String> {
    answer_with(dir, args, true)
}

fn answer_with(dir: &Path, args: &[&str], guarded: bool) -> Result<(bool, String), String> {
    let (full, env) = git_spec(dir, args, guarded);
    let output = runner::run(&runner::Spec {
        program: "git",
        dir: Path::new("/"),
        args: full,
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
        env,
    })
    .map_err(|e| format!("cannot run git: {e}"))?;
    match output.code {
        Some(0) => Ok((true, output.stdout_text().trim_end().to_owned())),
        Some(1) => Ok((false, String::new())),
        _ if output.timed_out => Err(format!("git {} timed out", args.join(" "))),
        code => {
            let message = output.error_text().replace('\n', "; ");
            Err(if message.is_empty() {
                format!("git {} failed ({code:?})", args.join(" "))
            } else {
                message
            })
        }
    }
}

/// `dir`'s `origin` URL, when it has one.
pub fn origin_url(dir: &Path) -> Option<String> {
    match git_answer(dir, &["remote", "get-url", "origin"]) {
        Ok((true, url)) if !url.trim().is_empty() => Some(url.trim().to_owned()),
        _ => None,
    }
}

/// A remote URL as the repository it names, so one repository's URLs
/// compare equal across machines: `git@host:o/r.git`,
/// `ssh://git@host/o/r`, and `https://host/o/r.git` are all `host/o/r`; a
/// local path stays a path. Host is case-insensitive; the path is not.
pub fn repository_key(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
        match rest.split_once('/') {
            Some((host, path)) => (host, path),
            None => (rest, ""),
        }
    } else if let Some((left, path)) = url.split_once(':').filter(|(l, _)| !l.contains('/')) {
        (left.rsplit_once('@').map_or(left, |(_, h)| h), path)
    } else {
        return url.to_owned();
    };
    let host = host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    format!(
        "{}/{}",
        host.to_ascii_lowercase(),
        path.trim_start_matches('/')
    )
}

/// `git fetch origin` in `dir` (a start from another machine cuts its
/// worktree from what that machine pushed).
pub fn fetch_origin(dir: &Path) -> Result<(), String> {
    git(dir, &["fetch", "--quiet", "origin"]).map(|_| ())
}

/// Check a task name: it becomes a directory and (after the prefix) a
/// branch, so letters, digits, `.`, `_`, `-` only, starting with a letter
/// or digit, at most [`MAX_TASK_CHARS`].
pub fn validate_task(raw: &str) -> Result<String, String> {
    let task = raw.trim();
    if task.is_empty() {
        return Err("a worktree needs a task name".into());
    }
    if task.chars().count() > MAX_TASK_CHARS {
        return Err(format!(
            "task name is longer than {MAX_TASK_CHARS} characters"
        ));
    }
    if !task
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "task name {task:?} may only hold letters, digits, '.', '_' and '-' (it names a directory and a branch)"
        ));
    }
    if !task.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "task name {task:?} must start with a letter or digit"
        ));
    }
    if task.contains("..") || task.ends_with('.') || task.ends_with(".lock") {
        return Err(format!("task name {task:?} is not a valid branch name"));
    }
    Ok(task.to_owned())
}

/// Check a branch prefix (`fw hub serve --worktree-branch-prefix`): empty,
/// or ref-name characters ending in `/` or `-` (`agent/`, `wt-`).
pub fn validate_prefix(raw: &str) -> Result<String, String> {
    let prefix = raw.trim();
    if prefix.is_empty() {
        return Ok(String::new());
    }
    let ok_chars = prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    let ok_shape = prefix.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !prefix.contains("..")
        && !prefix.contains("//")
        && !prefix.contains("./")
        && !prefix.contains("/.");
    if !ok_chars || !ok_shape {
        return Err(format!(
            "branch prefix {prefix:?} is not a valid ref prefix"
        ));
    }
    Ok(prefix.to_owned())
}

/// The main working tree of the repository `dir` belongs to, and whether
/// that is a bare repository. From the main checkout itself: its top
/// directory (wherever the git dir lives, as with `--separate-git-dir`).
/// From a linked worktree: the directory holding the `.git` the worktree
/// shares, else the git dir of a bare repository, else `core.worktree`.
/// A linked worktree of a repository whose git dir is kept apart from its
/// checkout is refused: git records no way back to that checkout (`git
/// worktree list` names the git dir there, not the folder).
pub fn main_worktree(dir: &Path) -> Result<(PathBuf, bool), String> {
    let not_git = |e: String| format!("{} is not a git repository: {e}", dir.display());
    let out = git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )
    .map_err(not_git)?;
    let mut lines = out.lines().map(|l| {
        let path = PathBuf::from(l.trim());
        path.canonical().unwrap_or(path)
    });
    let (Some(git_dir), Some(common)) = (lines.next(), lines.next()) else {
        return Err(not_git("git named no git dir".into()));
    };
    let bare = |config: &Path| {
        git(
            dir,
            &[
                "config",
                "-f",
                &config.to_string_lossy(),
                "--bool",
                "--get",
                "core.bare",
            ],
        )
        .is_ok_and(|v| v == "true")
    };
    let config = common.join("config");
    if git_dir == common {
        if bare(&config) {
            return Ok((common, true));
        }
        let top = git(dir, &["rev-parse", "--show-toplevel"]).map_err(not_git)?;
        let top = PathBuf::from(top);
        return Ok((top.canonical().unwrap_or(top), false));
    }
    if common.file_name().is_some_and(|n| n == ".git") {
        let main = common
            .parent()
            .ok_or_else(|| format!("git dir {} has no parent", common.display()))?;
        return Ok((main.to_path_buf(), false));
    }
    if bare(&config) {
        return Ok((common, true));
    }
    if let Ok(worktree) = git(
        dir,
        &[
            "config",
            "-f",
            &config.to_string_lossy(),
            "--get",
            "core.worktree",
        ],
    ) {
        let worktree = common.join(worktree);
        return Ok((worktree.canonical().unwrap_or(worktree), false));
    }
    Err(format!(
        "cannot find the main checkout of {}: its git dir {} is kept apart from the checkout (--separate-git-dir), and git records no way back to it",
        dir.display(),
        common.display()
    ))
}

/// The main checkout of the repo `repo` belongs to (also for a linked
/// worktree), as `(parent dir, repo name)`: worktrees go to
/// `<parent>/<name>.worktrees/`. A bare main repo (`x.git`) counts as `x`.
fn main_checkout(repo: &Path) -> Result<(PathBuf, String), String> {
    let (root, bare) = main_worktree(repo)?;
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("repo {} has no name", root.display()))?;
    let name = if bare {
        name.strip_suffix(".git").unwrap_or(&name).to_owned()
    } else {
        name
    };
    let parent = root
        .parent()
        .ok_or_else(|| format!("repo {} has no parent directory", root.display()))?
        .to_path_buf();
    Ok((parent, name))
}

/// The directory sibling worktrees of `repo` go in.
pub fn worktrees_dir(repo: &Path) -> Result<PathBuf, String> {
    let (parent, name) = main_checkout(repo)?;
    Ok(parent.join(format!("{name}.worktrees")))
}

/// The main checkout `dir` is a linked worktree of (the bare repo's
/// directory for a worktree of a bare repo); `None` for a main checkout,
/// a folder outside git, or when git cannot tell.
pub fn linked_worktree_main(dir: &Path) -> Option<PathBuf> {
    let out = git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )
    .ok()?;
    let mut lines = out.lines().map(|l| {
        let path = PathBuf::from(l.trim());
        path.canonical().unwrap_or(path)
    });
    let (git_dir, common) = (lines.next()?, lines.next()?);
    if git_dir == common {
        return None;
    }
    main_worktree(dir).ok().map(|(main, _)| main)
}

/// Resolve a new worktree for `task` in `repo` without creating it: the
/// path (sibling of the main checkout, never inside a repo), branch
/// `<prefix><task>` (must not exist yet), and base (`base`, which must
/// name a commit, else the repo's current branch, else its HEAD commit).
pub fn plan(
    repo: &Path,
    task: &str,
    prefix: &str,
    base: Option<&str>,
) -> Result<WorktreePlan, String> {
    let task = validate_task(task)?;
    let dir = worktrees_dir(repo)?;
    let path = dir.join(&task);
    let repo_root = repo.canonical().unwrap_or_else(|_| repo.to_path_buf());
    let (main_parent, main_name) = main_checkout(repo)?;
    let main_root = main_parent.join(&main_name);
    // By construction a sibling; checked anyway, since a worktree inside
    // a repo shows up in its status and its tooling.
    if path.starts_with(&repo_root) || path.starts_with(&main_root) {
        return Err(format!(
            "worktree {} would be inside the repo; refusing",
            path.display()
        ));
    }
    if path.exists() {
        return Err(format!(
            "{} already exists; pick another task name",
            path.display()
        ));
    }
    let branch = format!("{prefix}{task}");
    if !git_ok(repo, &["check-ref-format", "--branch", &branch]) {
        return Err(format!("{branch:?} is not a valid branch name"));
    }
    if git_ok(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    ) {
        return Err(format!(
            "branch {branch} already exists; pick another task name"
        ));
    }
    let base = match base.map(str::trim).filter(|b| !b.is_empty()) {
        Some(base) => {
            if base.starts_with('-') {
                return Err(format!("base {base:?} is not a branch or commit"));
            }
            git(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{base}^{{commit}}"),
                ],
            )
            .map_err(|_| {
                format!(
                    "base {base:?} names no branch or commit in {}",
                    repo.display()
                )
            })?;
            base.to_owned()
        }
        None => current_base(repo)?,
    };
    Ok(WorktreePlan {
        path,
        branch,
        base,
        start: None,
    })
}

/// The repo's current branch, else (detached) its HEAD commit.
fn current_base(repo: &Path) -> Result<String, String> {
    if let Ok(branch) = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        && !branch.is_empty()
    {
        // An unborn branch (no commits yet) cannot be cut from.
        if !git_ok(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
            return Err(format!(
                "{} has no commits yet; commit something before cutting a worktree",
                repo.display()
            ));
        }
        return Ok(branch);
    }
    git(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .map_err(|_| format!("{} has no commits yet", repo.display()))
}

/// Create the worktree [`plan`] resolved, on a new branch cut from its
/// base.
pub fn create(repo: &Path, plan: &WorktreePlan) -> Result<WorktreeRef, String> {
    create_with(repo, plan, false)
}

/// [`create`] guarded (see [`guarded_answer`]): no post-checkout hook or
/// planted config runs.
pub fn create_guarded(repo: &Path, plan: &WorktreePlan) -> Result<WorktreeRef, String> {
    create_with(repo, plan, true)
}

fn create_with(repo: &Path, plan: &WorktreePlan, guarded: bool) -> Result<WorktreeRef, String> {
    if let Some(dir) = plan.path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let path = plan.path.to_string_lossy().into_owned();
    git_with(
        repo,
        // --no-track: a branch cut from `origin/main` must not track it (a
        // push would then land on the remote's main).
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            &plan.branch,
            &path,
            plan.start.as_deref().unwrap_or(&plan.base),
        ],
        guarded,
    )
    .map_err(|e| format!("git worktree add failed: {e}"))?;
    let path = plan.path.canonical().unwrap_or_else(|_| plan.path.clone());
    Ok(WorktreeRef {
        repo: repo.to_path_buf(),
        path,
        branch: plan.branch.clone(),
        base: plan.base.clone(),
    })
}

/// A clone of `repo` at [`plan`]'s path, on a new branch at `plan.start`
/// (else its base): a repo of its own that shares no git dir, config,
/// hooks, or refs with `repo`. Cut guarded (see [`guarded_answer`]),
/// over git's own transport (`--no-local`: objects are packed and sent,
/// never hardlinked or copied with `repo`'s alternates), with no remote
/// left: nothing of `repo` is reachable from it. Its [`WorktreeRef`]
/// names it as its own repo ([`WorktreeRef::is_clone`]).
pub fn clone_guarded(repo: &Path, plan: &WorktreePlan) -> Result<WorktreeRef, String> {
    let parent = plan
        .path
        .parent()
        .ok_or_else(|| format!("{} has no parent", plan.path.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let start = plan.start.as_deref().unwrap_or(&plan.base);
    let source = repo.to_string_lossy().into_owned();
    let path = plan.path.to_string_lossy().into_owned();
    let cut = || -> Result<(), String> {
        git_with(
            parent,
            &[
                "clone",
                "--quiet",
                "--no-local",
                "--no-checkout",
                "--no-tags",
                "--",
                &source,
                &path,
            ],
            true,
        )
        .map_err(|e| format!("git clone failed: {e}"))?;
        git_with(
            &plan.path,
            &[
                "checkout",
                "--quiet",
                "--no-track",
                "-b",
                &plan.branch,
                start,
            ],
            true,
        )
        .map_err(|e| format!("git checkout failed: {e}"))?;
        git_with(&plan.path, &["remote", "remove", "origin"], true)?;
        Ok(())
    };
    if let Err(e) = cut() {
        let _ = std::fs::remove_dir_all(&plan.path);
        return Err(e);
    }
    let path = plan.path.canonical().unwrap_or_else(|_| plan.path.clone());
    Ok(WorktreeRef {
        repo: path.clone(),
        path,
        branch: plan.branch.clone(),
        base: start.to_owned(),
    })
}

/// Fetch branch `branch` of the clone `clone` into `repo` as
/// `refs/heads/<branch>` (moved to wherever the clone has it): its commit
/// there. Run guarded in `repo`; on the clone's side `git upload-pack`
/// runs as `upload_pack` (a sandbox's argv prefix, ending in `--`), since
/// it reads the clone's config. Objects are checked as they arrive.
pub fn fetch_branch(
    repo: &Path,
    clone: &Path,
    branch: &str,
    upload_pack: &[String],
) -> Result<String, String> {
    if !git_ok(repo, &["check-ref-format", "--branch", branch]) {
        return Err(format!("{branch:?} is not a valid branch name"));
    }
    let mut program: Vec<String> = upload_pack
        .iter()
        .map(|a| crate::util::shell_quote(a))
        .collect();
    program.extend(["git".into(), "upload-pack".into()]);
    let program = format!("--upload-pack={}", program.join(" "));
    let refspec = format!("+refs/heads/{branch}:refs/heads/{branch}");
    let clone = clone.to_string_lossy().into_owned();
    git_with(
        repo,
        &[
            "-c",
            "fetch.fsckObjects=true",
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            &program,
            "--",
            &clone,
            &refspec,
        ],
        true,
    )
    .map_err(|e| format!("fetching {branch} from {clone} failed: {e}"))?;
    commit_id(repo, &format!("refs/heads/{branch}"))
}

/// Why worktrees cannot be cut from `dir` (it is not a repository's root
/// folder): it is inside a repository, or in none.
pub fn not_a_repo_root(dir: &Path) -> String {
    match git(dir, &["rev-parse", "--show-toplevel"]) {
        Ok(top) if !top.trim().is_empty() => format!(
            "folder {} is inside the git repository {} but is not its root; worktrees are cut from a repository's root folder",
            dir.display(),
            top.trim()
        ),
        _ => format!(
            "folder {} is not a git repository; worktrees need one",
            dir.display()
        ),
    }
}

/// Local branch names of `repo` (at most [`MAX_BRANCHES`]), for picking
/// a base.
pub fn branches(repo: &Path) -> Vec<String> {
    git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "--sort=-committerdate",
            "refs/heads",
        ],
    )
    .map(|out| {
        out.lines()
            .filter(|l| !l.is_empty())
            .take(MAX_BRANCHES)
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

/// Read `dir`'s git state: branch, changed and untracked files, and
/// ahead/behind against `base` when given (else the upstream).
pub fn status(dir: &Path, base: Option<&str>) -> Result<GitStatus, String> {
    let out = git(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
        ],
    )?;
    let mut status = GitStatus {
        branch: None,
        dirty: 0,
        untracked: 0,
        ahead: 0,
        behind: 0,
        against: None,
    };
    for line in out.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            status.branch = (head != "(detached)").then(|| head.to_owned());
        } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
            if base.is_none() {
                status.against = Some(upstream.to_owned());
            }
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            if base.is_none() {
                for part in ab.split_whitespace() {
                    if let Some(n) = part.strip_prefix('+') {
                        status.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = part.strip_prefix('-') {
                        status.behind = n.parse().unwrap_or(0);
                    }
                }
            }
        } else if line.starts_with("? ") {
            status.untracked += 1;
        } else if line.starts_with("1 ") || line.starts_with("2 ") || line.starts_with("u ") {
            status.dirty += 1;
        }
    }
    if let Some(base) = base {
        // A base deleted since (or a repo without it) just counts nothing.
        if let Ok(counts) = git(
            dir,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{base}...HEAD"),
            ],
        ) {
            let mut parts = counts.split_whitespace();
            status.behind = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            status.ahead = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            status.against = Some(base.to_owned());
        }
    }
    Ok(status)
}

/// Commits on `branch` that `base` lacks; when `base` no longer resolves,
/// those no other local branch has.
fn unmerged(repo: &Path, branch: &str, base: &str) -> Result<u32, String> {
    let branch_ref = format!("refs/heads/{branch}");
    if !git_ok(repo, &["show-ref", "--verify", "--quiet", &branch_ref]) {
        return Ok(0);
    }
    let out = if git_ok(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{base}^{{commit}}"),
        ],
    ) {
        git(
            repo,
            &["rev-list", "--count", &format!("{base}..{branch_ref}")],
        )?
    } else {
        git(
            repo,
            &[
                "rev-list",
                "--count",
                &branch_ref,
                "--not",
                // `--exclude` before `--branches` matches the short name
                // (refs/heads/ stripped); branch names cannot hold glob
                // characters, so this excludes exactly the branch.
                &format!("--exclude={branch}"),
                "--branches",
            ],
        )?
    };
    Ok(out.trim().parse().unwrap_or(0))
}

/// What removing `worktree` would lose (fresh git calls).
pub fn removal_check(worktree: &WorktreeRef) -> Result<RemovalCheck, String> {
    let missing = !worktree.path.is_dir();
    let (dirty, untracked) = if missing {
        (0, 0)
    } else {
        let s = status(&worktree.path, None)?;
        (s.dirty, s.untracked)
    };
    let git_dir = if worktree.repo.is_dir() {
        &worktree.repo
    } else {
        &worktree.path
    };
    Ok(RemovalCheck {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        base: worktree.base.clone(),
        missing,
        dirty,
        untracked,
        // A clone gone took its branch with it.
        unmerged: if missing && worktree.is_clone() {
            0
        } else {
            unmerged(git_dir, &worktree.branch, &worktree.base)?
        },
    })
}

/// Remove `worktree` (refused when it holds work its base lacks, unless
/// `force`) and its branch when the branch has nothing its base lacks.
pub fn remove(worktree: &WorktreeRef, force: bool) -> Result<Removed, String> {
    let check = removal_check(worktree)?;
    if !force && let Some(why) = check.refusal() {
        return Err(why);
    }
    if worktree.is_clone() {
        return remove_clone(worktree, &check);
    }
    let repo = &worktree.repo;
    if !repo.is_dir() {
        return Err(format!(
            "repo {} is gone; remove {} by hand",
            repo.display(),
            worktree.path.display()
        ));
    }
    if check.missing {
        git(repo, &["worktree", "prune"])?;
    } else {
        let path = worktree.path.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&path);
        git(repo, &args).map_err(|e| format!("git worktree remove failed: {e}"))?;
    }
    // The last sibling worktree gone: drop its now-empty `<repo>.worktrees`
    // too (a non-empty one stays; remove_dir refuses it).
    if let Some(parent) = worktree.path.parent()
        && parent
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(".worktrees"))
    {
        let _ = std::fs::remove_dir(parent);
    }
    let branch_deleted = check.unmerged == 0
        && git_ok(
            repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", worktree.branch),
            ],
        )
        && git_ok(repo, &["branch", "-D", "--", &worktree.branch]);
    Ok(Removed {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        branch_deleted,
    })
}

/// Remove the clone `worktree` ([`clone_guarded`]): refused while its
/// branch holds commits its base lacks, even forced, since they live
/// nowhere else (fetch or land them first). Never runs git there.
fn remove_clone(worktree: &WorktreeRef, check: &RemovalCheck) -> Result<Removed, String> {
    if check.unmerged > 0 {
        return Err(format!(
            "{} is a repo of its own and its {} on {} live nowhere else: land or fetch the \
             branch first",
            worktree.path.display(),
            plural(check.unmerged, "commit"),
            worktree.branch
        ));
    }
    if !check.missing {
        std::fs::remove_dir_all(&worktree.path)
            .map_err(|e| format!("{}: {e}", worktree.path.display()))?;
    }
    if let Some(parent) = worktree.path.parent()
        && parent
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(".worktrees"))
    {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(Removed {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        branch_deleted: true,
    })
}

/// Delete local branch `branch` of `repo` (merged or not) if it exists;
/// whether it was deleted.
pub fn delete_branch(repo: &Path, branch: &str) -> bool {
    git_ok(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    ) && git_ok(repo, &["branch", "-D", "--", branch])
}

// --- cached badges ------------------------------------------------------------

/// What a badge is read for: a directory and (for a worktree) its base.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BadgeKey {
    pub dir: PathBuf,
    pub base: Option<String>,
}

struct Badge {
    /// `None`: not a git work tree (or git failed).
    status: Option<GitStatus>,
    at: Instant,
}

/// Session badges, read by a background thread so listing never runs
/// git. [`GitWatch::get`] answers from the cache only.
#[derive(Default)]
pub struct GitWatch {
    cache: Mutex<HashMap<BadgeKey, Badge>>,
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
}

/// A message to the badge thread: read a key now, or once `at` passes.
enum Wake {
    Now(BadgeKey),
    At(Instant, BadgeKey),
}

/// At most this many delayed reads are queued (one per key, latest due
/// wins); further ones are dropped until the queue drains.
const MAX_DELAYED: usize = 256;

impl GitWatch {
    /// The cached badge for `key` (`None` until first read, or not git).
    pub fn get(&self, key: &BadgeKey) -> Option<GitStatus> {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .and_then(|b| b.status.clone())
    }

    /// Ask the thread to re-read `key` soon (coalesced and debounced).
    pub fn nudge(&self, key: BadgeKey) {
        self.send(Wake::Now(key));
    }

    /// Ask the thread to re-read `key` after each of `delays` (no thread
    /// per call: the badge thread keeps the queue).
    pub fn nudge_after(&self, key: BadgeKey, delays: &[Duration]) {
        let now = Instant::now();
        for delay in delays {
            self.send(Wake::At(now + *delay, key.clone()));
        }
    }

    fn send(&self, message: Wake) {
        if let Some(wake) = &*self.wake.lock().unwrap_or_else(PoisonError::into_inner) {
            let _ = wake.send(message);
        }
    }

    /// Stop the thread (it exits at its next wake).
    pub fn stop(&self) {
        self.wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Read `key` now; whether the badge changed.
    fn read(&self, key: &BadgeKey) -> bool {
        let status = if key.dir.join(".git").exists() {
            status(&key.dir, key.base.as_deref()).ok()
        } else {
            None
        };
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = cache.get(key).is_none_or(|b| b.status != status);
        cache.insert(
            key.clone(),
            Badge {
                status,
                at: Instant::now(),
            },
        );
        changed
    }

    fn fresh(&self, key: &BadgeKey) -> bool {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .is_some_and(|b| b.at.elapsed() < NUDGE_DEBOUNCE)
    }

    fn retain(&self, keep: &HashSet<BadgeKey>) {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|k, _| keep.contains(k));
    }
}

/// What the badge thread needs from its owner.
pub trait BadgeSource: Send + Sync + 'static {
    fn git_watch(&self) -> &GitWatch;
    /// Every session's badge key, and whether its process runs (only
    /// running ones are re-read on the slow timer).
    fn badge_keys(&self) -> Vec<(BadgeKey, bool)>;
    /// Badges changed: tell clients to re-list.
    fn badges_changed(&self);
}

/// Start the badge thread: it reads nudged keys at once (a burst
/// coalesced) and every running session's every [`SLOW_REFRESH`] (and
/// keys never read yet whenever it wakes). Ends when the owner is dropped
/// or [`GitWatch::stop`] is called.
pub fn spawn_watcher<T: BadgeSource>(owner: &Arc<T>) {
    let (wake, woken) = mpsc::channel::<Wake>();
    *owner
        .git_watch()
        .wake
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(wake);
    let weak: Weak<T> = Arc::downgrade(owner);
    let _ = std::thread::Builder::new()
        .name("hub-git".into())
        .spawn(move || {
            let mut last_sweep = Instant::now();
            // A first sweep at once, so badges show soon after a start.
            let mut sweep = true;
            // Delayed reads: (due, key), at most [`MAX_DELAYED`].
            let mut delayed: Vec<(Instant, BadgeKey)> = Vec::new();
            let take = |message: Wake,
                        nudged: &mut Vec<BadgeKey>,
                        delayed: &mut Vec<(Instant, BadgeKey)>| {
                match message {
                    Wake::Now(key) => nudged.push(key),
                    Wake::At(at, key) => {
                        // A read of the same key due about then covers it.
                        let near = |t: Instant| {
                            let gap = if t > at { t - at } else { at - t };
                            gap < NUDGE_DEBOUNCE
                        };
                        if delayed.len() < MAX_DELAYED
                            && !delayed.iter().any(|(t, k)| *k == key && near(*t))
                        {
                            delayed.push((at, key));
                        }
                    }
                }
            };
            loop {
                let mut nudged: Vec<BadgeKey> = Vec::new();
                if !sweep {
                    let sweep_at = last_sweep + SLOW_REFRESH;
                    let next_due = delayed.iter().map(|(t, _)| *t).min();
                    let until = next_due.map_or(sweep_at, |t| t.min(sweep_at));
                    let wait = until.saturating_duration_since(Instant::now());
                    match woken.recv_timeout(wait) {
                        Ok(message) => take(message, &mut nudged, &mut delayed),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    loop {
                        match woken.try_recv() {
                            Ok(message) => take(message, &mut nudged, &mut delayed),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => return,
                        }
                    }
                    let now = Instant::now();
                    delayed.retain(|(at, key)| {
                        let due = *at <= now;
                        if due {
                            nudged.push(key.clone());
                        }
                        !due
                    });
                    sweep = now >= sweep_at;
                }
                let Some(owner) = weak.upgrade() else {
                    break;
                };
                let watch = owner.git_watch();
                let keys = owner.badge_keys();
                let known: HashSet<BadgeKey> = keys.iter().map(|(k, _)| k.clone()).collect();
                let mut todo: Vec<BadgeKey> = Vec::new();
                for key in nudged {
                    if known.contains(&key) && !watch.fresh(&key) && !todo.contains(&key) {
                        todo.push(key);
                    }
                }
                {
                    let cache = watch.cache.lock().unwrap_or_else(PoisonError::into_inner);
                    for (key, running) in &keys {
                        let unread = !cache.contains_key(key);
                        if (unread || (sweep && *running)) && !todo.contains(key) {
                            todo.push(key.clone());
                        }
                    }
                }
                if sweep {
                    watch.retain(&known);
                    last_sweep = Instant::now();
                    sweep = false;
                }
                let mut changed = false;
                for key in &todo {
                    changed |= watch.read(key);
                }
                if changed {
                    owner.badges_changed();
                }
            }
        });
}

// --- Review records (see crate::reviews) ------------------------------------

/// The repo `dir` is in, as one key for all its worktrees: its common git
/// dir, canonical.
pub fn common_dir(dir: &Path) -> Result<PathBuf, String> {
    let out = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    PathBuf::from(out.trim())
        .canonical()
        .map_err(|e| format!("{}: {e}", out.trim()))
}

/// `rev` as a full commit id.
pub fn commit_id(dir: &Path, rev: &str) -> Result<String, String> {
    let rev = rev.trim();
    if rev.is_empty() || rev.starts_with('-') {
        return Err(format!("{rev:?} is not a commit"));
    }
    git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .map(|s| s.trim().to_owned())
    .map_err(|_| format!("{rev:?} is not a commit in {}", dir.display()))
}

/// Whether `ancestor` is an ancestor of (or is) `of`.
pub fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> bool {
    git_ok(dir, &["merge-base", "--is-ancestor", ancestor, of])
}

/// The commits of `base..head`, oldest first, with subjects; at most
/// `cap` (an error past it).
pub fn range_commits(
    dir: &Path,
    base: &str,
    head: &str,
    cap: usize,
) -> Result<Vec<(String, String)>, String> {
    let out = git(
        dir,
        &[
            "log",
            "--reverse",
            "--format=%H%x00%s",
            &format!("--max-count={}", cap + 1),
            &format!("{base}..{head}"),
        ],
    )?;
    let commits: Vec<(String, String)> = out
        .lines()
        .filter_map(|l| l.split_once('\0'))
        .map(|(sha, subject)| (sha.to_owned(), subject.to_owned()))
        .collect();
    if commits.len() > cap {
        return Err(format!("{base}..{head} has more than {cap} commits"));
    }
    Ok(commits)
}

/// Each of `shas`' stable patch id (merges and empty commits have none).
pub fn patch_ids(dir: &Path, shas: &[String]) -> HashMap<String, String> {
    if shas.is_empty() {
        return HashMap::new();
    }
    let mut args = vec![
        "-C".to_owned(),
        dir.to_string_lossy().into_owned(),
        "show".to_owned(),
        "--no-color".to_owned(),
        "--no-ext-diff".to_owned(),
        "--format=commit %H".to_owned(),
    ];
    args.extend(shas.iter().cloned());
    let Ok(shown) = runner::run(&runner::Spec {
        program: "git",
        dir: Path::new("/"),
        args,
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
        env: &[],
    }) else {
        return HashMap::new();
    };
    if !shown.success() {
        return HashMap::new();
    }
    let Ok(ids) = runner::run(&runner::Spec {
        program: "git",
        dir: Path::new("/"),
        args: vec![
            "-C".to_owned(),
            dir.to_string_lossy().into_owned(),
            "patch-id".to_owned(),
            "--stable".to_owned(),
        ],
        stdin: Some(shown.stdout_text().into_bytes()),
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
        env: &[],
    }) else {
        return HashMap::new();
    };
    ids.stdout_text()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(patch, sha)| (sha.trim().to_owned(), patch.to_owned()))
        .collect()
}

// --- Close checklists (see crate::close) -------------------------------------

/// The untracked files and directories in `dir` (ignored ones not
/// counted), as git lists them: a wholly untracked directory once.
pub fn untracked_paths(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let out = git(
        dir,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?;
    Ok(out
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("?? "))
        .map(|path| dir.join(path.trim_end_matches('/')))
        .collect())
}

/// Commits of `branch` whose patch `base` lacks (`git cherry`): 0 when
/// every commit was merged, squashed, or rebased in.
pub fn unmerged_patches(repo: &Path, branch: &str, base: &str) -> Result<u32, String> {
    let out = git(repo, &["cherry", base, &format!("refs/heads/{branch}")])?;
    Ok(u32::try_from(out.lines().filter(|l| l.starts_with('+')).count()).unwrap_or(u32::MAX))
}

/// Whether `path` (inside `dir`) is ignored by git there.
pub fn is_ignored(dir: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(dir).unwrap_or(path);
    git_ok(dir, &["check-ignore", "-q", "--", &rel.to_string_lossy()])
}

/// Remove `worktree` without force (git itself refuses one with changes
/// or untracked files); its branch is deleted only when its base has
/// every commit of it, else kept: nothing is lost either way.
pub fn remove_keeping_work(worktree: &WorktreeRef) -> Result<Removed, String> {
    let check = removal_check(worktree)?;
    if check.dirty + check.untracked > 0 {
        return Err(format!(
            "{} has {} uncommitted change(s) and {} untracked file(s)",
            worktree.path.display(),
            check.dirty,
            check.untracked
        ));
    }
    if worktree.is_clone() {
        return remove_clone(worktree, &check);
    }
    let repo = &worktree.repo;
    if check.missing {
        git(repo, &["worktree", "prune"])?;
    } else {
        let path = worktree.path.to_string_lossy().into_owned();
        git(repo, &["worktree", "remove", &path])
            .map_err(|e| format!("git worktree remove failed: {e}"))?;
    }
    let branch_deleted = check.unmerged == 0 && delete_branch(repo, &worktree.branch);
    Ok(Removed {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        branch_deleted,
    })
}

// --- Adopted worktrees (see crate::changes) ----------------------------------

/// A linked worktree as `git worktree list` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// `None`: detached.
    pub branch: Option<String>,
    pub head: String,
}

/// The linked worktrees of the repo at `repo` (its main one left out).
pub fn linked_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let out = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut all = Vec::new();
    for block in out.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        let mut head = String::new();
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                branch = Some(b.to_owned());
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                head = h.to_owned();
            }
        }
        if let Some(path) = path {
            all.push(WorktreeEntry { path, branch, head });
        }
    }
    // The first is the main worktree.
    Ok(all.into_iter().skip(1).collect())
}

/// For a linked worktree at `dir`: its main checkout (the repo) and its
/// checked-out branch. Refused for a main checkout, a detached HEAD, or
/// no repo at all.
pub fn linked_worktree_of(dir: &Path) -> Result<(PathBuf, String), String> {
    let git_dir = git(dir, &["rev-parse", "--path-format=absolute", "--git-dir"])
        .map_err(|_| format!("{} is not in a git repo", dir.display()))?;
    let common = common_dir(dir)?;
    let git_dir = PathBuf::from(git_dir.trim())
        .canonical()
        .map_err(|e| e.to_string())?;
    if git_dir == common {
        return Err(format!(
            "{} is a repo's main checkout, not a linked worktree",
            dir.display()
        ));
    }
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    if PathBuf::from(top.trim()).canonical().ok().as_deref() != dir.canonical().ok().as_deref() {
        return Err(format!(
            "{} is inside a worktree, not its top",
            dir.display()
        ));
    }
    let branch = git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).map_err(|_| {
        format!(
            "{} has a detached HEAD: check out a branch first",
            dir.display()
        )
    })?;
    let repo = common
        .parent()
        .ok_or_else(|| format!("{} has no parent", common.display()))?
        .to_path_buf();
    Ok((repo, branch.trim().to_owned()))
}

/// What `branch` was cut from, by its reflog's first entry ("branch:
/// Created from X"), when that names a branch.
pub fn created_from(repo: &Path, branch: &str) -> Option<String> {
    let out = git(
        repo,
        &[
            "reflog",
            "show",
            "--format=%gs",
            &format!("refs/heads/{branch}"),
        ],
    )
    .ok()?;
    let first = out.lines().last()?.trim();
    let from = first.strip_prefix("branch: Created from ")?.trim();
    let from = from.strip_prefix("refs/heads/").unwrap_or(from);
    (from != "HEAD"
        && git_ok(
            repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{from}"),
            ],
        ))
    .then(|| from.to_owned())
}

/// `branch`'s upstream, as a local branch name, if it tracks one.
pub fn upstream_branch(repo: &Path, branch: &str) -> Option<String> {
    git(
        repo,
        &[
            "rev-parse",
            "--abbrev-ref",
            &format!("{branch}@{{upstream}}"),
        ],
    )
    .ok()
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_repository_has_one_key_whatever_its_url_form() {
        let key = "github.com/Owner/repo";
        for url in [
            "git@github.com:Owner/repo.git",
            "ssh://git@github.com/Owner/repo",
            "ssh://git@github.com:22/Owner/repo.git",
            "https://github.com/Owner/repo.git",
            "https://user@GitHub.com/Owner/repo/",
        ] {
            assert_eq!(repository_key(url), key, "{url}");
        }
        assert_ne!(repository_key("https://github.com/owner/repo"), key);
        assert_eq!(repository_key("/srv/git/repo.git"), "/srv/git/repo");
    }

    fn run(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// `<tmp>/code/app` with one commit on `main`.
    fn repo(tmp: &Path) -> PathBuf {
        let repo = tmp.join("code").join("app");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README"), "hi\n").unwrap();
        run(&repo, &["add", "README"]);
        run(&repo, &["commit", "-q", "-m", "init"]);
        repo.canonical().unwrap()
    }

    #[test]
    fn a_linked_worktree_names_its_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        assert_eq!(linked_worktree_main(&main), None);
        let linked = tmp.path().join("code").join("app.worktrees").join("x");
        run(
            &main,
            &["worktree", "add", "-q", "-b", "x", linked.to_str().unwrap()],
        );
        assert_eq!(linked_worktree_main(&linked), Some(main.clone()));
        assert_eq!(linked_worktree_main(&main.join("sub-missing")), None);
        assert_eq!(linked_worktree_main(tmp.path()), None);
    }

    /// `git init --separate-git-dir`: the git dir lives elsewhere (not
    /// named `.git`); worktrees still go beside the folder, and a linked
    /// one names the folder as its main checkout.
    #[test]
    fn a_separate_git_dir_keeps_worktrees_beside_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("gitdirs").join("proj.git");
        let folder = tmp.path().join("sep").join("proj");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        run(
            &folder,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                store.to_str().unwrap(),
            ],
        );
        std::fs::write(folder.join("README"), "hi\n").unwrap();
        run(&folder, &["add", "README"]);
        run(&folder, &["commit", "-q", "-m", "init"]);
        let folder = folder.canonical().unwrap();
        let sep = folder.parent().unwrap().to_path_buf();
        assert_eq!(worktrees_dir(&folder).unwrap(), sep.join("proj.worktrees"));
        let plan = plan(&folder, "t1", "", None).unwrap();
        assert_eq!(plan.path, sep.join("proj.worktrees").join("t1"));
        let wt = create(&folder, &plan).unwrap();
        assert_eq!(main_worktree(&folder).unwrap(), (folder.clone(), false));
        // From the linked worktree git cannot tell where the folder is:
        // refused, never the git dir taken for it.
        let err = main_worktree(&wt.path).unwrap_err();
        assert!(err.contains("separate-git-dir"), "{err}");
        assert_eq!(linked_worktree_main(&wt.path), None);
        assert!(super::plan(&wt.path, "t2", "", None).is_err());
    }

    #[test]
    fn a_bare_repos_worktrees_go_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let src = repo(tmp.path());
        let bare = tmp.path().join("srv").join("app.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        run(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let bare = bare.canonical().unwrap();
        assert_eq!(main_worktree(&bare).unwrap(), (bare.clone(), true));
        assert_eq!(
            worktrees_dir(&bare).unwrap(),
            bare.parent().unwrap().join("app.worktrees")
        );
    }

    #[test]
    fn task_names_are_directory_and_branch_safe() {
        assert_eq!(validate_task(" fix-login ").unwrap(), "fix-login");
        assert_eq!(validate_task("v1.2_rc").unwrap(), "v1.2_rc");
        for bad in [
            "", "a/b", "-x", ".x", "a..b", "x.lock", "x.", "a b", "../up", "é",
        ] {
            assert!(validate_task(bad).is_err(), "{bad:?}");
        }
        assert!(validate_task(&"a".repeat(MAX_TASK_CHARS + 1)).is_err());
        assert_eq!(validate_prefix("agent/").unwrap(), "agent/");
        assert_eq!(validate_prefix("").unwrap(), "");
        for bad in ["/x", "a..b", "a//b", "a b", "-x"] {
            assert!(validate_prefix(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn worktrees_are_siblings_of_the_main_checkout_even_from_a_linked_one() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let plan = plan(&repo, "fix-login", "", None).unwrap();
        let code = repo.parent().unwrap();
        assert_eq!(plan.path, code.join("app.worktrees").join("fix-login"));
        assert_eq!(plan.branch, "fix-login");
        assert_eq!(plan.base, "main");
        let wt = create(&repo, &plan).unwrap();
        assert!(wt.path.join("README").is_file());
        assert!(!wt.path.starts_with(&repo));
        // Cutting from inside the linked worktree still lands beside the
        // main checkout, never in `app.worktrees/fix-login.worktrees`.
        let nested = super::plan(&wt.path, "second", "agent/", None).unwrap();
        assert_eq!(nested.path, code.join("app.worktrees").join("second"));
        assert_eq!(nested.branch, "agent/second");
        assert_eq!(nested.base, "fix-login");
        // Taken names are refused before git is asked.
        let err = super::plan(&repo, "fix-login", "", None).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        std::fs::create_dir_all(code.join("app.worktrees").join("other")).unwrap();
        let err = super::plan(&repo, "other", "", None).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        run(&repo, &["branch", "taken"]);
        let err = super::plan(&repo, "taken", "", None).unwrap_err();
        assert!(err.contains("branch taken already exists"), "{err}");
        let err = super::plan(&repo, "x", "", Some("nope")).unwrap_err();
        assert!(err.contains("names no branch"), "{err}");
        let err = super::plan(&repo, "x", "", Some("--force")).unwrap_err();
        assert!(err.contains("not a branch"), "{err}");
    }

    #[test]
    fn a_repo_without_commits_cannot_be_cut_from() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("empty");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        let err = plan(&repo, "x", "", None).unwrap_err();
        assert!(err.contains("no commits"), "{err}");
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(plan(&plain, "x", "", None).is_err());
    }

    #[test]
    fn status_counts_changes_and_ahead_behind_against_the_base() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let wt = create(&repo, &plan(&repo, "feat", "", Some("main")).unwrap()).unwrap();
        let s = status(&wt.path, Some(&wt.base)).unwrap();
        assert_eq!(s.branch.as_deref(), Some("feat"));
        assert_eq!((s.dirty, s.untracked, s.ahead, s.behind), (0, 0, 0, 0));
        assert_eq!(s.against.as_deref(), Some("main"));
        std::fs::write(wt.path.join("README"), "changed\n").unwrap();
        std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
        run(&wt.path, &["add", "new.txt"]);
        run(&wt.path, &["commit", "-q", "-m", "one"]);
        std::fs::write(wt.path.join("loose"), "x\n").unwrap();
        std::fs::write(repo.join("main-only"), "x\n").unwrap();
        run(&repo, &["add", "main-only"]);
        run(&repo, &["commit", "-q", "-m", "main moves"]);
        let s = status(&wt.path, Some("main")).unwrap();
        assert_eq!((s.dirty, s.untracked, s.ahead, s.behind), (1, 1, 1, 1));
        // No base and no upstream: nothing to count against.
        let s = status(&repo, None).unwrap();
        assert_eq!((s.ahead, s.behind, s.against), (0, 0, None));
    }

    #[test]
    fn removal_refuses_lost_work_unless_forced_and_keeps_unmerged_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());

        // Clean and merged: worktree and branch both go.
        let clean = create(&repo, &plan(&repo, "clean", "", None).unwrap()).unwrap();
        assert!(removal_check(&clean).unwrap().refusal().is_none());
        let removed = remove(&clean, false).unwrap();
        assert!(removed.branch_deleted);
        assert!(!clean.path.exists());
        // It was the only one: no empty `<repo>.worktrees` is left behind.
        assert!(!clean.path.parent().unwrap().exists());
        assert!(!git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/clean"]
        ));

        // Dirty: refused with what would be lost.
        let dirty = create(&repo, &plan(&repo, "dirty", "", None).unwrap()).unwrap();
        std::fs::write(dirty.path.join("README"), "edit\n").unwrap();
        std::fs::write(dirty.path.join("scratch"), "x\n").unwrap();
        let err = remove(&dirty, false).unwrap_err();
        assert!(
            err.contains("1 uncommitted change and 1 untracked file"),
            "{err}"
        );
        assert!(dirty.path.exists());
        let forced = remove(&dirty, true).unwrap();
        assert!(!dirty.path.exists());
        assert!(
            forced.branch_deleted,
            "no commits beyond main: nothing lost"
        );

        // Unmerged commits: refused; forced, the branch survives.
        let ahead = create(&repo, &plan(&repo, "ahead", "", None).unwrap()).unwrap();
        std::fs::write(ahead.path.join("work"), "x\n").unwrap();
        run(&ahead.path, &["add", "work"]);
        run(&ahead.path, &["commit", "-q", "-m", "work"]);
        let check = removal_check(&ahead).unwrap();
        assert_eq!(check.unmerged, 1);
        let err = remove(&ahead, false).unwrap_err();
        assert!(err.contains("1 commit not in main"), "{err}");
        let forced = remove(&ahead, true).unwrap();
        assert!(!forced.branch_deleted);
        assert!(git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/ahead"]
        ));

        // Merged later: removable without force.
        let merged = create(&repo, &plan(&repo, "merged", "", None).unwrap()).unwrap();
        std::fs::write(merged.path.join("m"), "x\n").unwrap();
        run(&merged.path, &["add", "m"]);
        run(&merged.path, &["commit", "-q", "-m", "m"]);
        run(&repo, &["merge", "-q", "--ff-only", "merged"]);
        assert!(removal_check(&merged).unwrap().refusal().is_none());
        assert!(remove(&merged, false).unwrap().branch_deleted);

        // A directory deleted by hand: only git's record is pruned.
        let gone = create(&repo, &plan(&repo, "gone", "", None).unwrap()).unwrap();
        std::fs::remove_dir_all(&gone.path).unwrap();
        let check = removal_check(&gone).unwrap();
        assert!(check.missing);
        remove(&gone, false).unwrap();
        let list = git(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains("gone"), "{list}");

        // With a sibling left, the shared directory stays.
        let one = create(&repo, &plan(&repo, "one", "", None).unwrap()).unwrap();
        let two = create(&repo, &plan(&repo, "two", "", None).unwrap()).unwrap();
        remove(&one, false).unwrap();
        assert!(two.path.exists());
        remove(&two, false).unwrap();
        assert!(!two.path.parent().unwrap().exists());
    }

    #[test]
    fn a_deleted_base_still_counts_commits_no_other_branch_has() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        run(&repo, &["branch", "feat-a"]);
        let wt = create(&repo, &plan(&repo, "wt", "", Some("feat-a")).unwrap()).unwrap();
        for n in 0..3 {
            let file = format!("w{n}");
            std::fs::write(wt.path.join(&file), "x\n").unwrap();
            run(&wt.path, &["add", &file]);
            run(&wt.path, &["commit", "-q", "-m", &file]);
        }
        // The base is merged elsewhere and deleted: the 3 commits are on
        // no other branch, so removal is refused and a forced one keeps
        // the branch.
        run(&repo, &["branch", "-D", "feat-a"]);
        let check = removal_check(&wt).unwrap();
        assert_eq!(check.unmerged, 3);
        let err = remove(&wt, false).unwrap_err();
        assert!(err.contains("3 commits not in feat-a"), "{err}");
        assert!(err.contains("the branch wt is kept"), "{err}");
        assert!(wt.path.exists());
        let forced = remove(&wt, true).unwrap();
        assert!(!forced.branch_deleted);
        assert!(git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/wt"]
        ));

        // Once another branch holds them, nothing is lost.
        let wt2 = create(&repo, &plan(&repo, "wt2", "", Some("main")).unwrap()).unwrap();
        std::fs::write(wt2.path.join("y"), "y\n").unwrap();
        run(&wt2.path, &["add", "y"]);
        run(&wt2.path, &["commit", "-q", "-m", "y"]);
        run(&repo, &["branch", "keep", "wt2"]);
        let gone = WorktreeRef {
            base: "deleted-base".into(),
            ..wt2.clone()
        };
        assert_eq!(removal_check(&gone).unwrap().unmerged, 0);
    }

    #[test]
    fn the_refusal_says_what_a_forced_removal_does_with_the_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let wt = create(&repo, &plan(&repo, "only-untracked", "", None).unwrap()).unwrap();
        std::fs::write(wt.path.join("scratch"), "x\n").unwrap();
        let why = removal_check(&wt).unwrap().refusal().unwrap();
        assert!(why.contains("1 untracked file"), "{why}");
        assert!(
            why.contains("the branch only-untracked is deleted too"),
            "{why}"
        );
        assert!(!why.contains("is kept"), "{why}");
        assert!(remove(&wt, true).unwrap().branch_deleted);
    }

    #[test]
    fn a_subdirectory_of_a_repo_is_named_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let sub = repo.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let why = not_a_repo_root(&sub);
        assert!(why.contains("is inside the git repository"), "{why}");
        assert!(why.contains(&repo.display().to_string()), "{why}");
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(not_a_repo_root(&plain).contains("is not a git repository"));
    }

    struct Owner {
        watch: GitWatch,
        keys: Vec<(BadgeKey, bool)>,
        changed: Mutex<u32>,
    }

    impl BadgeSource for Owner {
        fn git_watch(&self) -> &GitWatch {
            &self.watch
        }
        fn badge_keys(&self) -> Vec<(BadgeKey, bool)> {
            self.keys.clone()
        }
        fn badges_changed(&self) {
            *self.changed.lock().unwrap() += 1;
        }
    }

    #[test]
    fn delayed_nudges_are_read_by_the_watcher_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let key = BadgeKey {
            dir: repo.clone(),
            base: None,
        };
        let owner = Arc::new(Owner {
            watch: GitWatch::default(),
            keys: vec![(key.clone(), true)],
            changed: Mutex::new(0),
        });
        spawn_watcher(&owner);
        let deadline = Instant::now() + Duration::from_secs(10);
        while owner.watch.get(&key).is_none() {
            assert!(Instant::now() < deadline, "first read");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::write(repo.join("new"), "x\n").unwrap();
        // Many delayed nudges coalesce on the one thread; one is read
        // once due (well before the slow sweep).
        for _ in 0..1000 {
            owner
                .watch
                .nudge_after(key.clone(), &[Duration::from_millis(900)]);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while owner.watch.get(&key).is_none_or(|s| s.untracked == 0) {
            assert!(Instant::now() < deadline, "delayed read");
            std::thread::sleep(Duration::from_millis(20));
        }
        owner.watch.stop();
    }

    #[test]
    fn branches_lists_local_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        run(&repo, &["branch", "dev"]);
        let mut names = branches(&repo);
        names.sort();
        assert_eq!(names, ["dev", "main"]);
    }

    #[test]
    fn a_clone_is_a_repo_of_its_own_and_keeps_unlanded_work() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let base = commit_id(&repo, "HEAD").unwrap();
        let mut plan = plan(&repo, "part", "", None).unwrap();
        plan.start = Some(base.clone());
        let clone = clone_guarded(&repo, &plan).unwrap();
        assert!(clone.is_clone() && clone.path.join(".git").is_dir());
        assert_eq!(clone.base, base);
        assert_eq!(common_dir(&clone.path).unwrap(), clone.path.join(".git"));
        // Nothing of the repo reachable from it: no remote.
        assert!(origin_url(&clone.path).is_none());
        // Its own refs: moving its main moves no branch of the repo.
        std::fs::write(clone.path.join("x"), "x\n").unwrap();
        run(&clone.path, &["add", "x"]);
        run(&clone.path, &["commit", "-q", "-m", "x"]);
        run(&clone.path, &["update-ref", "refs/heads/main", "HEAD"]);
        assert_eq!(commit_id(&repo, "main").unwrap(), base);
        // Its commit lives only there: not removed, even forced.
        let refused = remove(&clone, true).unwrap_err();
        assert!(refused.contains("live nowhere else"), "{refused}");
        // Fetched into the repo as its branch name, then removable.
        let head = commit_id(&clone.path, "HEAD").unwrap();
        assert_eq!(fetch_branch(&repo, &clone.path, "part", &[]).unwrap(), head);
        assert_eq!(commit_id(&repo, "main").unwrap(), base);
        run(&clone.path, &["reset", "-q", "--hard", &base]);
        let removed = remove(&clone, false).unwrap();
        assert!(!clone.path.exists(), "{removed:?}");
        assert_eq!(commit_id(&repo, "part").unwrap(), head, "the branch stays");
    }
}
