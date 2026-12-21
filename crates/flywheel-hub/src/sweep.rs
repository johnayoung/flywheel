pub mod disk;
pub mod procs;
pub mod prune;
pub mod reap;
pub mod rebuild;

use crate::util::Canonical;
use chrono::{DateTime, Utc};
use disk::DiskUse;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub const KEEP_FILE: &str = ".fw-keep-build";
pub const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
pub const SWEPT_EVENT: &str = "build.swept";
pub const SHORT_EVENT: &str = "build.sweep_short";
pub const CACHE_IDLE: Duration = Duration::from_secs(3600);
pub const LAST_FILE: &str = "build-sweep.json";

static ARTIFACTS_REMOVAL: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static ARTIFACTS_RELEASED: Condvar = Condvar::new();

pub(crate) struct ArtifactsHold(String);

pub(crate) fn hold_artifacts(id: &str) -> ArtifactsHold {
    let mut held = ARTIFACTS_REMOVAL
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while held.contains(id) {
        held = ARTIFACTS_RELEASED
            .wait(held)
            .unwrap_or_else(PoisonError::into_inner);
    }
    held.insert(id.to_owned());
    ArtifactsHold(id.to_owned())
}

impl Drop for ArtifactsHold {
    fn drop(&mut self) {
        ARTIFACTS_REMOVAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        ARTIFACTS_RELEASED.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SweepConfig {
    pub enabled: bool,
    pub high_watermark: u8,
    pub low_watermark: u8,
    pub merged_idle: Duration,
    pub stale_idle: Duration,
    pub worktree_idle: Duration,
}

impl Default for SweepConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            high_watermark: 90,
            low_watermark: 85,
            merged_idle: Duration::from_secs(86_400),
            stale_idle: Duration::from_secs(14 * 86_400),
            worktree_idle: Duration::from_secs(86_400),
        }
    }
}

impl SweepConfig {
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    Merged,
    Stale,
    Shared,
    Cache,
    Ended,
    Unused,
    Superseded,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Stale => "stale",
            Self::Shared => "shared",
            Self::Cache => "cache",
            Self::Ended => "ended",
            Self::Unused => "unused",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    WorktreeTarget,
    SharedBuild,
    BuildCache,
    CargoTarget,
    NodeModules,
    PythonVenv,
    GoModules,
    TaggedCache,
    ScratchLeftover,
    EvalTarget,
    EvalValidate,
    TargetProfile,
    StaleIncremental,
    IdleIncremental,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorktreeTarget => "worktree_target",
            Self::SharedBuild => "shared_build",
            Self::BuildCache => "build_cache",
            Self::CargoTarget => "cargo_target",
            Self::NodeModules => "node_modules",
            Self::PythonVenv => "python_venv",
            Self::GoModules => "go_modules",
            Self::TaggedCache => "tagged_cache",
            Self::ScratchLeftover => "scratch_leftover",
            Self::EvalTarget => "eval_target",
            Self::EvalValidate => "eval_validate",
            Self::TargetProfile => "target_profile",
            Self::StaleIncremental => "stale_incremental",
            Self::IdleIncremental => "idle_incremental",
        }
    }

    pub fn in_artifacts(self) -> bool {
        matches!(
            self,
            Self::CargoTarget
                | Self::NodeModules
                | Self::PythonVenv
                | Self::GoModules
                | Self::TaggedCache
                | Self::ScratchLeftover
        )
    }

    pub fn in_eval_cache(self) -> bool {
        matches!(self, Self::EvalTarget | Self::EvalValidate)
    }

    pub fn is_incremental(self) -> bool {
        matches!(self, Self::StaleIncremental | Self::IdleIncremental)
    }

    pub fn names_target(self) -> bool {
        !matches!(
            self,
            Self::WorktreeTarget | Self::SharedBuild | Self::BuildCache
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoBuild,
    NotLinked,
    Session,
    KeepMarker,
    Process,
    Running,
    Fresh,
    Uncertain,
    Detached,
    OnBase,
    Dirty,
    Unmerged,
    Locked,
    IgnoredFiles,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub path: PathBuf,
    pub repo: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub target: PathBuf,
    pub bytes: u64,
    pub newest: DateTime<Utc>,
    pub why: Why,
    pub kind: Kind,
    pub delete: bool,
    #[serde(skip)]
    pub dev: u64,
    #[serde(skip)]
    pub parts: Vec<(PathBuf, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kept {
    pub path: PathBuf,
    pub reason: Reason,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Deleted {
    pub path: PathBuf,
    pub repo: PathBuf,
    pub target: PathBuf,
    pub bytes: u64,
    pub why: Why,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub at: DateTime<Utc>,
    pub dry_run: bool,
    pub all: bool,
    pub disks: Vec<DiskUse>,
    pub candidates: Vec<Candidate>,
    pub kept: Vec<Kept>,
    pub deleted: Vec<Deleted>,
    pub skipped: Vec<Kept>,
    pub failed: Vec<Kept>,
    pub reclaimed_bytes: u64,
    pub reclaimed_by: BTreeMap<String, u64>,
    pub errors: Vec<String>,
    pub opaque_processes: usize,
    pub short: bool,
    pub worktrees: reap::Reap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    None,
    Forever,
    Until(DateTime<Utc>),
    Expired(DateTime<Utc>),
    Bad(String),
}

impl Marker {
    pub fn keeps(&self) -> bool {
        matches!(self, Self::Forever | Self::Until(_) | Self::Bad(_))
    }

    fn text(&self) -> String {
        match self {
            Self::None => "no keep marker".into(),
            Self::Forever => format!("{KEEP_FILE}, no expiry"),
            Self::Until(t) => format!("{KEEP_FILE} until {}", t.to_rfc3339()),
            Self::Expired(t) => format!("{KEEP_FILE} expired {}", t.to_rfc3339()),
            Self::Bad(why) => format!("{KEEP_FILE} cannot be read ({why}): kept"),
        }
    }
}

pub fn marker(dir: &Path, now: DateTime<Utc>) -> Marker {
    let path = dir.join(KEEP_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Marker::None,
        Err(e) => return Marker::Bad(e.to_string()),
        Ok(_) => {}
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => return Marker::Bad(e.to_string()),
    };
    let first = text.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return Marker::Forever;
    }
    match DateTime::parse_from_rfc3339(first) {
        Ok(t) => {
            let t = t.with_timezone(&Utc);
            if t > now {
                Marker::Until(t)
            } else {
                Marker::Expired(t)
            }
        }
        Err(e) => Marker::Bad(format!("first line {first:?} is not an RFC 3339 time: {e}")),
    }
}

pub fn write_keep(dir: &Path, until: Option<DateTime<Utc>>) -> Result<PathBuf, String> {
    let dir = dir
        .canonical()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let top = crate::git::git_answer(&dir, &["rev-parse", "--show-toplevel"])?;
    let top = match top {
        (true, top) => PathBuf::from(top.trim()),
        (false, _) => return Err(format!("{} is not in a git work tree", dir.display())),
    };
    if top.canonical().ok().as_deref() != Some(dir.as_path()) {
        return Err(format!(
            "{} is not the top of a git work tree (that is {})",
            dir.display(),
            top.display()
        ));
    }
    let path = dir.join(KEEP_FILE);
    let body = until.map_or_else(String::new, |t| {
        format!("{}\n", t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    });
    let tmp = dir.join(format!("{KEEP_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })?;
    Ok(path)
}

#[derive(Debug, Clone)]
struct Tree {
    path: PathBuf,
    repo: PathBuf,
    branch: Option<String>,
    head: String,
    default: Result<Option<String>, String>,
}

pub(crate) fn default_branch(main: &Path) -> Result<Option<String>, String> {
    use crate::git::git_answer;
    if let (true, remote) = git_answer(main, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])? {
        let remote = remote.trim().to_owned();
        if let Some(name) = remote.strip_prefix("refs/remotes/origin/") {
            let local = format!("refs/heads/{name}");
            if git_answer(main, &["show-ref", "--verify", "-q", &local])?.0 {
                return Ok(Some(local));
            }
        }
        return Ok(Some(remote));
    }
    match git_answer(main, &["symbolic-ref", "-q", "HEAD"])? {
        (true, head) => Ok(Some(head.trim().to_owned())),
        (false, _) => Ok(None),
    }
}

fn merged(main: &Path, head: &str, default: &str) -> Result<bool, String> {
    crate::git::git_answer(main, &["merge-base", "--is-ancestor", head, default])
        .map(|(yes, _)| yes)
}

fn trees(repos: &[PathBuf]) -> (Vec<Tree>, Vec<PathBuf>, Vec<String>) {
    let mut mains: Vec<PathBuf> = Vec::new();
    let mut errors = Vec::new();
    for repo in repos {
        match crate::git::main_worktree(repo) {
            Ok((_, true)) => {}
            Ok((main, false)) => {
                if !mains.contains(&main) {
                    mains.push(main);
                }
            }
            Err(e) => {
                if repo.join(".git").exists() {
                    errors.push(e);
                }
            }
        }
    }
    let mut out: Vec<Tree> = Vec::new();
    for main in &mains {
        let listed = match crate::git::linked_worktrees(main) {
            Ok(listed) => listed,
            Err(e) => {
                errors.push(format!("{}: {e}", main.display()));
                continue;
            }
        };
        let default = default_branch(main);
        for entry in listed {
            let Ok(path) = entry.path.canonical() else {
                continue;
            };
            if mains.contains(&path) || out.iter().any(|t| t.path == path) {
                continue;
            }
            out.push(Tree {
                path,
                repo: main.clone(),
                branch: entry.branch,
                head: entry.head,
                default: default.clone(),
            });
        }
    }
    (out, mains, errors)
}

const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

pub fn caches(roots: &[PathBuf]) -> Vec<PathBuf> {
    let tagged = rebuild::tagged;
    let own_target = |dir: &Path| dir.parent().is_some_and(|p| p.join("Cargo.toml").exists());
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, u8)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if tagged(&dir) {
            if !own_target(&dir) {
                found.push(dir);
            }
            continue;
        }
        if depth < 2
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            stack.extend(
                entries
                    .filter_map(Result::ok)
                    .map(|e| (e.path(), depth + 1)),
            );
        }
    }
    found.sort();
    found.dedup();
    found
}

fn is_linked(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.file_type().is_file())
}

fn in_use(
    dir: &Path,
    scan: &procs::Scan,
    sessions: &dyn Fn(&Path) -> Option<String>,
    now: DateTime<Utc>,
) -> Option<(Reason, String)> {
    if let Some(who) = sessions(dir) {
        return Some((Reason::Session, who));
    }
    let marker = marker(dir, now);
    if marker.keeps() {
        return Some((Reason::KeepMarker, marker.text()));
    }
    match scan.user_of(dir) {
        Err(why) => Some((Reason::Uncertain, format!("processes: {why}"))),
        Ok(Some(user)) => Some((Reason::Process, user.text())),
        Ok(None) => None,
    }
}

fn ago(t: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(t).unwrap_or_default().as_secs();
    crate::share::format_ttl(Duration::from_secs(secs - secs % 60))
}

pub struct Look<'a> {
    pub repos: &'a [PathBuf],
    pub folders: &'a [PathBuf],
    pub config: SweepConfig,
    pub sessions: &'a dyn Fn(&Path) -> Option<String>,
    pub shared: &'a [PathBuf],
    pub caches: &'a [PathBuf],
    pub artifacts: &'a [PathBuf],
    pub eval_caches: &'a [PathBuf],
    pub targets: &'a [PathBuf],
    pub all: bool,
}

fn idle_window(config: SweepConfig) -> Duration {
    config.merged_idle.min(config.stale_idle)
}

fn held_owner(
    owner: &Path,
    kind: Kind,
    sessions: &dyn Fn(&Path) -> Option<String>,
    now: DateTime<Utc>,
) -> Option<(Reason, String)> {
    if kind.in_artifacts()
        && let Some(who) = sessions(owner)
    {
        return Some((Reason::Session, who));
    }
    let marker = marker(owner, now);
    if marker.keeps() {
        return Some((Reason::KeepMarker, marker.text()));
    }
    if kind.in_eval_cache()
        && let Err(why) = rebuild::eval_lock(owner, false)
    {
        return Some((Reason::Running, why));
    }
    None
}

fn held_subtree(target: &Path, scan: &procs::Scan) -> Option<(Reason, String)> {
    if let Err(e) = crate::artifacts::real_dir(target) {
        return Some((Reason::Uncertain, e.to_string()));
    }
    match scan.user_of(target) {
        Err(why) => Some((Reason::Uncertain, format!("processes: {why}"))),
        Ok(Some(user)) => Some((Reason::Process, user.text())),
        Ok(None) => None,
    }
}

struct Rebuildable<'a> {
    look: &'a Look<'a>,
    scan: &'a procs::Scan,
    now: DateTime<Utc>,
    wall: SystemTime,
}

impl Rebuildable<'_> {
    fn survey(&self, candidates: &mut Vec<Candidate>, kept: &mut Vec<Kept>) {
        let owners = self
            .look
            .artifacts
            .iter()
            .map(|d| (d, rebuild::in_artifacts(d), Why::Ended))
            .chain(
                self.look
                    .eval_caches
                    .iter()
                    .map(|d| (d, rebuild::in_eval_cache(d), Why::Unused)),
            );
        for (owner, found, why) in owners {
            let Some((_, first)) = found.first() else {
                continue;
            };
            let held = held_owner(owner, *first, self.look.sessions, self.now);
            for (target, kind) in found {
                let keep = |reason: Reason, detail: String| Kept {
                    path: target.clone(),
                    reason,
                    detail,
                };
                if let Some((reason, detail)) = held.clone() {
                    kept.push(keep(reason, detail));
                    continue;
                }
                match self.measure(owner, &target, kind, why) {
                    Ok(c) => candidates.push(c),
                    Err((reason, detail)) => kept.push(keep(reason, detail)),
                }
            }
        }
    }

    fn measure(
        &self,
        owner: &Path,
        target: &Path,
        kind: Kind,
        why: Why,
    ) -> Result<Candidate, (Reason, String)> {
        if let Some(held) = held_subtree(target, self.scan) {
            return Err(held);
        }
        let idle = idle_window(self.look.config);
        let cutoff = self
            .wall
            .checked_sub(idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let measured =
            disk::measure(target, cutoff).map_err(|e| (Reason::Uncertain, format!("walk: {e}")))?;
        if !measured.complete {
            return Err((
                Reason::Fresh,
                format!(
                    "changed {} ago; {} needs {} idle",
                    ago(measured.newest, self.wall),
                    kind.as_str(),
                    crate::share::format_ttl(idle)
                ),
            ));
        }
        let dev = disk::device(target).map_err(|e| (Reason::Uncertain, e.to_string()))?;
        Ok(Candidate {
            path: owner.to_path_buf(),
            repo: owner.to_path_buf(),
            branch: None,
            target: target.to_path_buf(),
            bytes: measured.bytes,
            newest: DateTime::<Utc>::from(measured.newest),
            why,
            kind,
            delete: false,
            dev,
            parts: Vec::new(),
        })
    }
}

pub fn survey(look: &Look<'_>) -> Report {
    let now = Utc::now();
    let wall = SystemTime::now();
    let (trees, mains, errors) = trees(look.repos);
    let scan = procs::Scan::take();
    let mut candidates = Vec::new();
    let mut kept = Vec::new();
    let mut builds: Vec<prune::Build> = Vec::new();
    for tree in trees {
        let keep = |reason: Reason, detail: String| Kept {
            path: tree.path.clone(),
            reason,
            detail,
        };
        if !is_linked(&tree.path) {
            kept.push(keep(Reason::NotLinked, "not a linked worktree".into()));
            continue;
        }
        let target = match crate::close::build_dir(&tree.path) {
            Ok(target) => target,
            Err(why) => {
                kept.push(keep(Reason::NoBuild, why));
                continue;
            }
        };
        builds.push(prune::Build {
            owner: tree.path.clone(),
            target: target.clone(),
        });
        if let Some((reason, detail)) = in_use(&tree.path, &scan, look.sessions, now) {
            kept.push(keep(reason, detail));
            continue;
        }
        let is_merged = match &tree.default {
            Err(e) => Err(e.clone()),
            Ok(None) => Ok(false),
            Ok(Some(default)) if tree.head.is_empty() => {
                Err(format!("no HEAD listed for it (default branch {default})"))
            }
            Ok(Some(default)) => merged(&tree.repo, &tree.head, default),
        };
        let is_merged = match is_merged {
            Ok(m) => m,
            Err(e) => {
                kept.push(keep(Reason::Uncertain, format!("git: {e}")));
                continue;
            }
        };
        let (why, idle) = if is_merged {
            (
                Why::Merged,
                look.config.merged_idle.min(look.config.stale_idle),
            )
        } else {
            (Why::Stale, look.config.stale_idle)
        };
        let cutoff = wall.checked_sub(idle).unwrap_or(SystemTime::UNIX_EPOCH);
        let measured = match disk::measure(&target, cutoff) {
            Ok(m) => m,
            Err(e) => {
                kept.push(keep(Reason::Uncertain, format!("build dir: {e}")));
                continue;
            }
        };
        if !measured.complete {
            kept.push(keep(
                Reason::Fresh,
                format!(
                    "target/ changed {} ago; {} needs {} idle",
                    ago(measured.newest, wall),
                    if is_merged { "merged" } else { "unmerged" },
                    crate::share::format_ttl(idle)
                ),
            ));
            continue;
        }
        let dev = match disk::device(&tree.path) {
            Ok(dev) => dev,
            Err(e) => {
                kept.push(keep(
                    Reason::Uncertain,
                    format!("{}: {e}", tree.path.display()),
                ));
                continue;
            }
        };
        candidates.push(Candidate {
            path: tree.path.clone(),
            repo: tree.repo.clone(),
            branch: tree.branch.clone(),
            target,
            bytes: measured.bytes,
            newest: DateTime::<Utc>::from(measured.newest),
            why,
            kind: Kind::WorktreeTarget,
            delete: false,
            dev,
            parts: Vec::new(),
        });
    }
    let shared = look.shared.iter().map(|d| (d, Why::Shared));
    for (dir, why) in shared.chain(look.caches.iter().map(|d| (d, Why::Cache))) {
        let keep = |reason: Reason, detail: String| Kept {
            path: dir.clone(),
            reason,
            detail,
        };
        match scan.user_of(dir) {
            Err(why) => {
                kept.push(keep(Reason::Uncertain, format!("processes: {why}")));
                continue;
            }
            Ok(Some(user)) => {
                kept.push(keep(Reason::Process, user.text()));
                continue;
            }
            Ok(None) => {}
        }
        let whole = wall + Duration::from_secs(86_400 * 365);
        let (measured, dev) = match (
            disk::measure(dir, whole),
            disk::device(dir).map_err(|e| e.to_string()),
        ) {
            (Ok(m), Ok(dev)) => (m, dev),
            (Err(e), _) | (_, Err(e)) => {
                kept.push(keep(Reason::Uncertain, format!("build dir: {e}")));
                continue;
            }
        };
        if wall.duration_since(measured.newest).unwrap_or_default() < CACHE_IDLE {
            kept.push(keep(
                Reason::Fresh,
                format!(
                    "changed {} ago; a cache needs {} idle",
                    ago(measured.newest, wall),
                    crate::share::format_ttl(CACHE_IDLE)
                ),
            ));
            continue;
        }
        candidates.push(Candidate {
            path: dir.clone(),
            repo: dir.clone(),
            branch: None,
            target: dir.clone(),
            bytes: measured.bytes,
            newest: DateTime::<Utc>::from(measured.newest),
            why,
            kind: if why == Why::Shared {
                Kind::SharedBuild
            } else {
                Kind::BuildCache
            },
            delete: false,
            dev,
            parts: Vec::new(),
        });
    }
    Rebuildable {
        look,
        scan: &scan,
        now,
        wall,
    }
    .survey(&mut candidates, &mut kept);
    let idle = idle_window(look.config);
    let cutoff = wall.checked_sub(idle).unwrap_or(SystemTime::UNIX_EPOCH);
    prune::root_survey(
        look.targets,
        &scan,
        now,
        cutoff,
        idle,
        &mut candidates,
        &mut kept,
    );
    for dir in look.folders.iter().chain(mains.iter()) {
        let owner = dir.canonical().unwrap_or_else(|_| dir.clone());
        if let Ok(target) = crate::close::build_dir(&owner) {
            builds.push(prune::Build { owner, target });
        }
    }
    let own = look.shared.iter().chain(look.caches).chain(look.targets);
    builds.extend(own.map(|d| prune::Build {
        owner: d.clone(),
        target: d.clone(),
    }));
    let mut seen: Vec<PathBuf> = Vec::new();
    builds.retain(|b| {
        let first = !seen.contains(&b.target);
        seen.push(b.target.clone());
        first
    });
    let stale = wall
        .checked_sub(look.config.stale_idle)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    prune::survey(
        &builds,
        &scan,
        now,
        (cutoff, stale),
        &mut candidates,
        &mut kept,
    );
    candidates.sort_by(|a, b| a.newest.cmp(&b.newest).then_with(|| a.path.cmp(&b.path)));
    let mut disks: Vec<DiskUse> = Vec::new();
    let mut errors = errors;
    let places = look
        .folders
        .iter()
        .chain(mains.iter())
        .chain(candidates.iter().map(|c| &c.path));
    for place in places {
        let Ok(dev) = disk::device(place) else {
            continue;
        };
        if disks.iter().any(|d| d.dev == dev) {
            continue;
        }
        match disk::disk_use(place) {
            Ok(d) => disks.push(d),
            Err(e) => errors.push(format!("{}: {e}", place.display())),
        }
    }
    let mut report = Report {
        at: now,
        dry_run: true,
        all: look.all,
        disks,
        candidates,
        kept,
        deleted: Vec::new(),
        skipped: Vec::new(),
        failed: Vec::new(),
        reclaimed_bytes: 0,
        reclaimed_by: BTreeMap::new(),
        errors,
        opaque_processes: scan.opaque(),
        short: false,
        worktrees: reap::Reap::default(),
    };
    pick(&mut report, look.config);
    report
}

fn pick(report: &mut Report, config: SweepConfig) {
    let mut used: HashMap<u64, (u64, u64)> = report
        .disks
        .iter()
        .map(|d| (d.dev, (d.used_bytes, d.free_bytes)))
        .collect();
    let over = |d: &DiskUse| d.used_pct >= f64::from(config.high_watermark);
    let hot: Vec<u64> = report
        .disks
        .iter()
        .filter(|d| over(d))
        .map(|d| d.dev)
        .collect();
    for c in &mut report.candidates {
        if report.all {
            c.delete = true;
            continue;
        }
        if !hot.contains(&c.dev) {
            continue;
        }
        let Some((u, f)) = used.get_mut(&c.dev) else {
            continue;
        };
        if disk::pct(*u, *f) < f64::from(config.low_watermark) {
            continue;
        }
        c.delete = true;
        *u = u.saturating_sub(c.bytes);
        *f = f.saturating_add(c.bytes);
    }
    report.short = hot.iter().any(|dev| {
        used.get(dev)
            .is_some_and(|(u, f)| disk::pct(*u, *f) >= f64::from(config.high_watermark))
    });
}

pub fn execute(
    report: &mut Report,
    config: SweepConfig,
    sessions: &dyn Fn(&Path) -> Option<String>,
    deleted: &mut dyn FnMut(&Deleted),
) {
    report.dry_run = false;
    let picked: Vec<Candidate> = report
        .candidates
        .iter()
        .filter(|c| c.delete)
        .cloned()
        .collect();
    for c in picked {
        if !report.all {
            match disk::disk_use(&c.path) {
                Ok(d) if d.used_pct < f64::from(config.low_watermark) => continue,
                Ok(_) => {}
                Err(e) => {
                    report.skipped.push(Kept {
                        path: c.path.clone(),
                        reason: Reason::Uncertain,
                        detail: format!("disk: {e}"),
                    });
                    continue;
                }
            }
        }
        let named = if c.kind.names_target() {
            c.target.clone()
        } else {
            c.path.clone()
        };
        let _ended = c
            .kind
            .in_artifacts()
            .then(|| c.path.file_name())
            .flatten()
            .map(|id| hold_artifacts(&id.to_string_lossy()));
        if let Some((reason, detail)) = recheck(&c, sessions) {
            report.skipped.push(Kept {
                path: named,
                reason,
                detail,
            });
            continue;
        }
        let _eval = if c.kind.in_eval_cache() {
            match rebuild::eval_lock(&c.path, true) {
                Ok(held) => held,
                Err(why) => {
                    report.skipped.push(Kept {
                        path: c.target.clone(),
                        reason: Reason::Running,
                        detail: why,
                    });
                    continue;
                }
            }
        } else {
            None
        };
        let (freed, errors) = if c.kind.is_incremental() {
            let idle = if c.kind == Kind::IdleIncremental {
                config.stale_idle
            } else {
                idle_window(config)
            };
            let cutoff = SystemTime::now()
                .checked_sub(idle)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            prune::remove(&c, cutoff)
        } else {
            match crate::artifacts::remove_tree(&c.target) {
                Ok(()) => (c.bytes, Vec::new()),
                Err(e) => (0, vec![format!("{}: {e}", c.target.display())]),
            }
        };
        let clean = errors.is_empty();
        for detail in errors {
            report.failed.push(Kept {
                path: c.path.clone(),
                reason: Reason::Uncertain,
                detail,
            });
        }
        if freed == 0 && c.kind.is_incremental() && clean {
            report.skipped.push(Kept {
                path: c.target.clone(),
                reason: Reason::Fresh,
                detail: format!("its {} parts changed since the survey", c.kind.as_str()),
            });
        }
        if freed > 0 {
            let gone = Deleted {
                path: c.path.clone(),
                repo: c.repo.clone(),
                target: c.target.clone(),
                bytes: freed,
                why: c.why,
                kind: c.kind,
            };
            report.reclaimed_bytes += freed;
            *report
                .reclaimed_by
                .entry(c.kind.as_str().to_owned())
                .or_default() += freed;
            deleted(&gone);
            report.deleted.push(gone);
        }
    }
    let now_short = report.disks.iter().any(|before| {
        before.used_pct >= f64::from(config.high_watermark)
            && disk::disk_use(&before.path)
                .is_ok_and(|d| d.used_pct >= f64::from(config.high_watermark))
    });
    report.short = !report.all && now_short;
}

fn recheck(c: &Candidate, sessions: &dyn Fn(&Path) -> Option<String>) -> Option<(Reason, String)> {
    match c.kind {
        Kind::TargetProfile => {
            let scan = procs::Scan::take();
            return prune::root_held(&c.path, &scan, Utc::now())
                .or_else(|| held_subtree(&c.target, &scan));
        }
        Kind::StaleIncremental | Kind::IdleIncremental => {
            let build = prune::Build {
                owner: c.path.clone(),
                target: c.repo.clone(),
            };
            return prune::held(&build, &c.target, &procs::Scan::take(), Utc::now());
        }
        _ => {}
    }
    if c.kind.in_artifacts() || c.kind.in_eval_cache() {
        return held_owner(&c.path, c.kind, sessions, Utc::now())
            .or_else(|| held_subtree(&c.target, &procs::Scan::take()));
    }
    if matches!(c.why, Why::Shared | Why::Cache) {
        return match procs::Scan::take().user_of(&c.path) {
            Err(why) => Some((Reason::Uncertain, format!("processes: {why}"))),
            Ok(Some(user)) => Some((Reason::Process, user.text())),
            Ok(None) => None,
        };
    }
    if !is_linked(&c.path) {
        return Some((Reason::NotLinked, "not a linked worktree".into()));
    }
    match crate::close::build_dir(&c.path) {
        Ok(target) if target == c.target => {}
        Ok(_) => return Some((Reason::NoBuild, "its build dir moved".into())),
        Err(why) => return Some((Reason::NoBuild, why)),
    }
    in_use(&c.path, &procs::Scan::take(), sessions, Utc::now())
}

pub fn summary(report: &Report) -> String {
    let gib = |b: u64| format!("{:.1} GiB", b as f64 / f64::from(1u32 << 30));
    if report.dry_run {
        let picked: Vec<&Candidate> = report.candidates.iter().filter(|c| c.delete).collect();
        format!(
            "would delete {} of {} candidate dirs, {}",
            picked.len(),
            report.candidates.len(),
            gib(picked.iter().map(|c| c.bytes).sum())
        )
    } else {
        let by: Vec<String> = report
            .reclaimed_by
            .iter()
            .map(|(kind, bytes)| format!("{kind} {}", gib(*bytes)))
            .collect();
        format!(
            "deleted {} dirs, {}{}",
            report.deleted.len(),
            gib(report.reclaimed_bytes),
            if by.is_empty() {
                String::new()
            } else {
                format!(" ({})", by.join(", "))
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct LastSweep {
    pub at: DateTime<Utc>,
    pub by: String,
    pub deleted: usize,
    pub reclaimed_bytes: u64,
    #[serde(default)]
    pub reclaimed_by: BTreeMap<String, u64>,
    pub short: bool,
}

pub fn load_last(state_dir: &Path) -> Option<LastSweep> {
    let text = std::fs::read_to_string(state_dir.join(LAST_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_last(state_dir: &Path, last: &LastSweep) -> std::io::Result<()> {
    let path = state_dir.join(LAST_FILE);
    let tmp = state_dir.join(format!("{LAST_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec(last).unwrap_or_default())?;
    std::fs::rename(&tmp, &path)
}

#[cfg(test)]
mod tests;
