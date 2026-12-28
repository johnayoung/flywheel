use crate::review::runner;
use crate::util::Canonical;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

pub const MAX_TASK_CHARS: usize = 64;
pub const SLOW_REFRESH: Duration = Duration::from_secs(20);
const NUDGE_DEBOUNCE: Duration = Duration::from_millis(750);
const MAX_BRANCHES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<crate::sweep::reap::Link>,
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreePlan {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    #[serde(skip)]
    pub start: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatus {
    pub branch: Option<String>,
    pub dirty: u32,
    pub untracked: u32,
    pub ahead: u32,
    pub behind: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub against: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemovalCheck {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    pub missing: bool,
    pub dirty: u32,
    pub untracked: u32,
    pub unmerged: u32,
}

impl RemovalCheck {
    pub fn refusal(&self) -> Option<String> {
        self.refusal_advising("commit and merge them first, or force the removal")
    }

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Removed {
    pub path: PathBuf,
    pub branch: String,
    pub branch_deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_dir: Option<String>,
}

fn plural(n: u32, word: &str) -> String {
    crate::util::plural(n as usize, word)
}

const GIT_TIMEOUT: Duration = Duration::from_secs(300);
const GIT_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut full = vec!["-C".to_owned(), dir.to_string_lossy().into_owned()];
    full.extend(args.iter().map(|a| (*a).to_owned()));
    let output = runner::run(&runner::Spec {
        program: "git",
        dir: Path::new("/"),
        args: full,
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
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

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git(dir, args).is_ok()
}

pub fn git_answer(dir: &Path, args: &[&str]) -> Result<(bool, String), String> {
    let mut full = vec!["-C".to_owned(), dir.to_string_lossy().into_owned()];
    full.extend(args.iter().map(|a| (*a).to_owned()));
    let output = runner::run(&runner::Spec {
        program: "git",
        dir: Path::new("/"),
        args: full,
        stdin: None,
        timeout: GIT_TIMEOUT,
        limit: GIT_OUTPUT_LIMIT,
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

pub fn origin_url(dir: &Path) -> Option<String> {
    match git_answer(dir, &["remote", "get-url", "origin"]) {
        Ok((true, url)) if !url.trim().is_empty() => Some(url.trim().to_owned()),
        _ => None,
    }
}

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

pub fn refuse_links(dir: &Path) -> Result<(), String> {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    let Some((top, text)) = dir
        .ancestors()
        .find(|d| d.join(".git").symlink_metadata().is_ok())
        .and_then(|top| Some((top, read(top.join(".git"))?)))
    else {
        return Ok(());
    };
    let Some(own) = text.strip_prefix("gitdir:").map(|d| top.join(d.trim())) else {
        return Ok(());
    };
    let Some(common) =
        read(own.join("commondir")).and_then(|c| own.join(c.trim()).canonical().ok())
    else {
        return Ok(());
    };
    let refuse = |path: &Path| {
        Err(format!(
            "{} is a link, and git would write through it, so the git command was not run: \
             remove the link first",
            path.display()
        ))
    };
    let mut folders = vec![own.clone()];
    while let Some(folder) = folders.pop() {
        let entries =
            std::fs::read_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", folder.display()))?;
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            if kind.is_symlink() {
                return refuse(&entry.path());
            }
            if kind.is_dir() && entry.path() != own.join("modules") {
                folders.push(entry.path());
            }
        }
    }
    for name in ["HEAD", "rebase-merge/head-name", "rebase-apply/head-name"] {
        let Some(text) = read(own.join(name)) else {
            continue;
        };
        let branch = text.trim().trim_start_matches("ref: ");
        if !branch.starts_with("refs/") {
            continue;
        }
        for path in [common.join(branch), common.join("logs").join(branch)] {
            if path.is_symlink() {
                return refuse(&path);
            }
        }
    }
    Ok(())
}

pub fn fetch_origin(dir: &Path) -> Result<(), String> {
    refuse_links(dir)?;
    git(dir, &["fetch", "--quiet", "origin"]).map(|_| ())
}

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

pub fn worktrees_dir(repo: &Path) -> Result<PathBuf, String> {
    let (parent, name) = main_checkout(repo)?;
    Ok(parent.join(format!("{name}.worktrees")))
}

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
    if branch_exists(repo, &branch) {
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

fn current_base(repo: &Path) -> Result<String, String> {
    if let Ok(branch) = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        && !branch.is_empty()
    {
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

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git_ok(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
}

pub fn create(repo: &Path, plan: &WorktreePlan) -> Result<WorktreeRef, String> {
    if let Some(dir) = plan.path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let path = plan.path.to_string_lossy().into_owned();
    git(
        repo,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            &plan.branch,
            &path,
            plan.start.as_deref().unwrap_or(&plan.base),
        ],
    )
    .map_err(|e| format!("git worktree add failed: {e}"))?;
    let path = plan.path.canonical().unwrap_or_else(|_| plan.path.clone());
    Ok(WorktreeRef {
        link: crate::sweep::reap::Link::read(&path),
        repo: repo.to_path_buf(),
        path,
        branch: plan.branch.clone(),
        base: plan.base.clone(),
    })
}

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
    if let Some(base) = base
        && let Ok(counts) = git(
            dir,
            &[
                "rev-list",
                "--left-right",
                "--count",
                &format!("{base}...HEAD"),
            ],
        )
    {
        let mut parts = counts.split_whitespace();
        status.behind = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        status.ahead = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        status.against = Some(base.to_owned());
    }
    Ok(status)
}

fn has_ref(repo: &Path, full: &str) -> Result<bool, String> {
    let there = repo
        .try_exists()
        .map_err(|e| format!("cannot read {}: {e}", repo.display()))?;
    if !there {
        return Ok(false);
    }
    git_answer(repo, &["show-ref", "--verify", "--quiet", full]).map(|(found, _)| found)
}

fn unmerged(repo: &Path, branch: &str, base: &str) -> Result<u32, String> {
    let branch_ref = format!("refs/heads/{branch}");
    if !has_ref(repo, &branch_ref)? {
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
                &format!("--exclude={branch}"),
                "--branches",
            ],
        )?
    };
    Ok(out.trim().parse().unwrap_or(0))
}

pub fn uncontained(repo: &Path, branch: &str, base: &str) -> Result<u32, String> {
    let branch_ref = format!("refs/heads/{branch}");
    if !has_ref(repo, &branch_ref)? {
        return Ok(0);
    }
    let base_commit = format!("{base}^{{commit}}");
    let mut args = vec!["rev-list", "--count", branch_ref.as_str(), "--not"];
    if git_ok(repo, &["rev-parse", "--verify", "--quiet", &base_commit]) {
        args.push(base);
    }
    let exclude = format!("--exclude={branch}");
    args.extend([exclude.as_str(), "--branches", "--remotes"]);
    Ok(git(repo, &args)?.trim().parse().unwrap_or(0))
}

pub fn in_checkout(dir: &Path) -> bool {
    dir.ancestors().any(|at| {
        let git = at.join(".git");
        match std::fs::read_dir(&git) {
            Ok(mut entries) => entries.next().is_some(),
            Err(_) => !matches!(git.try_exists(), Ok(false)),
        }
    })
}

pub fn removal_check(worktree: &WorktreeRef) -> Result<RemovalCheck, String> {
    let missing = matches!(worktree.path.try_exists(), Ok(false));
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
        unmerged: unmerged(git_dir, &worktree.branch, &worktree.base)?,
    })
}

pub fn remove(worktree: &WorktreeRef, force: bool, state_dir: &Path) -> Result<Removed, String> {
    let check = removal_check(worktree)?;
    if !force && let Some(why) = check.refusal() {
        return Err(why);
    }
    let repo = &worktree.repo;
    if !repo.is_dir() {
        return Err(format!(
            "repo {} is gone; remove {} by hand",
            repo.display(),
            worktree.path.display()
        ));
    }
    let build_dir = detach(repo, &worktree.path, force, state_dir)?;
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
        build_dir,
    })
}

pub fn delete_branch(repo: &Path, branch: &str) -> bool {
    try_delete_branch(repo, branch).is_ok()
}

pub fn try_delete_branch(repo: &Path, branch: &str) -> Result<(), String> {
    let full = format!("refs/heads/{branch}");
    if !git_ok(repo, &["show-ref", "--verify", "--quiet", &full]) {
        return Err(format!("{full} does not exist"));
    }
    git(repo, &["branch", "-D", "--", branch]).map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BadgeKey {
    pub dir: PathBuf,
    pub base: Option<String>,
}

struct Badge {
    status: Option<GitStatus>,
    at: Instant,
}

#[derive(Default)]
pub struct GitWatch {
    cache: Mutex<HashMap<BadgeKey, Badge>>,
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
}

enum Wake {
    Now(BadgeKey),
    At(Instant, BadgeKey),
}

const MAX_DELAYED: usize = 256;

impl GitWatch {
    pub fn get(&self, key: &BadgeKey) -> Option<GitStatus> {
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .and_then(|b| b.status.clone())
    }

    pub fn nudge(&self, key: BadgeKey) {
        self.send(Wake::Now(key));
    }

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

    pub fn stop(&self) {
        self.wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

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

pub trait BadgeSource: Send + Sync + 'static {
    fn git_watch(&self) -> &GitWatch;
    fn badge_keys(&self) -> Vec<(BadgeKey, bool)>;
    fn badges_changed(&self);
}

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
            let mut sweep = true;
            let mut delayed: Vec<(Instant, BadgeKey)> = Vec::new();
            let take = |message: Wake,
                        nudged: &mut Vec<BadgeKey>,
                        delayed: &mut Vec<(Instant, BadgeKey)>| {
                match message {
                    Wake::Now(key) => nudged.push(key),
                    Wake::At(at, key) => {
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

pub fn common_dir(dir: &Path) -> Result<PathBuf, String> {
    let out = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    PathBuf::from(out.trim())
        .canonical()
        .map_err(|e| format!("{}: {e}", out.trim()))
}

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

pub fn is_ancestor(dir: &Path, ancestor: &str, of: &str) -> bool {
    git_ok(dir, &["merge-base", "--is-ancestor", ancestor, of])
}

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
    }) else {
        return HashMap::new();
    };
    ids.stdout_text()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(patch, sha)| (sha.trim().to_owned(), patch.to_owned()))
        .collect()
}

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

pub fn unmerged_patches(repo: &Path, branch: &str, base: &str) -> Result<u32, String> {
    let out = git(repo, &["cherry", base, &format!("refs/heads/{branch}")])?;
    Ok(u32::try_from(out.lines().filter(|l| l.starts_with('+')).count()).unwrap_or(u32::MAX))
}

pub fn is_ignored(dir: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(dir).unwrap_or(path);
    git_ok(dir, &["check-ignore", "-q", "--", &rel.to_string_lossy()])
}

pub fn resolves(repo: &Path, rev: &str) -> bool {
    git_ok(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
}

pub fn delete_merged_branch(repo: &Path, branch: &str, base: &str) -> bool {
    let full = format!("refs/heads/{branch}");
    let Ok(tip) = git(repo, &["rev-parse", "--verify", "--quiet", &full]) else {
        return false;
    };
    let tip = tip.trim();
    let checked_out = git(repo, &["worktree", "list", "--porcelain"]).map_or(true, |out| {
        out.lines().any(|l| l == format!("branch {full}"))
    });
    !checked_out
        && resolves(repo, base)
        && is_ancestor(repo, tip, &format!("{base}^{{commit}}"))
        && git_ok(repo, &["update-ref", "-d", &full, tip])
}

pub fn remove_keeping_work(
    worktree: &WorktreeRef,
    state_dir: &Path,
    last_look: &dyn Fn() -> Result<(), String>,
) -> Result<Removed, String> {
    let check = removal_check(worktree)?;
    if check.dirty + check.untracked > 0 {
        return Err(format!(
            "{} has {} uncommitted change(s) and {} untracked file(s)",
            worktree.path.display(),
            check.dirty,
            check.untracked
        ));
    }
    last_look()?;
    let repo = &worktree.repo;
    let build_dir = detach(repo, &worktree.path, false, state_dir)?;
    let branch_deleted =
        check.unmerged == 0 && delete_merged_branch(repo, &worktree.branch, &worktree.base);
    Ok(Removed {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
        branch_deleted,
        build_dir,
    })
}

pub fn detach(
    repo: &Path,
    path: &Path,
    force: bool,
    state_dir: &Path,
) -> Result<Option<String>, String> {
    let top = path.canonical().unwrap_or_else(|_| path.to_path_buf());
    if path.is_dir() {
        let path = path.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&path);
        git(repo, &args).map_err(|e| format!("git worktree remove failed: {e}"))?;
    } else {
        git(repo, &["worktree", "prune"])?;
    }
    Ok(crate::budget::shared::forget(state_dir, &top))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
}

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
    Ok(all.into_iter().skip(1).collect())
}

pub fn main_checkout_of(worktree: &WorktreeRef) -> Option<PathBuf> {
    let main = |dir: &Path| match main_worktree(dir) {
        Ok((main, false)) => Some(main),
        Ok((_, true)) | Err(_) => None,
    };
    if worktree.path.canonical().ok()? != worktree.path {
        return None;
    }
    let checkout = main(&worktree.repo)?;
    let linked = linked_worktrees(&checkout)
        .ok()?
        .iter()
        .any(|w| w.path.canonical().is_ok_and(|path| path == worktree.path));
    (linked && main(&worktree.path).as_deref() == Some(checkout.as_path())).then_some(checkout)
}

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

    fn repo(tmp: &Path) -> PathBuf {
        let repo = tmp.join("code").join("app");
        std::fs::create_dir_all(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README"), "hi\n").unwrap();
        run(&repo, &["add", "README"]);
        run(&repo, &["commit", "-q", "-m", "init"]);
        repo.canonical().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn the_main_checkout_of_a_worktree_is_git_s_word_and_not_the_path_s() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let made = |task: &str| {
            let plan = plan(&repo, task, "", None).unwrap();
            create(&repo, &plan).unwrap()
        };
        let one = made("one");
        assert_eq!(main_checkout_of(&one), Some(repo.clone()));
        let nested = WorktreeRef {
            repo: one.path.clone(),
            ..made("two")
        };
        assert_eq!(main_checkout_of(&nested), Some(repo.clone()));

        let beside = one.path.with_file_name("beside");
        std::fs::create_dir(&beside).unwrap();
        run(&beside, &["init", "-q", "-b", "main"]);
        let at = |path: &Path| WorktreeRef {
            path: path.to_path_buf(),
            ..one.clone()
        };
        assert_eq!(main_checkout_of(&at(&beside)), None);
        assert_eq!(main_checkout_of(&at(&repo)), None);
        assert_eq!(main_checkout_of(&at(&one.path.join("sub"))), None);

        let link = one.path.with_file_name("link");
        std::os::unix::fs::symlink(&one.path, &link).unwrap();
        assert_eq!(main_checkout_of(&at(&link)), None);
        std::fs::copy(one.path.join(".git"), beside.join("pointer")).unwrap();
        std::fs::remove_dir_all(beside.join(".git")).unwrap();
        std::fs::rename(beside.join("pointer"), beside.join(".git")).unwrap();
        assert_eq!(main_checkout_of(&at(&beside)), None);
    }

    #[cfg(unix)]
    #[test]
    fn links_git_would_write_through_are_refused() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let made = create(&repo, &plan(&repo, "one", "", None).unwrap()).unwrap();
        let (wt, branch) = (made.path, made.branch);
        let own = PathBuf::from(
            git(&wt, &["rev-parse", "--absolute-git-dir"])
                .unwrap()
                .trim(),
        );
        let common = repo.join(".git");
        refuse_links(&wt).unwrap();
        refuse_links(&repo).unwrap();
        let outside = tmp.path().join("outside");
        for link in [
            own.join("COMMIT_EDITMSG"),
            own.join("logs/HEAD"),
            common.join("logs").join(format!("refs/heads/{branch}")),
        ] {
            fs::write(&outside, "keep me\n").unwrap();
            let kept = fs::read(&link).ok();
            if kept.is_some() {
                fs::remove_file(&link).unwrap();
            }
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let refused = refuse_links(&wt).unwrap_err();
            assert!(
                refused.contains(&format!("{} is a link", link.display())),
                "{refused}"
            );
            assert!(fetch_origin(&wt).unwrap_err().contains("is a link"));
            run(
                &wt,
                &["commit", "-q", "--allow-empty", "-m", "through the link"],
            );
            assert_ne!(
                fs::read_to_string(&outside).unwrap(),
                "keep me\n",
                "{}",
                link.display()
            );
            fs::remove_file(&link).unwrap();
            if let Some(kept) = kept {
                fs::write(&link, kept).unwrap();
            }
            refuse_links(&wt).unwrap();
        }
    }

    #[test]
    fn unmerged_commits_another_branch_holds_are_not_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path());
        run(&main, &["checkout", "-q", "-b", "feat"]);
        for file in ["a", "b"] {
            std::fs::write(main.join(file), "x\n").unwrap();
            run(&main, &["add", file]);
            run(&main, &["commit", "-q", "-m", file]);
        }
        run(&main, &["checkout", "-q", "main"]);
        assert_eq!(unmerged(&main, "feat", "main").unwrap(), 2);
        assert_eq!(uncontained(&main, "feat", "main").unwrap(), 2);
        run(&main, &["branch", "batch", "feat~1"]);
        assert_eq!(uncontained(&main, "feat", "main").unwrap(), 1);
        run(&main, &["update-ref", "refs/remotes/origin/feat", "feat"]);
        assert_eq!(uncontained(&main, "feat", "main").unwrap(), 0);
        assert_eq!(uncontained(&main, "feat", "no-such-base").unwrap(), 0);
        assert_eq!(uncontained(&main, "gone", "main").unwrap(), 0);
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
        let nested = super::plan(&wt.path, "second", "agent/", None).unwrap();
        assert_eq!(nested.path, code.join("app.worktrees").join("second"));
        assert_eq!(nested.branch, "agent/second");
        assert_eq!(nested.base, "fix-login");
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
        let s = status(&repo, None).unwrap();
        assert_eq!((s.ahead, s.behind, s.against), (0, 0, None));
    }

    #[test]
    fn removal_refuses_lost_work_unless_forced_and_keeps_unmerged_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path());
        let state = tmp.path().join("state");

        let clean = create(&repo, &plan(&repo, "clean", "", None).unwrap()).unwrap();
        assert!(removal_check(&clean).unwrap().refusal().is_none());
        let build = crate::budget::shared::dir_for(&state, &clean.path.canonical().unwrap());
        std::fs::create_dir_all(build.join("debug")).unwrap();
        let removed = remove(&clean, false, &state).unwrap();
        assert!(removed.branch_deleted);
        assert!(!build.exists(), "its build dir goes with it");
        assert!(removed.build_dir.is_some_and(|s| s.starts_with("deleted")));
        assert!(!clean.path.exists());
        assert!(!clean.path.parent().unwrap().exists());
        assert!(!git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/clean"]
        ));

        let dirty = create(&repo, &plan(&repo, "dirty", "", None).unwrap()).unwrap();
        let build = crate::budget::shared::dir_for(&state, &dirty.path.canonical().unwrap());
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(dirty.path.join("README"), "edit\n").unwrap();
        std::fs::write(dirty.path.join("scratch"), "x\n").unwrap();
        let err = remove(&dirty, false, &state).unwrap_err();
        assert!(
            err.contains("1 uncommitted change and 1 untracked file"),
            "{err}"
        );
        assert!(dirty.path.exists());
        assert!(build.exists(), "a refused removal keeps the build dir");
        let forced = remove(&dirty, true, &state).unwrap();
        assert!(!dirty.path.exists());
        assert!(!build.exists());
        assert!(
            forced.branch_deleted,
            "no commits beyond main: nothing lost"
        );

        let ahead = create(&repo, &plan(&repo, "ahead", "", None).unwrap()).unwrap();
        std::fs::write(ahead.path.join("work"), "x\n").unwrap();
        run(&ahead.path, &["add", "work"]);
        run(&ahead.path, &["commit", "-q", "-m", "work"]);
        let check = removal_check(&ahead).unwrap();
        assert_eq!(check.unmerged, 1);
        let err = remove(&ahead, false, &state).unwrap_err();
        assert!(err.contains("1 commit not in main"), "{err}");
        let forced = remove(&ahead, true, &state).unwrap();
        assert!(!forced.branch_deleted);
        assert!(git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/ahead"]
        ));

        let merged = create(&repo, &plan(&repo, "merged", "", None).unwrap()).unwrap();
        std::fs::write(merged.path.join("m"), "x\n").unwrap();
        run(&merged.path, &["add", "m"]);
        run(&merged.path, &["commit", "-q", "-m", "m"]);
        run(&repo, &["merge", "-q", "--ff-only", "merged"]);
        assert!(removal_check(&merged).unwrap().refusal().is_none());
        assert!(remove(&merged, false, &state).unwrap().branch_deleted);

        let gone = create(&repo, &plan(&repo, "gone", "", None).unwrap()).unwrap();
        let build = crate::budget::shared::dir_for(&state, &gone.path);
        std::fs::create_dir_all(&build).unwrap();
        std::fs::remove_dir_all(&gone.path).unwrap();
        let check = removal_check(&gone).unwrap();
        assert!(check.missing);
        remove(&gone, false, &state).unwrap();
        assert!(!build.exists(), "a pruned worktree's build dir goes too");
        let list = git(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains("gone"), "{list}");

        let one = create(&repo, &plan(&repo, "one", "", None).unwrap()).unwrap();
        let two = create(&repo, &plan(&repo, "two", "", None).unwrap()).unwrap();
        remove(&one, false, &state).unwrap();
        assert!(two.path.exists());
        remove(&two, false, &state).unwrap();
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
        run(&repo, &["branch", "-D", "feat-a"]);
        let check = removal_check(&wt).unwrap();
        assert_eq!(check.unmerged, 3);
        let err = remove(&wt, false, tmp.path()).unwrap_err();
        assert!(err.contains("3 commits not in feat-a"), "{err}");
        assert!(err.contains("the branch wt is kept"), "{err}");
        assert!(wt.path.exists());
        let forced = remove(&wt, true, tmp.path()).unwrap();
        assert!(!forced.branch_deleted);
        assert!(git_ok(
            &repo,
            &["show-ref", "--verify", "--quiet", "refs/heads/wt"]
        ));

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
        assert!(remove(&wt, true, tmp.path()).unwrap().branch_deleted);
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
}
