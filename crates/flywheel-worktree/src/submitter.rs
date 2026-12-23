use crate::trailers::{TrailerError, provenance_trailers, stamp_commit_messages};
use chrono::Utc;
use flywheel_core::events::{
    DomainEvent, DomainEventPayload, GATE_EXCERPT_MAX_BYTES, GateGraderReceipt,
    LANDING_STRATEGY_MERGE, Landed, LandedBatch, LandingParked, PARK_KIND_DIVERGENT_BASE,
    PARK_KIND_HELD_OUT_GATE, PARK_KIND_MERGE_CONFLICT, PARK_KIND_PROTECTED_PATHS,
    PARK_KIND_STANDING_VERIFY, PARK_KIND_SUBMIT_ERROR, PARK_KIND_UNCOMMITTED_WORK,
    RUNG_AGENT_RESOLVED, RUNG_FAST_FORWARD, RUNG_MERGE_FALLBACK, RUNG_REBASE,
};
use flywheel_core::grader_command::{CommandGraderOptions, bounded_tail, run_command_graders};
use flywheel_core::lifecycle::Status;
use flywheel_core::store::{
    DomainEventStore, GraderResultRecord, GraderResultStore, JsonObject, LifecycleStore, StoreError,
};
use flywheel_core::task::Grader;
use flywheel_orchestrator::flake;
use flywheel_orchestrator::held_out_gate::{
    GateOptions, HeldOutGraderSource, evaluate_held_out_gate,
};
use flywheel_orchestrator::landing_queue::{
    LandingQueue, LandingQueueError, LandingTicket, QueueEntry, fresh_batch_id,
};
use flywheel_orchestrator::sources::{LogSink, ROOT_PHASE, phase_of_task_file};
use flywheel_orchestrator::strategy::{
    CandidateTree, LandabilityVerdict, LandingCandidate, PrepareError, SandboxHandle,
    SandboxRequest, SubmitOutcome, SubmitRequest, SubmitStrategy, panic_message,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const WORKTREE_COMMIT_IDENTITY_NAME: &str = "Flywheel Worker";
pub const WORKTREE_COMMIT_IDENTITY_EMAIL: &str = "worker@flywheel.invalid";

pub type Logger = LogSink;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git {args} failed in {}: {stderr}", cwd.display())]
    Failed {
        cwd: PathBuf,
        args: String,
        stderr: String,
    },
    #[error("cannot run git {args} in {}: {source}", cwd.display())]
    Spawn {
        cwd: PathBuf,
        args: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PrepareSandboxError(pub String);

impl From<GitError> for PrepareSandboxError {
    fn from(err: GitError) -> Self {
        PrepareSandboxError(err.to_string())
    }
}

impl From<PrepareSandboxError> for PrepareError {
    fn from(err: PrepareSandboxError) -> Self {
        PrepareError::new(err.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Trailers(#[from] TrailerError),
    #[error("cannot acquire the merge lock: {0}")]
    Lock(std::io::Error),
    #[error("cannot start the grader runtime: {0}")]
    Runtime(std::io::Error),
    #[error("landing queue: {0}")]
    Queue(#[from] LandingQueueError),
    #[error("landing fence: {reason}")]
    Fenced { reason: String, dead: bool },
}

impl SubmitError {
    pub fn kind(&self) -> &'static str {
        match self {
            SubmitError::Git(_) => "GitError",
            SubmitError::Trailers(_) => "TrailerError",
            SubmitError::Lock(_) => "MergeLockError",
            SubmitError::Runtime(_) => "RuntimeError",
            SubmitError::Queue(_) => "LandingQueueError",
            SubmitError::Fenced { .. } => "LandingFence",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    pub fn trimmed(&self) -> &str {
        self.stdout.trim()
    }
}

const WRITING_VERBS: [&str; 11] = [
    "add",
    "checkout",
    "cherry-pick",
    "commit",
    "fetch",
    "merge",
    "rebase",
    "reset",
    "restore",
    "stash",
    "switch",
];

fn verb<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut args = args.iter().copied();
    loop {
        match args.next()? {
            "-c" => args.next()?,
            word => return Some(word),
        };
    }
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
        read(own.join("commondir")).and_then(|c| own.join(c.trim()).canonicalize().ok())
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

pub fn git(cwd: &Path, args: &[&str]) -> Result<GitOutput, GitError> {
    if verb(args).is_some_and(|verb| WRITING_VERBS.contains(&verb)) {
        refuse_links(cwd).map_err(|stderr| GitError::Failed {
            cwd: cwd.to_path_buf(),
            args: args.join(" "),
            stderr,
        })?;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| GitError::Spawn {
            cwd: cwd.to_path_buf(),
            args: args.join(" "),
            source,
        })?;
    Ok(GitOutput {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub fn git_checked(cwd: &Path, args: &[&str]) -> Result<GitOutput, GitError> {
    let out = git(cwd, args)?;
    if !out.ok() {
        return Err(GitError::Failed {
            cwd: cwd.to_path_buf(),
            args: args.join(" "),
            stderr: out.stderr.trim().to_owned(),
        });
    }
    Ok(out)
}

pub type ProgressProbe = Arc<dyn Fn() -> Result<String, GitError> + Send + Sync>;

pub fn git_progress_probe(sandbox: impl Into<PathBuf>) -> ProgressProbe {
    let sandbox = sandbox.into();
    Arc::new(move || {
        Ok(git_checked(&sandbox, &["rev-parse", "HEAD"])?
            .trimmed()
            .to_owned())
    })
}

pub fn checked_out_branch(repo_root: &Path) -> Result<Option<String>, GitError> {
    let out = git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let branch = out.trimmed();
    if !out.ok() || branch.is_empty() || branch == "HEAD" {
        return Ok(None);
    }
    Ok(Some(branch.to_owned()))
}

#[derive(Debug)]
pub struct MergeLock {
    file: File,
    path: PathBuf,
}

impl MergeLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for MergeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub const MERGE_LOCK_WAIT: Duration = Duration::from_secs(6 * 3600);

pub fn merge_lock_wait() -> Duration {
    std::env::var("FLYWHEEL_MERGE_LOCK_WAIT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(MERGE_LOCK_WAIT, Duration::from_secs)
}

pub fn merge_lock(lock_path: &Path) -> std::io::Result<MergeLock> {
    merge_lock_within(lock_path, merge_lock_wait())
}

pub fn merge_lock_within(lock_path: &Path, wait: Duration) -> std::io::Result<MergeLock> {
    merge_lock_unless(lock_path, wait, &|| false)?
        .ok_or_else(|| std::io::Error::other("the merge lock wait stopped without a stop request"))
}

pub fn merge_lock_unless(
    lock_path: &Path,
    wait: Duration,
    stopped: &dyn Fn() -> bool,
) -> std::io::Result<Option<MergeLock>> {
    use std::io::{Seek as _, Write as _};
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        let holders = lock_holders(lock_path);
        let me = std::process::id();
        let ups = ancestors(me);
        if let Some(up) = holders.iter().find(|p| ups.contains(p)) {
            return Err(std::io::Error::other(format!(
                "the merge lock {} is already held by your ancestor {}: waiting for it would \
                 wait on itself",
                lock_path.display(),
                describe(*up)
            )));
        }
        if stopped() {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "waited {}s for the merge lock {}, held by {} (FLYWHEEL_MERGE_LOCK_WAIT sets \
                     the wait)",
                    wait.as_secs(),
                    lock_path.display(),
                    holder_text(lock_path, &holders)
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(200).min(deadline - Instant::now()));
    }
    let _ = file.set_len(0);
    let _ = file.rewind();
    let me = std::process::id();
    let _ = writeln!(file, "{me} {}", command_of(me).unwrap_or_default());
    Ok(Some(MergeLock {
        file,
        path: lock_path.to_path_buf(),
    }))
}

#[cfg(not(unix))]
fn lock_holders(_path: &Path) -> Vec<u32> {
    Vec::new()
}

#[cfg(unix)]
fn lock_holders(path: &Path) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    let want = format!(
        "{:02x}:{:02x}:{}",
        libc::major(meta.dev() as libc::dev_t),
        libc::minor(meta.dev() as libc::dev_t),
        meta.ino()
    );
    fs::read_to_string("/proc/locks")
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.contains("->"))
        .filter_map(|l| {
            let fields: Vec<&str> = l.split_whitespace().collect();
            let at = fields.iter().position(|f| *f == "FLOCK")?;
            let pid = fields.get(at + 3)?.parse().ok()?;
            (*fields.get(at + 4)? == want).then_some(pid)
        })
        .collect()
}

fn ancestors(pid: u32) -> Vec<u32> {
    let parent = |pid: u32| -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat[stat.rfind(')')? + 2..]
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    let mut found = Vec::new();
    let mut at = pid;
    while let Some(up) = parent(at) {
        if up == 0 || found.contains(&up) || found.len() >= 256 {
            break;
        }
        found.push(up);
        at = up;
    }
    found
}

fn command_of(pid: u32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let text: String = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    (!text.is_empty()).then_some(text)
}

fn describe(pid: u32) -> String {
    match command_of(pid) {
        Some(cmd) => format!("pid {pid} ({cmd})"),
        None => format!("pid {pid}"),
    }
}

fn holder_text(path: &Path, holders: &[u32]) -> String {
    if let Some(pid) = holders.iter().find(|p| command_of(**p).is_some()) {
        return describe(*pid);
    }
    let note = fs::read_to_string(path).unwrap_or_default();
    match note.lines().next().map(str::trim).filter(|l| !l.is_empty()) {
        Some(line) => format!("{line} (as the lock file says)"),
        None => "an unknown process".to_owned(),
    }
}

pub fn bounded_output_excerpt(segments: &[&str], bound: usize) -> String {
    let combined = segments
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    if combined.len() <= bound {
        return combined;
    }
    bounded_tail(combined.as_bytes(), bound).0
}

pub fn payload_excerpt(payload: &JsonObject) -> String {
    let segments: Vec<&str> = ["stdout_tail", "stderr_tail", "spawn_error"]
        .iter()
        .filter_map(|key| payload.get(*key).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect();
    bounded_output_excerpt(&segments, GATE_EXCERPT_MAX_BYTES)
}

#[derive(Debug, Default)]
pub struct ReverifyRecorder {
    records: Mutex<Vec<GraderResultRecord>>,
}

impl ReverifyRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<GraderResultRecord> {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl GraderResultStore for ReverifyRecorder {
    fn append_grader_result(
        &self,
        result: &GraderResultRecord,
    ) -> Result<GraderResultRecord, StoreError> {
        let mut records = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let mut stored = result.clone();
        stored.id = Some(records.len() as i64 + 1);
        records.push(stored.clone());
        Ok(stored)
    }

    fn list_grader_results(
        &self,
        run_id: &str,
        attempt_number: u32,
    ) -> Result<Vec<GraderResultRecord>, StoreError> {
        Ok(self
            .records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|r| r.run_id == run_id && r.attempt_number == attempt_number)
            .cloned()
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConflictResolutionRequest {
    pub prompt: String,
    pub worktree: PathBuf,
    pub max_turns: u32,
    pub max_wall_seconds: f64,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConflictResolutionReport {
    pub turns: u32,
    pub wall_seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ConflictResolutionError(pub String);

pub type ConflictResolver = Arc<
    dyn Fn(&ConflictResolutionRequest) -> Result<ConflictResolutionReport, ConflictResolutionError>
        + Send
        + Sync,
>;

pub fn render_conflict_resolution_prompt(req: &SubmitRequest, branch: &str, base: &str) -> String {
    format!(
        "You are resolving a git merge conflict, nothing more.\n\n\
         The branch `{branch}` implements this already-completed and verified \
         task:\n\n{goal}\n\n\
         A merge of the base branch `{base}` into `{branch}` is in progress in \
         this worktree and has left conflict markers. Your ONLY job is to \
         resolve every conflicted file so the merged result preserves the \
         task's completed work and the base's changes together, then stage the \
         resolved files with `git add`.\n\n\
         Strict rules:\n\
         - Resolve only the merge conflicts. Do NOT re-implement the task, add \
         features, or edit anything unrelated to a conflict.\n\
         - Leave no conflict markers (<<<<<<<, =======, >>>>>>>).\n\
         - Do NOT run `git commit`, `git merge --abort`, or `git reset`; the \
         harness commits and verifies the result.\n\
         - Do NOT touch verification config, graders, or CI.\n",
        goal = req.task.goal
    )
}

pub trait LandingLedger: LifecycleStore + DomainEventStore + Send + Sync {}

impl<T: LifecycleStore + DomainEventStore + Send + Sync + ?Sized> LandingLedger for T {}

#[derive(Debug, thiserror::Error)]
pub enum LedgerWriteError {
    #[error("ledger write declined: {0}")]
    Declined(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub trait LedgerWriteGuard: Send + Sync {
    fn guard(
        &self,
        repo_root: &Path,
        run_id: &str,
        append: &mut dyn FnMut() -> Result<(), StoreError>,
    ) -> Result<(), LedgerWriteError>;
}

pub trait LandingBase: Send + Sync {
    fn resolve(&self, submitter: &GitWorktreeSubmitter, phase: &str) -> Result<String, GitError>;

    fn materialize(
        &self,
        submitter: &GitWorktreeSubmitter,
        phase: &str,
        base: &str,
    ) -> Result<String, GitError>;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConfiguredBase;

impl LandingBase for ConfiguredBase {
    fn resolve(&self, submitter: &GitWorktreeSubmitter, _phase: &str) -> Result<String, GitError> {
        Ok(submitter.phase_base.clone())
    }

    fn materialize(
        &self,
        _submitter: &GitWorktreeSubmitter,
        _phase: &str,
        base: &str,
    ) -> Result<String, GitError> {
        Ok(base.to_owned())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckVerdict {
    pub passed: bool,
    pub receipts: Vec<GateGraderReceipt>,
}

impl CheckVerdict {
    fn pass_without_receipts() -> Self {
        Self {
            passed: true,
            receipts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentUsage {
    pub turns: u32,
    pub wall_seconds: f64,
}

pub fn protected_path_matches(path: &str, pattern: &str) -> bool {
    let path: Vec<&str> = path.split('/').collect();
    let pattern: Vec<&str> = pattern.split('/').collect();
    match_segments(&path, &pattern)
}

fn match_segments(path: &[&str], pattern: &[&str]) -> bool {
    match pattern.first() {
        None => path.is_empty(),
        Some(&"**") => (0..=path.len()).any(|skip| match_segments(&path[skip..], &pattern[1..])),
        Some(segment) => {
            !path.is_empty()
                && fnmatch(
                    &path[0].chars().collect::<Vec<_>>(),
                    &segment.chars().collect::<Vec<_>>(),
                )
                && match_segments(&path[1..], &pattern[1..])
        }
    }
}

fn fnmatch(s: &[char], p: &[char]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some('*') => (0..=s.len()).any(|skip| fnmatch(&s[skip..], &p[1..])),
        Some('?') => !s.is_empty() && fnmatch(&s[1..], &p[1..]),
        Some('[') => match parse_class(p) {
            Some((negated, members, rest)) => {
                let Some(&c) = s.first() else {
                    return false;
                };
                let hit = members.iter().any(|m| match m {
                    ClassMember::Single(x) => *x == c,
                    ClassMember::Range(lo, hi) => *lo <= c && c <= *hi,
                });
                hit != negated && fnmatch(&s[1..], rest)
            }
            None => s.first() == Some(&'[') && fnmatch(&s[1..], &p[1..]),
        },
        Some(c) => s.first() == Some(c) && fnmatch(&s[1..], &p[1..]),
    }
}

enum ClassMember {
    Single(char),
    Range(char, char),
}

fn parse_class(p: &[char]) -> Option<(bool, Vec<ClassMember>, &[char])> {
    let mut i = 1;
    let negated = matches!(p.get(i), Some('!') | Some('^'));
    if negated {
        i += 1;
    }
    let mut members = Vec::new();
    let mut first = true;
    while let Some(&c) = p.get(i) {
        if c == ']' && !first {
            return Some((negated, members, &p[i + 1..]));
        }
        first = false;
        if let (Some('-'), Some(&hi)) = (p.get(i + 1), p.get(i + 2))
            && hi != ']'
        {
            members.push(ClassMember::Range(c, hi));
            i += 3;
            continue;
        }
        members.push(ClassMember::Single(c));
        i += 1;
    }
    None
}

fn block_on_dedicated_thread<T, F, Fut>(make: F) -> Result<T, std::io::Error>
where
    T: Send,
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = T>,
{
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| -> std::io::Result<T> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            Ok(runtime.block_on(make()))
        });
        handle
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

fn run_shell(command: &str, cwd: &Path, env: Option<&BTreeMap<String, String>>) -> GitOutput {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null());
    if let Some(env) = env {
        cmd.env_clear().envs(env);
    }
    match cmd.output() {
        Ok(output) => GitOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(err) => GitOutput {
            code: None,
            stdout: String::new(),
            stderr: format!("cannot spawn {command:?}: {err}"),
        },
    }
}

fn flaked(
    reverify: Vec<GateGraderReceipt>,
    verify: Vec<GateGraderReceipt>,
) -> Vec<GateGraderReceipt> {
    reverify
        .into_iter()
        .filter(|r| r.flaky)
        .chain(verify)
        .collect()
}

fn failed_tail(proc: &GitOutput) -> String {
    char_tail(
        if proc.stderr.is_empty() {
            &proc.stdout
        } else {
            &proc.stderr
        },
        2000,
    )
}

fn char_tail(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    trimmed.chars().skip(count.saturating_sub(limit)).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergedTreeRung {
    MergeFallback,
    AgentResolved,
}

impl MergedTreeRung {
    fn rung(self) -> &'static str {
        match self {
            MergedTreeRung::MergeFallback => RUNG_MERGE_FALLBACK,
            MergedTreeRung::AgentResolved => RUNG_AGENT_RESOLVED,
        }
    }

    fn label(self) -> &'static str {
        match self {
            MergedTreeRung::MergeFallback => "merge-fallback",
            MergedTreeRung::AgentResolved => "agent-resolved",
        }
    }

    fn detail_prefix(self) -> &'static str {
        match self {
            MergedTreeRung::MergeFallback => "",
            MergedTreeRung::AgentResolved => "was resolved by a bounded agent session but ",
        }
    }

    fn tree_word(self) -> &'static str {
        match self {
            MergedTreeRung::MergeFallback => "merged",
            MergedTreeRung::AgentResolved => "resolved",
        }
    }
}

struct Landing<'a> {
    req: &'a SubmitRequest,
    phase: String,
    worktree: PathBuf,
    branch: String,
    base: String,
    commit_count: u64,
    batch: LandedBatch,
    fence: Option<LandingFence<'a>>,
}

#[derive(Clone)]
pub struct GitWorktreeSubmitter {
    pub repo_root: PathBuf,
    pub tasks_dir: PathBuf,
    pub worktrees_dir: PathBuf,
    pub phase_base: String,
    pub lock_path: PathBuf,
    pub log: Logger,
    pub protected_paths: Vec<String>,
    pub on_done: String,
    pub on_failure: String,
    pub store: Option<Arc<dyn LandingLedger>>,
    pub grader_env: Option<BTreeMap<String, String>>,
    pub verify_command: Option<String>,
    pub held_out_source: Option<Arc<dyn HeldOutGraderSource>>,
    pub ledger_guard: Option<Arc<dyn LedgerWriteGuard>>,
    pub recovery_agent_max_turns: u32,
    pub recovery_agent_max_wall_seconds: f64,
    pub recovery_agent_model: Option<String>,
    pub resolve_conflict: Option<ConflictResolver>,
    pub landing_base: Arc<dyn LandingBase>,
}

impl fmt::Debug for GitWorktreeSubmitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitWorktreeSubmitter")
            .field("repo_root", &self.repo_root)
            .field("tasks_dir", &self.tasks_dir)
            .field("worktrees_dir", &self.worktrees_dir)
            .field("phase_base", &self.phase_base)
            .field("lock_path", &self.lock_path)
            .field("protected_paths", &self.protected_paths)
            .field("on_done", &self.on_done)
            .field("on_failure", &self.on_failure)
            .field("store", &self.store.is_some())
            .field("verify_command", &self.verify_command)
            .field("held_out_source", &self.held_out_source.is_some())
            .field("recovery_agent_max_turns", &self.recovery_agent_max_turns)
            .field(
                "recovery_agent_max_wall_seconds",
                &self.recovery_agent_max_wall_seconds,
            )
            .field("resolve_conflict", &self.resolve_conflict.is_some())
            .finish_non_exhaustive()
    }
}

impl GitWorktreeSubmitter {
    pub fn new(
        repo_root: impl Into<PathBuf>,
        tasks_dir: impl Into<PathBuf>,
        worktrees_dir: impl Into<PathBuf>,
        phase_base: impl Into<String>,
        lock_path: impl Into<PathBuf>,
        log: Logger,
    ) -> Self {
        Self {
            repo_root: repo_root.into(),
            tasks_dir: tasks_dir.into(),
            worktrees_dir: worktrees_dir.into(),
            phase_base: phase_base.into(),
            lock_path: lock_path.into(),
            log,
            protected_paths: Vec::new(),
            on_done: "destroy".to_owned(),
            on_failure: "park".to_owned(),
            store: None,
            grader_env: None,
            verify_command: None,
            held_out_source: None,
            ledger_guard: None,
            recovery_agent_max_turns: 0,
            recovery_agent_max_wall_seconds: 900.0,
            recovery_agent_model: None,
            resolve_conflict: None,
            landing_base: Arc::new(ConfiguredBase),
        }
    }

    pub fn with_protected_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.protected_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_retention(
        mut self,
        on_done: impl Into<String>,
        on_failure: impl Into<String>,
    ) -> Self {
        self.on_done = on_done.into();
        self.on_failure = on_failure.into();
        self
    }

    pub fn with_store(mut self, store: Arc<dyn LandingLedger>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_grader_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.grader_env = Some(env);
        self
    }

    pub fn with_verify_command(mut self, command: impl Into<String>) -> Self {
        self.verify_command = Some(command.into());
        self
    }

    pub fn with_held_out_source(mut self, source: Arc<dyn HeldOutGraderSource>) -> Self {
        self.held_out_source = Some(source);
        self
    }

    pub fn with_ledger_guard(mut self, guard: Arc<dyn LedgerWriteGuard>) -> Self {
        self.ledger_guard = Some(guard);
        self
    }

    pub fn with_recovery_agent(
        mut self,
        max_turns: u32,
        max_wall_seconds: f64,
        model: Option<String>,
    ) -> Self {
        self.recovery_agent_max_turns = max_turns;
        self.recovery_agent_max_wall_seconds = max_wall_seconds;
        self.recovery_agent_model = model;
        self
    }

    pub fn with_resolve_conflict(mut self, resolver: ConflictResolver) -> Self {
        self.resolve_conflict = Some(resolver);
        self
    }

    pub fn with_landing_base(mut self, landing_base: Arc<dyn LandingBase>) -> Self {
        self.landing_base = landing_base;
        self
    }

    fn log(&self, message: impl AsRef<str>) {
        (self.log)(message.as_ref());
    }

    pub fn branch(&self, task_id: &str, phase: &str) -> String {
        format!("flywheel/{phase}/{task_id}")
    }

    pub fn worktree(&self, task_id: &str) -> PathBuf {
        self.worktrees_dir.join(task_id)
    }

    pub fn phase_of(&self, task_file: Option<&Path>) -> String {
        match task_file {
            Some(path) => phase_of_task_file(path, &self.tasks_dir),
            None => ROOT_PHASE.to_owned(),
        }
    }

    pub fn landing_base_for(&self, phase: &str) -> Result<String, GitError> {
        Arc::clone(&self.landing_base).resolve(self, phase)
    }

    pub fn materialize_landing_base(&self, phase: &str, base: &str) -> Result<String, GitError> {
        Arc::clone(&self.landing_base).materialize(self, phase, base)
    }

    pub fn branch_exists(&self, branch: &str) -> Result<bool, GitError> {
        Ok(git(
            &self.repo_root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )?
        .ok())
    }

    pub fn is_registered_worktree(&self, worktree: &Path) -> Result<bool, GitError> {
        let listing = git(&self.repo_root, &["worktree", "list", "--porcelain"])?;
        let registered: Vec<&str> = listing
            .stdout
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .collect();
        let literal = worktree.to_string_lossy();
        let resolved = fs::canonicalize(worktree)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(registered
            .iter()
            .any(|r| *r == literal.as_ref() || (!resolved.is_empty() && *r == resolved)))
    }

    pub fn scrub_worktree_locks(&self, worktree: &Path, branch: &str) -> Result<(), GitError> {
        let res = git(worktree, &["rev-parse", "--git-dir"])?;
        if !res.ok() {
            return Ok(());
        }
        let worktree_git_dir = absolutize(worktree, res.trimmed());
        let main = git(&self.repo_root, &["rev-parse", "--git-dir"])?;
        let main_git_dir = main
            .ok()
            .then(|| absolutize(&self.repo_root, main.trimmed()));

        for name in ["index.lock", "HEAD.lock"] {
            remove_if_present(&worktree_git_dir.join(name));
        }
        if let Some(main_git_dir) = main_git_dir {
            remove_if_present(
                &main_git_dir
                    .join("refs")
                    .join("heads")
                    .join(format!("{branch}.lock")),
            );
        }
        if worktree_git_dir.join("rebase-merge").is_dir()
            || worktree_git_dir.join("rebase-apply").is_dir()
        {
            self.log(format!(
                "Scrub: aborting in-progress rebase in {}",
                worktree.display()
            ));
            git(worktree, &["rebase", "--abort"])?;
        }
        if worktree_git_dir.join("MERGE_HEAD").is_file() {
            self.log(format!(
                "Scrub: aborting in-progress merge in {}",
                worktree.display()
            ));
            git(worktree, &["merge", "--abort"])?;
        }
        if worktree_git_dir.join("CHERRY_PICK_HEAD").is_file() {
            self.log(format!(
                "Scrub: aborting in-progress cherry-pick in {}",
                worktree.display()
            ));
            git(worktree, &["cherry-pick", "--abort"])?;
        }
        Ok(())
    }

    pub fn rebase_parked_branch(
        &self,
        worktree: &Path,
        branch: &str,
        base: &str,
    ) -> Result<bool, GitError> {
        let behind = self.count_commits(&format!("{branch}..{base}"))?;
        if behind == 0 {
            self.log(format!(
                "Reusing parked worktree on {branch}; prior commits carry forward."
            ));
            return Ok(true);
        }
        self.log(format!(
            "Parked {branch} is {behind} commit(s) behind {base}; rebasing..."
        ));
        if git(worktree, &["rebase", "--autostash", base])?.ok() {
            self.log("Rebase clean; prior commits carry forward.");
            return Ok(true);
        }
        git(worktree, &["rebase", "--abort"])?;
        self.log(format!(
            "Rebase failed against {base}; discarding parked worktree+branch and starting fresh."
        ));
        Ok(false)
    }

    fn count_commits(&self, range: &str) -> Result<u64, GitError> {
        let args = ["rev-list", "--count", range];
        let res = git_checked(&self.repo_root, &args)?;
        res.trimmed().parse().map_err(|err| GitError::Failed {
            cwd: self.repo_root.clone(),
            args: args.join(" "),
            stderr: format!("unparseable commit count {:?}: {err}", res.trimmed()),
        })
    }

    pub fn commit_count(&self, branch: &str, base: &str) -> Result<u64, GitError> {
        self.count_commits(&format!("{base}..{branch}"))
    }

    pub fn is_ancestor(&self, ancestor: &str, rev: &str) -> Result<bool, GitError> {
        Ok(git(
            &self.repo_root,
            &["merge-base", "--is-ancestor", ancestor, rev],
        )?
        .ok())
    }

    fn add_worktree(&self, worktree: &Path, args: &[&str]) -> Result<(), PrepareSandboxError> {
        let mut argv = vec!["worktree", "add"];
        let worktree_str = worktree.to_string_lossy().into_owned();
        argv.push(worktree_str.as_str());
        argv.extend_from_slice(args);
        let proc = git(&self.repo_root, &argv)?;
        if !proc.ok() {
            return Err(PrepareSandboxError(format!(
                "git worktree add failed for {}: {}",
                worktree.display(),
                proc.stderr.trim()
            )));
        }
        self.set_commit_identity(worktree)?;
        Ok(())
    }

    pub fn set_commit_identity(&self, worktree: &Path) -> Result<(), GitError> {
        git(
            worktree,
            &["config", "user.name", WORKTREE_COMMIT_IDENTITY_NAME],
        )?;
        git(
            worktree,
            &["config", "user.email", WORKTREE_COMMIT_IDENTITY_EMAIL],
        )?;
        Ok(())
    }

    fn discard_and_recreate(
        &self,
        worktree: &Path,
        branch: &str,
        base: &str,
    ) -> Result<(), PrepareSandboxError> {
        let worktree_str = worktree.to_string_lossy().into_owned();
        git(
            &self.repo_root,
            &["worktree", "remove", "--force", worktree_str.as_str()],
        )?;
        git(&self.repo_root, &["branch", "-D", branch])?;
        self.add_worktree(worktree, &["-b", branch, base])
    }

    fn guard_done_branch(
        &self,
        run_id: Option<&str>,
        branch: &str,
        worktree: &Path,
        base: &str,
    ) -> Result<(), PrepareSandboxError> {
        if !self.run_is_done(run_id) {
            return Ok(());
        }
        self.log(format!(
            "parked branch {branch} belongs to a DONE run and cannot rebase onto {base}; \
             preserving branch+worktree for landing recovery instead of discarding verified work"
        ));
        Err(PrepareSandboxError(format!(
            "{branch} is a DONE run's branch that cannot rebase onto {base}; refusing to \
             discard verified work, worktree preserved at {}",
            worktree.display()
        )))
    }

    pub fn run_is_done(&self, run_id: Option<&str>) -> bool {
        let (Some(store), Some(run_id)) = (&self.store, run_id) else {
            return false;
        };
        matches!(
            store.load_lifecycle(run_id),
            Ok(Some(lifecycle)) if lifecycle.status == Status::Done
        )
    }

    pub fn prepare_worktree(&self, req: &SandboxRequest) -> Result<PathBuf, PrepareSandboxError> {
        let task_id = &req.task_id;
        let phase = self.phase_of(req.task_file.as_deref());
        let worktree = self.worktree(task_id);
        let branch = self.branch(task_id, &phase);
        let base = self.landing_base_for(&phase)?;

        let worktree_present = worktree.is_dir();
        let branch_present = self.branch_exists(&branch)?;

        if worktree_present && branch_present {
            if !self.is_registered_worktree(&worktree)? {
                return Err(PrepareSandboxError(format!(
                    "{} exists but is not a registered worktree; refusing to clobber",
                    worktree.display()
                )));
            }
            self.scrub_worktree_locks(&worktree, &branch)?;
            if self.rebase_parked_branch(&worktree, &branch, &base)? {
                return Ok(worktree);
            }
            self.guard_done_branch(req.run_id.as_deref(), &branch, &worktree, &base)?;
            self.discard_and_recreate(&worktree, &branch, &base)?;
            return Ok(worktree);
        }

        if !worktree_present && branch_present {
            self.log(format!(
                "Recreating worktree on existing branch {branch} (directory was removed; ref survived)."
            ));
            self.add_worktree(&worktree, &[&branch])?;
            if !self.rebase_parked_branch(&worktree, &branch, &base)? {
                self.guard_done_branch(req.run_id.as_deref(), &branch, &worktree, &base)?;
                self.discard_and_recreate(&worktree, &branch, &base)?;
            }
            return Ok(worktree);
        }

        if worktree_present && !branch_present {
            return Err(PrepareSandboxError(format!(
                "{} exists but no branch {branch}; refusing to clobber. Remove the directory manually.",
                worktree.display()
            )));
        }

        self.add_worktree(&worktree, &["-b", &branch, &base])?;
        Ok(worktree)
    }

    pub fn landability(&self, req: &SubmitRequest) -> Result<LandabilityVerdict, GitError> {
        let phase = self.phase_of(req.task_file.as_deref());
        let worktree = self.worktree(&req.task_id);
        let branch = self.branch(&req.task_id, &phase);
        let base = self.landing_base_for(&phase)?;

        let porcelain = git(&worktree, &["status", "--porcelain"])?;
        if !porcelain.trimmed().is_empty() {
            return Ok(LandabilityVerdict::not_landable(format!(
                "uncommitted changes in the worktree on {branch}: the agent finished without \
                 committing its edits"
            )));
        }
        if self.commit_count(&branch, &base)? == 0 {
            return Ok(LandabilityVerdict::not_landable(format!(
                "no commits beyond {base} on {branch}: the run produced an empty diff against \
                 its base"
            )));
        }
        Ok(LandabilityVerdict::landable().with_tree(self.tree_identity(req)?))
    }

    pub fn tree_identity(&self, req: &SubmitRequest) -> Result<String, GitError> {
        let phase = self.phase_of(req.task_file.as_deref());
        let branch = self.branch(&req.task_id, &phase);
        let base = self.landing_base_for(&phase)?;
        let tip = |name: &str| -> Result<String, GitError> {
            let out = git(&self.repo_root, &["rev-parse", "--verify", "--quiet", name])?;
            Ok(if out.ok() {
                out.trimmed().to_owned()
            } else {
                String::new()
            })
        };
        let (base_tip, branch_tip) = (tip(&base)?, tip(&branch)?);
        if base_tip.is_empty() || branch_tip.is_empty() {
            return Ok(String::new());
        }
        Ok(format!("{base_tip}..{branch_tip}"))
    }

    pub fn submit_inner(&self, req: &SubmitRequest) -> Result<SubmitOutcome, SubmitError> {
        if req.status != Status::Done {
            let phase = self.phase_of(req.task_file.as_deref());
            let worktree = self.worktree(&req.task_id);
            let branch = self.branch(&req.task_id, &phase);
            return Ok(self.teardown_on_failure(&worktree, &branch, req.status)?);
        }
        if let Some(ticket) = req.landing_ticket.as_ref() {
            return self.submit_queued(req, ticket);
        }
        let _lock = merge_lock(&self.lock_path).map_err(SubmitError::Lock)?;
        self.land_locked(req, LandedBatch::single(fresh_batch_id()), None)
    }

    fn submit_queued(
        &self,
        req: &SubmitRequest,
        ticket: &LandingTicket,
    ) -> Result<SubmitOutcome, SubmitError> {
        let queue = LandingQueue::beside_lock(&self.lock_path);
        let entry = queue.enqueue(req, &ticket.owner, (ticket.now)())?;
        self.log(format!(
            "{} queued for landing (run {}, owner {})",
            req.task_id, req.run_id, ticket.owner
        ));
        let _lock = merge_lock(&self.lock_path).map_err(SubmitError::Lock)?;
        if let Some(settlement) = queue.take_settlement(&req.run_id)? {
            queue.drop_entry(&entry)?;
            return Ok(settlement.outcome);
        }
        self.drain_queue(&queue, ticket)?;
        if let Some(settlement) = queue.take_settlement(&req.run_id)? {
            return Ok(settlement.outcome);
        }
        if queue.contains(&entry)? {
            let batch = LandedBatch::single(fresh_batch_id());
            let marked = queue.mark_verifying(&entry, batch.clone())?;
            let fence = LandingFence {
                queue: &queue,
                ticket,
                entry: &marked,
            };
            let outcome = self.land_locked(req, batch, Some(fence));
            queue.drop_entry(&marked)?;
            if let Err(SubmitError::Fenced { reason, dead: true }) = outcome {
                let reason = format!(
                    "{} left the landing queue unlanded: {reason} (run {} stays DONE for the \
                     existing recovery paths)",
                    req.task_id, req.run_id
                );
                self.log(&reason);
                return Ok(SubmitOutcome::no_op(reason));
            }
            return outcome;
        }
        let reason = format!(
            "{} left the landing queue unlanded: its lease is no longer held by {} \
             (run {} stays DONE for the existing recovery paths)",
            req.task_id, ticket.owner, req.run_id
        );
        self.log(&reason);
        Ok(SubmitOutcome::no_op(reason))
    }

    fn land_entry(
        &self,
        queue: &LandingQueue,
        ticket: &LandingTicket,
        entry: &QueueEntry,
    ) -> Result<Option<SubmitOutcome>, SubmitError> {
        let batch = LandedBatch::single(fresh_batch_id());
        let marked = queue.mark_verifying(entry, batch.clone())?;
        let request = &marked.request;
        let fence = LandingFence {
            queue,
            ticket,
            entry: &marked,
        };
        let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.land_locked(request, batch, Some(fence))
        })) {
            Ok(Err(SubmitError::Fenced { reason, dead })) => {
                self.fenced_off(queue, &marked, &reason, dead)?;
                return Ok(None);
            }
            Ok(result) => self.contain(request, result),
            Err(payload) => self.contain_panic(request, &panic_message(payload.as_ref())),
        };
        queue.settle(&marked, &outcome)?;
        Ok(Some(outcome))
    }

    fn land_locked(
        &self,
        req: &SubmitRequest,
        batch: LandedBatch,
        fence: Option<LandingFence<'_>>,
    ) -> Result<SubmitOutcome, SubmitError> {
        let phase = self.phase_of(req.task_file.as_deref());
        let worktree = self.worktree(&req.task_id);
        let branch = self.branch(&req.task_id, &phase);
        let base = self.landing_base_for(&phase)?;
        let porcelain = git(&worktree, &["status", "--porcelain"])?;
        if !porcelain.trimmed().is_empty() {
            self.log(format!(
                "DONE with uncommitted changes on {branch}; parking worktree at {}",
                worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_UNCOMMITTED_WORK,
                format!(
                    "DONE with an uncommitted tree on {branch}; worktree preserved at {}",
                    worktree.display()
                ),
                Vec::new(),
                None,
            ));
        }

        let commit_count = self.commit_count(&branch, &base)?;
        if commit_count == 0 {
            let reason = format!(
                "{} reached DONE with no commits beyond {base}; nothing to merge",
                req.task_id
            );
            self.log(&reason);
            self.cleanup(&worktree, &branch)?;
            return Ok(SubmitOutcome::no_op(reason));
        }

        let landing = Landing {
            req,
            phase,
            worktree,
            branch,
            base,
            commit_count,
            batch,
            fence,
        };

        let violations = self.protected_violations(&landing.branch, &landing.base)?;
        if !violations.is_empty() {
            let joined = violations.join(", ");
            self.log(format!(
                "{} touches protected path(s) {joined}; refusing to merge, parking worktree at {}",
                req.task_id,
                landing.worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_PROTECTED_PATHS,
                format!(
                    "{} touches protected path(s) {joined}; refusing to merge, worktree preserved at {}",
                    landing.branch,
                    landing.worktree.display()
                ),
                Vec::new(),
                None,
            ));
        }

        if self.is_ancestor(&landing.base, &landing.branch)? {
            let verify = self.standing_verify(req, &landing.worktree);
            if !verify.passed {
                self.log(format!(
                    "standing verify failed for {}; refusing to merge, parking worktree at {}",
                    landing.branch,
                    landing.worktree.display()
                ));
                return Ok(self.park(
                    req,
                    PARK_KIND_STANDING_VERIFY,
                    format!(
                        "{} failed the standing build invariant (the `verify` key) against the \
                         tree it would land; worktree preserved at {}",
                        landing.branch,
                        landing.worktree.display()
                    ),
                    verify.receipts,
                    None,
                ));
            }
            let land_ref = self.materialize_landing_base(&landing.phase, &landing.base)?;
            self.stamp_trailers(
                req,
                &landing.worktree,
                &landing.branch,
                &land_ref,
                &landing.phase,
            )?;
            self.check_fence(landing.fence.as_ref())?;
            if self.ff_merge(&landing.branch, &land_ref)? {
                self.log(format!(
                    "Merged {} into {land_ref} ({} commit(s))",
                    landing.branch, landing.commit_count
                ));
                return self.land(
                    &landing,
                    &land_ref,
                    RUNG_FAST_FORWARD,
                    None,
                    verify.receipts,
                );
            }
        }

        self.log(format!(
            "FF failed for {}; rebasing onto {}",
            landing.branch, landing.base
        ));
        if !git(&landing.worktree, &["rebase", &landing.base])?.ok() {
            git(&landing.worktree, &["rebase", "--abort"])?;
            return self.merge_fallback(&landing);
        }
        let reverify = self.reverify(req, &landing.worktree)?;
        if !reverify.passed {
            self.log(format!(
                "post-rebase re-verification failed for {}; parking worktree at {}",
                landing.branch,
                landing.worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_DIVERGENT_BASE,
                format!(
                    "{} failed post-rebase re-verification against the advanced {}; its command \
                     graders no longer pass on the rebased tree; worktree preserved at {}",
                    landing.branch,
                    landing.base,
                    landing.worktree.display()
                ),
                reverify.receipts,
                None,
            ));
        }
        let verify = self.standing_verify(req, &landing.worktree);
        if !verify.passed {
            self.log(format!(
                "post-rebase standing verify failed for {}; parking worktree at {}",
                landing.branch,
                landing.worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_STANDING_VERIFY,
                format!(
                    "{} failed the standing build invariant (the `verify` key) against the rebased \
                     tree it would land; worktree preserved at {}",
                    landing.branch,
                    landing.worktree.display()
                ),
                verify.receipts,
                None,
            ));
        }
        let land_ref = self.materialize_landing_base(&landing.phase, &landing.base)?;
        self.stamp_trailers(
            req,
            &landing.worktree,
            &landing.branch,
            &land_ref,
            &landing.phase,
        )?;
        self.check_fence(landing.fence.as_ref())?;
        if self.ff_merge(&landing.branch, &land_ref)? {
            self.log(format!(
                "Merged {} into {land_ref} after rebase ({} commit(s))",
                landing.branch, landing.commit_count
            ));
            return self.land(
                &landing,
                &land_ref,
                RUNG_REBASE,
                None,
                flaked(reverify.receipts, verify.receipts),
            );
        }
        self.log(format!(
            "post-rebase FF failed for {}; parking worktree at {}",
            landing.branch,
            landing.worktree.display()
        ));
        Ok(self.park(
            req,
            PARK_KIND_DIVERGENT_BASE,
            format!(
                "{} cannot fast-forward {land_ref} even after a clean rebase + re-verify; \
                 worktree preserved at {}",
                landing.branch,
                landing.worktree.display()
            ),
            Vec::new(),
            None,
        ))
    }

    fn merge_fallback(&self, landing: &Landing<'_>) -> Result<SubmitOutcome, SubmitError> {
        let Landing {
            req,
            worktree,
            branch,
            base,
            ..
        } = landing;
        self.log(format!(
            "rebase failed for {branch}; attempting merge-fallback of {base} into {branch}"
        ));
        let pre_merge = git(worktree, &["rev-parse", "HEAD"])?.trimmed().to_owned();
        self.set_commit_identity(worktree)?;
        let merge = git(
            worktree,
            &[
                "merge",
                "--no-ff",
                "-m",
                &format!("flywheel: merge-fallback land of {branch} onto {base}"),
                base,
            ],
        )?;
        if !merge.ok() {
            if self.recovery_agent_max_turns > 0 {
                if let Some(resolver) = self.resolve_conflict.clone() {
                    return self.agent_resolve(landing, &pre_merge, resolver);
                }
                self.log(format!(
                    "recovery_agent_max_turns={} but no conflict resolver is wired; parking \
                     {branch} as merge-conflict",
                    self.recovery_agent_max_turns
                ));
            }
            git(worktree, &["merge", "--abort"])?;
            self.log(format!(
                "merge-fallback of {base} into {branch} conflicted; parking worktree at {}",
                worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_MERGE_CONFLICT,
                format!(
                    "{branch} cannot fast-forward or rebase onto {base}; the merge-fallback of \
                     the base into the branch conflicted; worktree preserved at {}",
                    worktree.display()
                ),
                Vec::new(),
                None,
            ));
        }
        self.verify_merged_tree_and_land(landing, &pre_merge, MergedTreeRung::MergeFallback, None)
    }

    fn agent_resolve(
        &self,
        landing: &Landing<'_>,
        pre_merge: &str,
        resolver: ConflictResolver,
    ) -> Result<SubmitOutcome, SubmitError> {
        let Landing {
            req,
            worktree,
            branch,
            base,
            ..
        } = landing;
        self.log(format!(
            "merge-fallback of {base} into {branch} conflicted; escalating to a bounded agent \
             session (max_turns={}, max_wall_seconds={})",
            self.recovery_agent_max_turns, self.recovery_agent_max_wall_seconds
        ));
        let prompt = render_conflict_resolution_prompt(req, branch, base);
        let started = Instant::now();
        let report = resolver(&ConflictResolutionRequest {
            prompt,
            worktree: worktree.clone(),
            max_turns: self.recovery_agent_max_turns,
            max_wall_seconds: self.recovery_agent_max_wall_seconds,
            model: self.recovery_agent_model.clone(),
        });
        let usage = match report {
            Ok(report) => AgentUsage {
                turns: report.turns,
                wall_seconds: report.wall_seconds,
            },
            Err(err) => {
                let wall = started
                    .elapsed()
                    .as_secs_f64()
                    .min(self.recovery_agent_max_wall_seconds);
                git(worktree, &["merge", "--abort"])?;
                git(worktree, &["reset", "--hard", pre_merge])?;
                self.log(format!(
                    "conflict-resolution session for {branch} crashed (ConflictResolutionError: \
                     {err}); parking worktree at {}",
                    worktree.display()
                ));
                return Ok(self.park(
                    req,
                    PARK_KIND_MERGE_CONFLICT,
                    format!(
                        "{branch} merge-fallback conflicted and the bounded conflict-resolution \
                         session crashed (ConflictResolutionError: {err}); worktree preserved at {}",
                        worktree.display()
                    ),
                    Vec::new(),
                    Some(AgentUsage {
                        turns: 0,
                        wall_seconds: wall,
                    }),
                ));
            }
        };

        if !self.complete_agent_merge(worktree)? {
            git(worktree, &["merge", "--abort"])?;
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "bounded agent session did not resolve the merge conflict on {branch} within its \
                 bounds ({} turn(s)/{:.1}s); parking worktree at {}",
                usage.turns,
                usage.wall_seconds,
                worktree.display()
            ));
            return Ok(self.park(
                req,
                PARK_KIND_MERGE_CONFLICT,
                format!(
                    "{branch} merge-fallback conflicted and the bounded conflict-resolution \
                     session did not produce a resolved tree within {} turn(s)/{:.1}s; worktree \
                     preserved at {}",
                    usage.turns,
                    usage.wall_seconds,
                    worktree.display()
                ),
                Vec::new(),
                Some(usage),
            ));
        }
        self.verify_merged_tree_and_land(
            landing,
            pre_merge,
            MergedTreeRung::AgentResolved,
            Some(usage),
        )
    }

    fn complete_agent_merge(&self, worktree: &Path) -> Result<bool, GitError> {
        if !git(worktree, &["ls-files", "--unmerged"])?
            .trimmed()
            .is_empty()
        {
            return Ok(false);
        }
        let merge_in_progress = git(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])?.ok();
        if merge_in_progress && !git(worktree, &["commit", "--no-edit"])?.ok() {
            return Ok(false);
        }
        Ok(git(worktree, &["status", "--porcelain"])?
            .trimmed()
            .is_empty())
    }

    fn verify_merged_tree_and_land(
        &self,
        landing: &Landing<'_>,
        pre_merge: &str,
        rung: MergedTreeRung,
        usage: Option<AgentUsage>,
    ) -> Result<SubmitOutcome, SubmitError> {
        let Landing {
            req,
            phase,
            worktree,
            branch,
            base,
            commit_count,
            ..
        } = landing;
        let label = rung.label();
        let prefix = rung.detail_prefix();
        let tree = rung.tree_word();
        let wt = worktree.display();

        let violations = self.merged_tree_protected_violations(branch, base)?;
        if !violations.is_empty() {
            let joined = violations.join(", ");
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "{label} tree for {branch} touches protected path(s) {joined}; refusing to merge, \
                 parking worktree at {wt}"
            ));
            return Ok(self.park(
                req,
                PARK_KIND_PROTECTED_PATHS,
                format!(
                    "{branch} {prefix}touches protected path(s) {joined} on the {tree} tree it \
                     would land; refusing to merge, worktree preserved at {wt}"
                ),
                Vec::new(),
                usage,
            ));
        }
        let reverify = self.reverify(req, worktree)?;
        if !reverify.passed {
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "{label} re-verification failed for {branch}; parking worktree at {wt}"
            ));
            return Ok(self.park(
                req,
                PARK_KIND_DIVERGENT_BASE,
                format!(
                    "{branch} {prefix}failed post-merge re-verification against the merged {base}; \
                     its command graders no longer pass on the {tree} tree; worktree preserved at {wt}"
                ),
                reverify.receipts,
                usage,
            ));
        }
        let verify = self.standing_verify(req, worktree);
        if !verify.passed {
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "{label} standing verify failed for {branch}; parking worktree at {wt}"
            ));
            return Ok(self.park(
                req,
                PARK_KIND_STANDING_VERIFY,
                format!(
                    "{branch} {prefix}failed the standing build invariant (the `verify` key) against \
                     the {tree} tree it would land; worktree preserved at {wt}"
                ),
                verify.receipts,
                usage,
            ));
        }
        let gate = self.held_out_gate(req, worktree)?;
        if !gate.passed {
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "{label} held-out gate blocked {branch}; parking worktree at {wt}"
            ));
            return Ok(self.park(
                req,
                PARK_KIND_HELD_OUT_GATE,
                format!(
                    "{branch} {prefix}was blocked by the declared held-out landing gate on the \
                     {tree} tree it would land; worktree preserved at {wt}"
                ),
                gate.receipts,
                usage,
            ));
        }

        let land_ref = self.materialize_landing_base(phase, base)?;
        if let Err(fenced) = self.check_fence(landing.fence.as_ref()) {
            git(worktree, &["reset", "--hard", pre_merge])?;
            return Err(fenced);
        }
        if !self.ff_merge(branch, &land_ref)? {
            git(worktree, &["reset", "--hard", pre_merge])?;
            self.log(format!(
                "{label} FF of {branch} onto {land_ref} was refused; parking worktree at {wt}"
            ));
            return Ok(self.park(
                req,
                PARK_KIND_DIVERGENT_BASE,
                format!(
                    "{branch} passed {label} re-verification but the fast-forward onto {land_ref} \
                     was refused; worktree preserved at {wt}"
                ),
                Vec::new(),
                usage,
            ));
        }
        match usage {
            Some(usage) => self.log(format!(
                "Merged {branch} into {land_ref} via agent-resolved conflict resolution \
                 ({commit_count} commit(s); {} turn(s)/{:.1}s)",
                usage.turns, usage.wall_seconds
            )),
            None => self.log(format!(
                "Merged {branch} into {land_ref} via merge-fallback ({commit_count} commit(s))"
            )),
        }
        self.land(
            landing,
            &land_ref,
            rung.rung(),
            usage,
            flaked(reverify.receipts, verify.receipts),
        )
    }

    fn land(
        &self,
        landing: &Landing<'_>,
        land_ref: &str,
        rung: &str,
        usage: Option<AgentUsage>,
        receipts: Vec<GateGraderReceipt>,
    ) -> Result<SubmitOutcome, SubmitError> {
        let landed_ref = git(&self.repo_root, &["rev-parse", land_ref])?
            .trimmed()
            .to_owned();
        self.record_landing(
            &landing.req.run_id,
            &Landed {
                strategy: LANDING_STRATEGY_MERGE.to_owned(),
                landed_ref: landed_ref.clone(),
                rung: rung.to_owned(),
                agent_turns: usage.map(|u| u.turns),
                agent_wall_seconds: usage.map(|u| u.wall_seconds),
                batch: Some(landing.batch.clone()),
                receipts,
            },
        );
        self.teardown_on_done(&landing.worktree, &landing.branch)?;
        Ok(SubmitOutcome::landed(LANDING_STRATEGY_MERGE, landed_ref))
    }

    fn contain(
        &self,
        request: &SubmitRequest,
        result: Result<SubmitOutcome, SubmitError>,
    ) -> SubmitOutcome {
        match result {
            Ok(outcome) => outcome,
            Err(err) => {
                let worktree = self.worktree(&request.task_id);
                self.log(format!(
                    "submit error for {} ({}: {err}); worktree left parked at {}",
                    request.task_id,
                    err.kind(),
                    worktree.display()
                ));
                self.park(
                    request,
                    PARK_KIND_SUBMIT_ERROR,
                    format!(
                        "submit raised {}: {err}; worktree left parked at {}",
                        err.kind(),
                        worktree.display()
                    ),
                    Vec::new(),
                    None,
                )
            }
        }
    }

    fn contain_panic(&self, request: &SubmitRequest, message: &str) -> SubmitOutcome {
        let detail = format!("submit strategy panicked: {message}");
        self.log(format!("submit panic for {}: {message}", request.task_id));
        self.park(request, PARK_KIND_SUBMIT_ERROR, detail, Vec::new(), None)
    }

    fn park(
        &self,
        req: &SubmitRequest,
        park_kind: &str,
        detail: String,
        receipts: Vec<GateGraderReceipt>,
        usage: Option<AgentUsage>,
    ) -> SubmitOutcome {
        self.record_landing_park(
            &req.run_id,
            &LandingParked {
                park_kind: park_kind.to_owned(),
                detail: detail.clone(),
                receipts,
                agent_turns: usage.map(|u| u.turns),
                agent_wall_seconds: usage.map(|u| u.wall_seconds),
                tree: self.tree_identity(req).unwrap_or_default(),
            },
        );
        SubmitOutcome::parked(park_kind, detail)
    }

    fn held_out_gate(
        &self,
        req: &SubmitRequest,
        worktree: &Path,
    ) -> Result<CheckVerdict, SubmitError> {
        let Some(source) = &self.held_out_source else {
            return Ok(CheckVerdict::pass_without_receipts());
        };
        let options = GateOptions {
            env: self.grader_env.clone(),
            per_grader_timeout: None,
        };
        let source = Arc::clone(source);
        let verdict = block_on_dedicated_thread(|| async {
            evaluate_held_out_gate(
                &req.task,
                source.as_ref(),
                worktree,
                &req.run_id,
                &options,
                Utc::now,
            )
            .await
        })
        .map_err(SubmitError::Runtime)?;
        let receipts = verdict
            .results
            .iter()
            .map(|record| GateGraderReceipt {
                grader_name: Some(grader_label(record)),
                passed: record.passed,
                output_excerpt: payload_excerpt(&record.payload),
                ..Default::default()
            })
            .collect();
        if verdict.blocks_landing() {
            self.log(format!(
                "held-out gate BLOCKED {} on the merged tree: {}",
                req.task_id, verdict.reason
            ));
        }
        Ok(CheckVerdict {
            passed: !verdict.blocks_landing(),
            receipts,
        })
    }

    pub fn protected_violations(&self, branch: &str, base: &str) -> Result<Vec<String>, GitError> {
        self.protected_in_diff(&format!("{base}...{branch}"))
    }

    pub fn merged_tree_protected_violations(
        &self,
        branch: &str,
        base: &str,
    ) -> Result<Vec<String>, GitError> {
        self.protected_in_diff(&format!("{base}..{branch}"))
    }

    fn protected_in_diff(&self, range: &str) -> Result<Vec<String>, GitError> {
        if self.protected_paths.is_empty() {
            return Ok(Vec::new());
        }
        let res = git(&self.repo_root, &["diff", "--name-only", range])?;
        if !res.ok() {
            return Ok(vec![format!("<diff failed: {}>", res.stderr.trim())]);
        }
        Ok(res
            .stdout
            .lines()
            .filter(|path| !path.is_empty())
            .filter(|path| {
                self.protected_paths
                    .iter()
                    .any(|pattern| protected_path_matches(path, pattern))
            })
            .map(str::to_owned)
            .collect())
    }

    fn reverify(&self, req: &SubmitRequest, worktree: &Path) -> Result<CheckVerdict, SubmitError> {
        let command_count = req
            .task
            .graders
            .iter()
            .filter(|g| matches!(g, Grader::Command(_)))
            .count();
        if command_count == 0 {
            self.log(format!(
                "{} has no command graders; nothing to re-verify after rebase",
                req.task_id
            ));
            return Ok(CheckVerdict::pass_without_receipts());
        }
        let options = CommandGraderOptions {
            cwd: Some(worktree.to_path_buf()),
            env: self.grader_env.clone(),
            ..CommandGraderOptions::default()
        };
        let once = || -> Result<(bool, Vec<GateGraderReceipt>), SubmitError> {
            let recorder = ReverifyRecorder::new();
            let run = block_on_dedicated_thread(|| async {
                run_command_graders(&req.task, &recorder, &req.run_id, 0, &options, Utc::now).await
            })
            .map_err(SubmitError::Runtime)?;
            let records = match run {
                Ok(records) => records,
                Err(err) => {
                    self.log(format!(
                        "re-verify {}: grader runner errored ({err}); treating as failed",
                        req.task_id
                    ));
                    recorder.records()
                }
            };
            let mut receipts = Vec::with_capacity(records.len());
            for record in &records {
                let label = grader_label(record);
                let verdict = if record.passed { "pass" } else { "FAIL" };
                self.log(format!(
                    "re-verify {}: {verdict} [{label}] ({}ms)",
                    req.task_id, record.duration_ms
                ));
                let excerpt = payload_excerpt(&record.payload);
                receipts.push(GateGraderReceipt {
                    grader_name: Some(record.grader_name.clone().unwrap_or(label)),
                    passed: record.passed,
                    failures: if record.passed {
                        Vec::new()
                    } else {
                        flake::failing_tests(&excerpt)
                    },
                    output_excerpt: excerpt,
                    duration_ms: Some(record.duration_ms),
                    ..Default::default()
                });
            }
            let passed = records.len() == command_count && records.iter().all(|r| r.passed);
            Ok((passed, receipts))
        };
        let (passed, receipts) = once()?;
        if passed {
            return Ok(CheckVerdict { passed, receipts });
        }
        self.log(format!(
            "re-verify {}: rerunning the command graders on the same tree",
            req.task_id
        ));
        let (again, rerun) = once()?;
        let (passed, receipts) = flake::rerun_verdict(receipts, false, Some((rerun, again)));
        if passed {
            self.log(format!(
                "re-verify {} is a FLAKE (failed, then passed on the same tree)",
                req.task_id
            ));
        }
        Ok(CheckVerdict { passed, receipts })
    }

    fn standing_verify(&self, req: &SubmitRequest, worktree: &Path) -> CheckVerdict {
        let Some(command) = &self.verify_command else {
            return CheckVerdict::pass_without_receipts();
        };
        self.log(format!(
            "standing verify for {}: {command:?} in {}",
            req.task_id,
            worktree.display()
        ));
        let once = || {
            let started = std::time::Instant::now();
            let proc = run_shell(command, worktree, self.grader_env.as_ref());
            let took = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let output = format!("{}\n{}", proc.stdout, proc.stderr);
            let excerpt = bounded_output_excerpt(
                &[proc.stdout.as_str(), proc.stderr.as_str()],
                GATE_EXCERPT_MAX_BYTES,
            );
            let run = flake::CheckRun::new(proc.ok(), &output, excerpt, took);
            (run, proc)
        };
        let (first, proc) = once();
        let rerun = if first.passed {
            None
        } else {
            self.log(format!(
                "standing verify FAILED (exit {}) for {} in {}ms: {}; rerunning it on the same tree",
                proc.code
                    .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
                req.task_id,
                first.duration_ms,
                failed_tail(&proc)
            ));
            let (second, proc) = once();
            if !second.passed {
                self.log(format!(
                    "standing verify FAILED again (exit {}) for {}: {}",
                    proc.code
                        .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
                    req.task_id,
                    failed_tail(&proc)
                ));
            }
            Some(second)
        };
        let receipt = flake::receipt(Some(command.clone()), &first, rerun.as_ref());
        if receipt.flaky {
            self.log(format!(
                "standing verify for {} is a FLAKE (failed, then passed on the same tree){}",
                req.task_id,
                if receipt.failures.is_empty() {
                    String::new()
                } else {
                    format!(": {}", receipt.failures.join(", "))
                }
            ));
        }
        CheckVerdict {
            passed: receipt.passed,
            receipts: vec![receipt],
        }
    }

    pub fn stamp_trailers(
        &self,
        req: &SubmitRequest,
        worktree: &Path,
        branch: &str,
        base: &str,
        phase: &str,
    ) -> Result<(), SubmitError> {
        let new_tip = stamp_commit_messages(
            &self.repo_root,
            base,
            branch,
            &provenance_trailers(&req.task_id, &req.run_id, phase),
        )?;
        git_checked(worktree, &["reset", "--hard", &new_tip])?;
        Ok(())
    }

    pub fn base_is_checked_out(&self, base: &str) -> Result<bool, GitError> {
        Ok(checked_out_branch(&self.repo_root)?.as_deref() == Some(base))
    }

    pub fn ff_merge(&self, branch: &str, base: &str) -> Result<bool, GitError> {
        if self.base_is_checked_out(base)? {
            return Ok(git(&self.repo_root, &["merge", "--ff-only", branch])?.ok());
        }
        Ok(git(
            &self.repo_root,
            &["fetch", ".", &format!("{branch}:{base}")],
        )?
        .ok())
    }

    pub fn cleanup(&self, worktree: &Path, branch: &str) -> Result<(), GitError> {
        let worktree_str = worktree.to_string_lossy().into_owned();
        git(
            &self.repo_root,
            &["worktree", "remove", worktree_str.as_str()],
        )?;
        git(&self.repo_root, &["branch", "-D", branch])?;
        Ok(())
    }

    fn teardown_on_done(&self, worktree: &Path, branch: &str) -> Result<(), GitError> {
        if self.on_done == "preserve" {
            self.log(format!(
                "on_done=preserve; keeping landed worktree at {} for inspection",
                worktree.display()
            ));
            return Ok(());
        }
        self.cleanup(worktree, branch)
    }

    fn teardown_on_failure(
        &self,
        worktree: &Path,
        branch: &str,
        status: Status,
    ) -> Result<SubmitOutcome, GitError> {
        if self.on_failure == "destroy" {
            let reason = format!(
                "Lifecycle {status}; on_failure=destroy, removing worktree at {}",
                worktree.display()
            );
            self.log(&reason);
            self.cleanup(worktree, branch)?;
            return Ok(SubmitOutcome::no_op(reason));
        }
        let reason = format!(
            "Lifecycle {status}; worktree preserved at {}",
            worktree.display()
        );
        self.log(&reason);
        Ok(SubmitOutcome::no_op(reason))
    }

    pub fn record_landing_park(&self, run_id: &str, park: &LandingParked) {
        self.append_witness(
            run_id,
            DomainEventPayload::LandingParked(park.clone()),
            "landing-parked",
        );
    }

    pub fn record_landing(&self, run_id: &str, landed: &Landed) {
        self.append_witness(run_id, DomainEventPayload::Landed(landed.clone()), "landed");
    }

    fn append_witness(&self, run_id: &str, payload: DomainEventPayload, label: &str) {
        let Some(store) = &self.store else {
            return;
        };
        let mut append = || -> Result<(), StoreError> {
            let Some(lifecycle) = store.load_lifecycle(run_id)? else {
                self.log(format!(
                    "cannot record {label} event: no lifecycle for {run_id}"
                ));
                return Ok(());
            };
            let event = DomainEvent::new(run_id, Utc::now(), payload.clone());
            store.append_domain_event(&event, lifecycle.version)?;
            Ok(())
        };
        let result = match &self.ledger_guard {
            Some(guard) => guard.guard(&self.repo_root, run_id, &mut append),
            None => append().map_err(LedgerWriteError::Store),
        };
        if let Err(err) = result {
            self.log(format!(
                "failed to record {label} event for {run_id} ({err})"
            ));
        }
    }
}

impl GitWorktreeSubmitter {
    pub fn landing_candidate(&self, req: &SubmitRequest) -> Result<CandidateTree, String> {
        let phase = self.phase_of(req.task_file.as_deref());
        let branch = self.branch(&req.task_id, &phase);
        let base = self.landing_base_for(&phase).map_err(|e| e.to_string())?;
        if !self.branch_exists(&branch).map_err(|e| e.to_string())? {
            return Err(format!("task branch {branch} does not exist"));
        }
        let scratch = std::env::temp_dir().join(format!(
            "flywheel-candidate-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let scratch_arg = scratch.to_string_lossy().into_owned();
        let added = git(
            &self.repo_root,
            &["worktree", "add", "--detach", &scratch_arg, &branch],
        )
        .map_err(|e| e.to_string())?;
        if !added.ok() {
            let _ = fs::remove_dir_all(&scratch);
            return Err(format!(
                "cannot check out {branch} into a scratch tree: {}",
                added.stderr.trim()
            ));
        }
        let repo_root = self.repo_root.clone();
        let tree = CandidateTree::new(scratch.clone()).with_cleanup(move || {
            let _ = git(&repo_root, &["worktree", "remove", "--force", &scratch_arg]);
            let _ = fs::remove_dir_all(&scratch);
            let _ = git(&repo_root, &["worktree", "prune"]);
        });
        if self
            .is_ancestor(&base, &branch)
            .map_err(|e| e.to_string())?
        {
            return Ok(tree);
        }
        let identity = [
            "-c",
            &format!("user.name={WORKTREE_COMMIT_IDENTITY_NAME}"),
            "-c",
            &format!("user.email={WORKTREE_COMMIT_IDENTITY_EMAIL}"),
        ]
        .map(str::to_owned);
        let with_identity = |args: &[&str]| -> Vec<String> {
            identity
                .iter()
                .cloned()
                .chain(args.iter().map(|a| (*a).to_owned()))
                .collect()
        };
        let run = |args: Vec<String>| {
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            git(tree.path(), &argv).map_err(|e| e.to_string())
        };
        if run(with_identity(&["rebase", &base]))?.ok() {
            self.log(format!(
                "re-land candidate: {branch} rebased onto {base} in {}",
                tree.path().display()
            ));
            return Ok(tree);
        }
        run(vec!["rebase".into(), "--abort".into()])?;
        let merged = run(with_identity(&["merge", "--no-ff", "--no-edit", &base]))?;
        if merged.ok() {
            self.log(format!(
                "re-land candidate: {branch} conflicts rebasing onto {base}; grading {base} \
                 merged into it in {}",
                tree.path().display()
            ));
            return Ok(tree);
        }
        run(vec!["merge".into(), "--abort".into()])?;
        Err(format!(
            "{branch} conflicts with {base} both rebased and merged; no candidate tree to grade"
        ))
    }
}

impl LandingCandidate for GitWorktreeSubmitter {
    fn candidate_tree(&self, request: &SubmitRequest) -> Result<CandidateTree, String> {
        self.landing_candidate(request)
    }
}

impl SubmitStrategy for GitWorktreeSubmitter {
    fn prepare_sandbox(&self, request: &SandboxRequest) -> Result<SandboxHandle, PrepareError> {
        let phase = self.phase_of(request.task_file.as_deref());
        let branch = self.branch(&request.task_id, &phase);
        Ok(SandboxHandle::new(self.prepare_worktree(request)?).with_commit_branch(branch))
    }

    fn submit(&self, request: &SubmitRequest) -> SubmitOutcome {
        let result = self.submit_inner(request);
        self.contain(request, result)
    }

    fn is_landable(&self, request: &SubmitRequest) -> LandabilityVerdict {
        match self.landability(request) {
            Ok(verdict) => verdict,
            Err(err) => LandabilityVerdict::not_landable(format!(
                "cannot inspect the worktree for {}: {err}",
                request.task_id
            )),
        }
    }
}

pub fn build_merge_submitter(
    request: &crate::submit_registry::SubmitBuildRequest,
) -> GitWorktreeSubmitter {
    let policy = request.policy.as_deref();
    let mut submitter = GitWorktreeSubmitter::new(
        request.repo_root.clone(),
        request.tasks_dir.clone(),
        request.worktrees_dir.clone(),
        request.phase_base.clone(),
        request.lock_path.clone(),
        Arc::clone(&request.log),
    )
    .with_protected_paths(request.protected_paths.iter().cloned())
    .with_retention(request.on_done.clone(), request.on_failure.clone())
    .with_ledger_guard(Arc::new(
        crate::disk_preflight::DiskPreflight::new().with_log(Arc::clone(&request.log)),
    ));
    submitter.store = request.store.clone();
    submitter.grader_env = request.grader_env.clone();
    submitter.held_out_source = request.held_out_source.clone();
    submitter.resolve_conflict = request.resolve_conflict.clone();
    if let Some(policy) = policy {
        submitter.verify_command = policy.submit_verify.clone();
        submitter.recovery_agent_max_turns =
            u32::try_from(policy.submit_recovery_agent_max_turns.max(0)).unwrap_or(u32::MAX);
        submitter.recovery_agent_max_wall_seconds = policy.submit_recovery_agent_max_wall_seconds;
        submitter.recovery_agent_model = policy.model.clone();
    }
    submitter
}

fn grader_label(record: &GraderResultRecord) -> String {
    record.grader_name.clone().unwrap_or_else(|| {
        record
            .grader_spec
            .get("run")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    })
}

fn absolutize(anchor: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        fs::canonicalize(anchor.join(path)).unwrap_or_else(|_| anchor.join(path))
    }
}

fn remove_if_present(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        let _ = err;
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use flywheel_core::events::LifecycleInitialized;
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_core::task::{CommandGrader, Task};

    pub fn git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = git(cwd, args).expect("git spawns");
        assert!(
            out.ok(),
            "git {args:?} failed in {}: {}",
            cwd.display(),
            out.stderr
        );
        out.trimmed().to_owned()
    }

    pub fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git_ok(path, &["init", "-b", "main"]);
        git_ok(path, &["config", "user.email", "landing-test@example.com"]);
        git_ok(path, &["config", "user.name", "landing test"]);
        git_ok(path, &["config", "commit.gpgsign", "false"]);
        fs::write(path.join("README.md"), "base\n").unwrap();
        fs::write(path.join("file.txt"), "line1\n").unwrap();
        git_ok(path, &["add", "-A"]);
        git_ok(path, &["commit", "-m", "init"]);
    }

    pub fn rev(repo: &Path, r: &str) -> String {
        git_ok(repo, &["rev-parse", r])
    }

    pub fn commit(cwd: &Path, file: &str, body: &str, message: &str) -> String {
        fs::write(cwd.join(file), body).unwrap();
        git_ok(cwd, &["add", "-A"]);
        git_ok(cwd, &["commit", "-m", message]);
        rev(cwd, "HEAD")
    }

    pub fn task_file(repo: &Path, phase: &str, task_id: &str, run: &str) -> PathBuf {
        let tf = repo
            .join(".flywheel")
            .join("tasks")
            .join("active")
            .join(phase)
            .join(format!("{task_id}.json"));
        fs::create_dir_all(tf.parent().unwrap()).unwrap();
        fs::write(
            &tf,
            serde_json::json!({
                "id": task_id,
                "goal": format!("Goal for {task_id}."),
                "graders": [{"type": "command", "run": run}],
            })
            .to_string(),
        )
        .unwrap();
        tf
    }

    pub fn sandbox_req(tf: &Path, task_id: &str) -> SandboxRequest {
        SandboxRequest {
            task_id: task_id.to_owned(),
            task_file: Some(tf.to_path_buf()),
            run_id: None,
            mode: flywheel_orchestrator::strategy::SandboxMode::Fresh,
            source_ref: String::new(),
        }
    }

    pub fn submit_req(
        tf: &Path,
        task_id: &str,
        sandbox: &Path,
        status: Status,
        runs: &[&str],
    ) -> SubmitRequest {
        let graders = runs
            .iter()
            .map(|run| Grader::Command(CommandGrader::new(*run).unwrap()))
            .collect();
        let task = Task::new(format!("Goal for {task_id}."), graders).with_id(task_id);
        let mut req = SubmitRequest::new(task, "run-1", status, sandbox);
        req.task_file = Some(tf.to_path_buf());
        req
    }

    pub fn ledger() -> Arc<InMemoryStore> {
        let store = InMemoryStore::new();
        let seed = DomainEvent::new(
            "run-1",
            Utc::now(),
            DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
                task_id: "t1".into(),
                ..LifecycleInitialized::default()
            }),
        );
        store.append_domain_event(&seed, 0).unwrap();
        Arc::new(store)
    }

    pub fn parked(store: &InMemoryStore) -> Vec<LandingParked> {
        store
            .list_domain_events("run-1")
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                DomainEventPayload::LandingParked(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    pub fn landed(store: &InMemoryStore) -> Vec<Landed> {
        store
            .list_domain_events("run-1")
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                DomainEventPayload::Landed(l) => Some(l),
                _ => None,
            })
            .collect()
    }

    pub fn quiet() -> Logger {
        Arc::new(|_m: &str| {})
    }

    pub fn submitter(repo: &Path, store: Arc<InMemoryStore>) -> GitWorktreeSubmitter {
        let worktrees = repo.join(".flywheel").join("worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        GitWorktreeSubmitter::new(
            repo,
            repo.join(".flywheel").join("tasks"),
            worktrees,
            "main",
            repo.join(".flywheel").join(".merge.lock"),
            quiet(),
        )
        .with_store(store)
    }

    pub fn is_ancestor(repo: &Path, ancestor: &str, rev: &str) -> bool {
        git(repo, &["merge-base", "--is-ancestor", ancestor, rev])
            .unwrap()
            .ok()
    }

    pub fn branch_exists(repo: &Path, branch: &str) -> bool {
        git(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .unwrap()
        .ok()
    }

    pub fn trailer_value(repo: &Path, sha: &str, key: &str) -> String {
        git_ok(
            repo,
            &[
                "show",
                "-s",
                &format!("--format=%(trailers:key={key},valueonly)"),
                sha,
            ],
        )
    }

    pub fn range_shas(repo: &Path, range: &str) -> Vec<String> {
        git_ok(repo, &["rev-list", "--reverse", range])
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    pub fn merge_bearing_branch(wt: &Path) -> String {
        commit(wt, "file.txt", "line1-branch\n", "diverge file.txt");
        commit(wt, "file.txt", "line1\n", "revert file.txt")
    }
}

mod batch;
use batch::LandingFence;

#[cfg(all(test, unix))]
mod tests {
    use super::test_support::*;
    use super::*;
    use flywheel_core::events::LANDING_PARK_KINDS;
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_orchestrator::held_out_gate::FilesystemHeldOutGraderSource;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        init_repo(&path);
        (dir, path)
    }

    fn prepared(
        s: &GitWorktreeSubmitter,
        repo: &Path,
        phase: &str,
        task_id: &str,
        run: &str,
    ) -> (PathBuf, PathBuf) {
        let tf = task_file(repo, phase, task_id, run);
        let wt = s.prepare_worktree(&sandbox_req(&tf, task_id)).unwrap();
        (tf, wt)
    }

    #[test]
    fn git_outputs_are_data_and_checked_calls_fail_loudly() {
        let (_dir, repo) = repo();
        let out = git(&repo, &["rev-parse", "--verify", "nope"]).unwrap();
        assert!(!out.ok());
        let err = git_checked(&repo, &["rev-parse", "--verify", "nope"]).unwrap_err();
        assert!(matches!(err, GitError::Failed { .. }));
        assert!(err.to_string().contains("rev-parse --verify nope"));
        assert_eq!(
            git_checked(&repo, &["rev-parse", "main"])
                .unwrap()
                .trimmed(),
            rev(&repo, "main")
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_git_would_write_through_are_refused() {
        let (tmp, repo) = repo();
        let wt = tmp.path().join("linked-wt");
        let branch = "planted";
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
        );
        let own = PathBuf::from(git_ok(&wt, &["rev-parse", "--absolute-git-dir"]));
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
            for args in [
                &["-c", "a.b=c", "commit", "--allow-empty", "-m", "x"][..],
                &["checkout", "--detach"],
                &["rebase", "main"],
            ] {
                let err = git(&wt, args).unwrap_err();
                assert!(err.to_string().contains("is a link"), "{err}");
            }
            assert!(git(&wt, &["rev-parse", "HEAD"]).unwrap().ok());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "keep me\n");
            fs::remove_file(&link).unwrap();
            if let Some(kept) = kept {
                fs::write(&link, kept).unwrap();
            }
            refuse_links(&wt).unwrap();
        }
    }

    #[test]
    fn progress_probe_tracks_head_and_errs_on_a_missing_sandbox() {
        let (_dir, repo) = repo();
        let probe = git_progress_probe(&repo);
        let before = probe().unwrap();
        assert_eq!(before, rev(&repo, "HEAD"));
        fs::write(repo.join("dirty.txt"), "x").unwrap();
        assert_eq!(
            probe().unwrap(),
            before,
            "an uncommitted edit is not progress"
        );
        commit(&repo, "a.txt", "1", "feat: a");
        assert_ne!(probe().unwrap(), before);
        let missing = git_progress_probe(repo.join("absent"));
        assert!(missing().is_err());
    }

    #[test]
    fn checked_out_branch_reports_detached_head_as_none() {
        let (_dir, repo) = repo();
        assert_eq!(checked_out_branch(&repo).unwrap().as_deref(), Some("main"));
        git_ok(&repo, &["checkout", "-q", "--detach"]);
        assert_eq!(checked_out_branch(&repo).unwrap(), None);
    }

    #[test]
    fn merge_lock_is_exclusive_across_holders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(".merge.lock");
        let first = merge_lock(&path).unwrap();
        assert_eq!(first.path(), path);
        let acquired = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&acquired);
        let p = path.clone();
        let waiter = std::thread::spawn(move || {
            let _second = merge_lock(&p).unwrap();
            flag.store(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            acquired.load(Ordering::SeqCst),
            0,
            "second holder must block"
        );
        drop(first);
        waiter.join().unwrap();
        assert_eq!(acquired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_merge_lock_wait_is_bounded_and_names_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".merge.lock");
        use std::os::unix::process::CommandExt;
        let mut other = std::process::Command::new("flock")
            .arg(&path)
            .args(["sleep", "60"])
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock_holders(&path).is_empty() {
            assert!(Instant::now() < deadline, "flock(1) never took it");
            std::thread::sleep(Duration::from_millis(50));
        }
        let started = Instant::now();
        let waited = merge_lock_within(&path, Duration::from_secs(1));
        // SAFETY: signals the process group this test started.
        unsafe { libc::kill(-(other.id() as i32), libc::SIGKILL) };
        let _ = other.wait();
        let e = waited.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        let text = e.to_string();
        assert!(
            text.contains("waited 1s for the merge lock")
                && text.contains(&format!("pid {}", other.id())),
            "{text}"
        );
        let held = merge_lock_within(&path, Duration::from_secs(5)).unwrap();
        let note = std::fs::read_to_string(&path).unwrap();
        assert!(
            note.starts_with(&format!("{} ", std::process::id())),
            "{note}"
        );
        drop(held);
    }

    #[test]
    fn excerpts_join_segments_and_keep_the_tail() {
        assert_eq!(bounded_output_excerpt(&["a", "", "b"], 100), "a\nb");
        let big = format!("{}TAIL", "A".repeat(50));
        let excerpt = bounded_output_excerpt(&[&big], 8);
        assert_eq!(excerpt, "AAAATAIL");
        let mut payload = JsonObject::new();
        payload.insert("stdout_tail".into(), Value::String("out".into()));
        payload.insert("stderr_tail".into(), Value::String(String::new()));
        payload.insert("spawn_error".into(), Value::String("boom".into()));
        assert_eq!(payload_excerpt(&payload), "out\nboom");
    }

    #[test]
    fn protected_path_glob_matches_like_pure_posix_path_full_match() {
        assert!(protected_path_matches("conftest.py", "conftest.py"));
        assert!(!protected_path_matches("sub/conftest.py", "conftest.py"));
        assert!(protected_path_matches(
            ".github/workflows/ci.yml",
            ".github/**"
        ));
        assert!(protected_path_matches(".github", ".github/**"));
        assert!(protected_path_matches("a/b/c.py", "**/*.py"));
        assert!(protected_path_matches("c.py", "**/*.py"));
        assert!(!protected_path_matches("a/b/c.pyc", "**/*.py"));
        assert!(protected_path_matches("scripts/x", "scripts/*"));
        assert!(!protected_path_matches("scripts/x/y", "scripts/*"));
        assert!(protected_path_matches("a1", "a[0-9]"));
        assert!(!protected_path_matches("ab", "a[0-9]"));
        assert!(protected_path_matches("ab", "a[!0-9]"));
        assert!(protected_path_matches("ab", "a?"));
        assert!(protected_path_matches("a[", "a["));
    }

    #[test]
    fn conflict_prompt_matches_golden() {
        let req = SubmitRequest::new(
            flywheel_core::task::Task::new("Add the thing.", Vec::new()).with_id("t1"),
            "run-1",
            Status::Done,
            "/sb",
        );
        let prompt = render_conflict_resolution_prompt(&req, "flywheel/01/t1", "main");
        assert_eq!(
            prompt,
            "You are resolving a git merge conflict, nothing more.\n\n\
             The branch `flywheel/01/t1` implements this already-completed and verified task:\n\n\
             Add the thing.\n\n\
             A merge of the base branch `main` into `flywheel/01/t1` is in progress in this \
             worktree and has left conflict markers. Your ONLY job is to resolve every \
             conflicted file so the merged result preserves the task's completed work and the \
             base's changes together, then stage the resolved files with `git add`.\n\n\
             Strict rules:\n\
             - Resolve only the merge conflicts. Do NOT re-implement the task, add features, or \
             edit anything unrelated to a conflict.\n\
             - Leave no conflict markers (<<<<<<<, =======, >>>>>>>).\n\
             - Do NOT run `git commit`, `git merge --abort`, or `git reset`; the harness commits \
             and verifies the result.\n\
             - Do NOT touch verification config, graders, or CI.\n"
        );
    }

    #[test]
    fn fresh_prepare_creates_worktree_on_task_branch_with_identity() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (_tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        assert_eq!(wt, repo.join(".flywheel/worktrees/t1"));
        assert!(wt.is_dir());
        assert_eq!(
            git_ok(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "flywheel/01-phase/t1"
        );
        assert_eq!(rev(&wt, "HEAD"), rev(&repo, "main"));
        assert_eq!(
            git_ok(&wt, &["config", "user.name"]),
            WORKTREE_COMMIT_IDENTITY_NAME
        );
        assert_eq!(
            git_ok(&wt, &["config", "user.email"]),
            WORKTREE_COMMIT_IDENTITY_EMAIL
        );
        assert!(s.is_registered_worktree(&wt).unwrap());
        let handle = s
            .prepare_sandbox(&sandbox_req(&repo.join("x.json"), "t2"))
            .unwrap();
        assert_eq!(handle.path, repo.join(".flywheel/worktrees/t2"));
        assert!(!handle.has_contributions());
        assert_eq!(handle.commit_branch.as_deref(), Some("flywheel/_root/t2"));
        assert!(branch_exists(&repo, "flywheel/_root/t2"));
    }

    #[test]
    fn reused_parked_worktree_rebases_onto_advanced_base() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "work.txt", "w", "agent work");
        commit(&repo, "other.txt", "o", "base advances");
        let again = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap();
        assert_eq!(again, wt);
        assert!(
            wt.join("other.txt").exists(),
            "rebased onto the advanced base"
        );
        assert!(wt.join("work.txt").exists(), "prior commits carry forward");
    }

    #[test]
    fn dirty_parked_worktree_still_rebases_and_keeps_its_commits_and_edits() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "work.txt", "w\n", "agent work");
        fs::write(wt.join("work.txt"), "w\nuncommitted\n").unwrap();
        commit(&repo, "other.txt", "o", "base advances");
        let again = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap();
        assert_eq!(again, wt);
        assert!(
            git(&repo, &["log", "--format=%s", "flywheel/01-phase/t1"])
                .unwrap()
                .stdout
                .lines()
                .any(|subject| subject == "agent work"),
            "the parked branch's committed work must survive a dirty-tree rebase"
        );
        assert!(
            wt.join("other.txt").exists(),
            "rebased onto the advanced base"
        );
        assert_eq!(
            fs::read_to_string(wt.join("work.txt")).unwrap(),
            "w\nuncommitted\n",
            "the uncommitted edit carries forward"
        );
    }

    #[test]
    fn conflicting_parked_worktree_is_discarded_unless_its_run_is_done() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "file.txt", "line1-branch\n", "agent edit");
        commit(&repo, "file.txt", "line1-main\n", "base edit");
        let fresh = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap();
        assert_eq!(fresh, wt);
        assert_eq!(rev(&wt, "HEAD"), rev(&repo, "main"));
        assert_eq!(
            fs::read_to_string(wt.join("file.txt")).unwrap(),
            "line1-main\n"
        );

        commit(&wt, "file.txt", "line1-verified\n", "verified work");
        let verified_tip = rev(&wt, "HEAD");
        commit(&repo, "file.txt", "line1-main-2\n", "base edit 2");
        let mut lc = flywheel_core::lifecycle::Lifecycle::new("t1").with_run_id("run-done");
        for st in [
            Status::Ready,
            Status::Running,
            Status::Validating,
            Status::Done,
        ] {
            lc.transition_to(st, "", Some(Utc::now())).unwrap();
        }
        store.create_lifecycle(&lc).unwrap();
        let mut req = sandbox_req(&tf, "t1");
        req.run_id = Some("run-done".into());
        let err = s.prepare_worktree(&req).unwrap_err();
        assert!(err.0.contains("refusing to discard verified work"), "{err}");
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), verified_tip);
        assert!(wt.is_dir());
    }

    #[test]
    fn worktree_dir_removed_recreates_on_surviving_branch() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let tip = commit(&wt, "work.txt", "w", "agent work");
        fs::remove_dir_all(&wt).unwrap();
        git_ok(&repo, &["worktree", "prune"]);
        let again = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap();
        assert_eq!(again, wt);
        assert_eq!(rev(&wt, "HEAD"), tip);
    }

    #[test]
    fn half_present_state_is_refused_not_clobbered() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let tf = task_file(&repo, "01-phase", "t1", "true");
        let wt = s.worktree("t1");
        fs::create_dir_all(&wt).unwrap();
        let err = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap_err();
        assert!(err.0.contains("no branch flywheel/01-phase/t1"), "{err}");
        git_ok(&repo, &["branch", "flywheel/01-phase/t1", "main"]);
        let err = s.prepare_worktree(&sandbox_req(&tf, "t1")).unwrap_err();
        assert!(err.0.contains("not a registered worktree"), "{err}");
    }

    #[test]
    fn scrub_clears_stale_locks_and_aborts_in_progress_merge() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (_tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "file.txt", "line1-branch\n", "agent edit");
        commit(&repo, "file.txt", "line1-main\n", "base edit");
        assert!(
            !git(&wt, &["merge", "main"]).unwrap().ok(),
            "merge conflicts"
        );
        let git_dir = PathBuf::from(git_ok(&wt, &["rev-parse", "--git-dir"]));
        fs::write(git_dir.join("index.lock"), "").unwrap();
        s.scrub_worktree_locks(&wt, "flywheel/01-phase/t1").unwrap();
        assert!(!git_dir.join("index.lock").exists());
        assert!(
            !git(&wt, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                .unwrap()
                .ok()
        );
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    #[test]
    fn landability_requires_a_clean_tree_with_commits_and_never_mutates() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let empty = s.is_landable(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(!empty.landable);
        assert!(empty.reason.contains("main"), "{}", empty.reason);

        fs::write(wt.join("dirty.txt"), "uncommitted").unwrap();
        let dirty = s.is_landable(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(!dirty.landable);
        assert!(dirty.reason.contains("uncommitted"));
        fs::remove_file(wt.join("dirty.txt")).unwrap();

        commit(&wt, "feature.txt", "x", "feat");
        fs::write(wt.join("feature.txt"), "x-modified").unwrap();
        let precedence = s.is_landable(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(!precedence.landable);
        assert!(precedence.reason.contains("uncommitted"));
        git_ok(&wt, &["checkout", "--", "feature.txt"]);

        let base_before = rev(&repo, "main");
        let branch_before = rev(&repo, "flywheel/01-phase/t1");
        let ok = s.is_landable(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(
            ok,
            LandabilityVerdict::landable().with_tree(format!("{base_before}..{branch_before}")),
            "it names what it would land"
        );
        assert!(wt.exists());
        assert_eq!(rev(&repo, "main"), base_before);
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_before);
        assert!(!repo.join("feature.txt").exists());
    }

    #[test]
    fn non_done_parks_by_default_and_destroys_on_request() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Failed, &["true"]));
        assert!(matches!(&outcome, SubmitOutcome::NoOp { reason } if reason.contains("preserved")));
        assert!(wt.exists());
        assert!(landed(&store).is_empty());
        assert!(
            parked(&store).is_empty(),
            "a non-DONE park is not a landing park"
        );

        let destroy = s.clone().with_retention("destroy", "destroy");
        let outcome = destroy.submit(&submit_req(&tf, "t1", &wt, Status::Failed, &["true"]));
        assert!(matches!(&outcome, SubmitOutcome::NoOp { reason } if reason.contains("removing")));
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "flywheel/01-phase/t1"));
    }

    #[test]
    fn done_with_uncommitted_tree_parks_uncommitted_work() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        fs::write(wt.join("stray.txt"), "left behind").unwrap();
        let base_before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(
            outcome,
            SubmitOutcome::parked(
                PARK_KIND_UNCOMMITTED_WORK,
                format!(
                    "DONE with an uncommitted tree on flywheel/01-phase/t1; worktree preserved at {}",
                    wt.display()
                )
            )
        );
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_UNCOMMITTED_WORK);
        assert!(parks[0].receipts.is_empty());
    }

    #[test]
    fn done_with_empty_diff_cleans_up_without_a_witness() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::NoOp { reason } if reason.contains("nothing to merge"))
        );
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "flywheel/01-phase/t1"));
        assert!(landed(&store).is_empty());
        assert!(parked(&store).is_empty());
    }

    #[test]
    fn unresolvable_base_parks_instead_of_deleting_committed_work() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let work = commit(&wt, "feature.txt", "x", "work");
        git_ok(&repo, &["branch", "-m", "main", "trunk"]);
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. }
            if park_kind == PARK_KIND_SUBMIT_ERROR),
            "expected a submit-error park, got {outcome:?}"
        );
        assert!(wt.exists());
        assert!(branch_exists(&repo, "flywheel/01-phase/t1"));
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), work);
        assert!(landed(&store).is_empty());
        let verdict = s.landability(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            verdict.is_err(),
            "landability must not report an empty diff"
        );
    }

    #[test]
    fn protected_path_touch_parks_without_receipts() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store))
            .with_protected_paths(["conftest.py", ".github/**"]);
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        commit(&wt, "conftest.py", "tampered", "edit conftest");
        let base_before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, detail }
            if park_kind == PARK_KIND_PROTECTED_PATHS && detail.contains("conftest.py"))
        );
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_PROTECTED_PATHS);
        assert!(parks[0].receipts.is_empty());
        assert!(landed(&store).is_empty());
    }

    #[test]
    fn clean_ff_lands_stamps_trailers_and_tears_down() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "a.txt", "1", "feat: a");
        commit(&wt, "b.txt", "2", "feat: b");
        let pre_trees: Vec<String> = range_shas(&wt, "main..HEAD")
            .iter()
            .map(|c| git_ok(&wt, &["rev-parse", &format!("{c}^{{tree}}")]))
            .collect();
        let before = rev(&repo, "main");

        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));

        let after = rev(&repo, "main");
        assert_ne!(after, before);
        assert_eq!(
            outcome,
            SubmitOutcome::landed(LANDING_STRATEGY_MERGE, after.clone())
        );
        assert!(repo.join("a.txt").exists() && repo.join("b.txt").exists());
        assert!(!wt.exists());
        assert!(!branch_exists(&repo, "flywheel/01-phase/t1"));
        let shas = range_shas(&repo, &format!("{before}..{after}"));
        assert_eq!(shas.len(), 2);
        for sha in &shas {
            assert_eq!(trailer_value(&repo, sha, "Flywheel-Task"), "t1");
            assert_eq!(trailer_value(&repo, sha, "Flywheel-Run"), "run-1");
            assert_eq!(trailer_value(&repo, sha, "Flywheel-Phase"), "01-phase");
        }
        let post_trees: Vec<String> = shas
            .iter()
            .map(|c| git_ok(&repo, &["rev-parse", &format!("{c}^{{tree}}")]))
            .collect();
        assert_eq!(post_trees, pre_trees);
        let lands = landed(&store);
        assert_eq!(lands.len(), 1);
        assert_eq!(lands[0].strategy, LANDING_STRATEGY_MERGE);
        assert_eq!(lands[0].rung, RUNG_FAST_FORWARD);
        assert_eq!(lands[0].landed_ref, after);
        assert_eq!(lands[0].agent_turns, None);
        let batch = lands[0]
            .batch
            .clone()
            .expect("every Landed carries a batch");
        assert_eq!((batch.index, batch.size), (1, 1));
        assert!(parked(&store).is_empty());
    }

    #[test]
    fn clean_ff_out_of_tree_when_base_not_checked_out() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "feat: work");
        git_ok(&repo, &["checkout", "-q", "-b", "operator"]);
        let before = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        let after = rev(&repo, "main");
        assert_ne!(after, before);
        assert_eq!(
            git_ok(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "operator"
        );
        assert!(
            !repo.join("feature.txt").exists(),
            "operator checkout untouched"
        );
        let shas = range_shas(&repo, &format!("{before}..{after}"));
        assert_eq!(trailer_value(&repo, &shas[0], "Flywheel-Run"), "run-1");
        assert!(
            !branch_exists(&repo, "flywheel/01-phase/t1"),
            "-D deletes in the out-of-tree layout"
        );
        assert_eq!(landed(&store)[0].rung, RUNG_FAST_FORWARD);
    }

    #[test]
    fn on_done_preserve_keeps_the_landed_worktree() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger()).with_retention("preserve", "park");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(outcome.is_landed());
        assert!(repo.join("feature.txt").exists());
        assert!(wt.exists());
        assert!(branch_exists(&repo, "flywheel/01-phase/t1"));
    }

    #[test]
    fn standing_verify_failure_on_clean_ff_parks_with_the_check_output() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store))
            .with_verify_command("cat check_output.txt; exit 1");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        commit(
            &wt,
            "check_output.txt",
            "STANDING_CLEAN_FF_NONCE_5F3",
            "probe",
        );
        let before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &[]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. } if park_kind == PARK_KIND_STANDING_VERIFY)
        );
        assert_eq!(rev(&repo, "main"), before);
        assert!(!repo.join("feature.txt").exists());
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_STANDING_VERIFY);
        assert_eq!(parks[0].receipts.len(), 1);
        assert!(!parks[0].receipts[0].passed);
        assert_eq!(
            parks[0].receipts[0].grader_name.as_deref(),
            Some("cat check_output.txt; exit 1")
        );
        assert!(
            parks[0].receipts[0]
                .output_excerpt
                .contains("STANDING_CLEAN_FF_NONCE_5F3")
        );
        assert!(landed(&store).is_empty());
    }

    #[test]
    fn standing_verify_inspects_the_to_be_landed_tree_and_passes_land() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger()).with_verify_command("test ! -f broken");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "broken", "x", "work");
        let before = rev(&repo, "main");
        assert!(
            s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]))
                .is_parked()
        );
        assert_eq!(rev(&repo, "main"), before);

        let ok = submitter(&repo, ledger()).with_verify_command("true");
        let (tf2, wt2) = prepared(&ok, &repo, "01-phase", "t2", "true");
        commit(&wt2, "fine.txt", "x", "work");
        assert!(
            ok.submit(&submit_req(&tf2, "t2", &wt2, Status::Done, &["true"]))
                .is_landed()
        );
        assert!(!wt2.exists());
    }

    #[test]
    fn a_standing_verify_that_fails_once_lands_as_a_flake_and_one_that_fails_twice_parks() {
        let (dir, repo) = repo();
        let mark = dir.path().join("ran-once");
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store)).with_verify_command(format!(
            "test -f '{m}' || {{ touch '{m}'; echo 'test t::race ... FAILED'; exit 1; }}",
            m = mark.display()
        ));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        assert!(
            s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]))
                .is_landed()
        );
        let landed = landed(&store);
        let receipt = &landed[0].receipts[0];
        assert!(
            receipt.passed && receipt.flaky && receipt.reran,
            "{receipt:?}"
        );
        assert_eq!(receipt.failures, ["t::race"]);
        assert!(receipt.duration_ms.is_some(), "the landing's verify time");
        assert!(parked(&store).is_empty());

        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store))
            .with_verify_command("echo 'test t::real ... FAILED'; exit 1");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1b", "true");
        commit(&wt, "other.txt", "x", "work");
        let req = submit_req(&tf, "t1b", &wt, Status::Done, &["true"]);
        assert!(s.submit(&req).is_parked());
        let parks = parked(&store);
        let receipt = &parks[0].receipts[0];
        assert!(!receipt.passed && receipt.reran && !receipt.flaky);
        assert_eq!(receipt.failures, ["t::real"]);
        assert_eq!(parks[0].tree, s.tree_identity(&req).unwrap());
        assert!(parks[0].tree.contains(".."), "{}", parks[0].tree);
    }

    #[test]
    fn standing_verify_excerpt_is_bounded_to_a_tail() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s =
            submitter(&repo, Arc::clone(&store)).with_verify_command("cat big_output.txt; exit 1");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let big = format!(
            "{}TRUNCATION_TAIL_NONCE_7A9",
            "A".repeat(GATE_EXCERPT_MAX_BYTES + 1000)
        );
        commit(&wt, "big_output.txt", &big, "oversize probe");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        let parks = parked(&store);
        let excerpt = &parks[0].receipts[0].output_excerpt;
        assert!(excerpt.len() <= GATE_EXCERPT_MAX_BYTES);
        assert!(excerpt.ends_with("TRUNCATION_TAIL_NONCE_7A9"));
        assert!(excerpt.matches('A').count() < GATE_EXCERPT_MAX_BYTES + 1000);
    }

    #[test]
    fn unspawnable_verify_command_parks_and_never_raises() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger()).with_verify_command("this-command-does-not-exist --x");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        let before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. } if park_kind == PARK_KIND_STANDING_VERIFY)
        );
        assert_eq!(rev(&repo, "main"), before);
        assert!(wt.exists());
    }

    #[test]
    fn base_advanced_rebases_reverifies_and_lands_at_the_rebase_rung() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store)).with_verify_command("true");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "feat: work");
        commit(&repo, "other.txt", "y", "base moves on");
        let before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        let after = rev(&repo, "main");
        assert_ne!(after, before);
        assert_eq!(
            outcome,
            SubmitOutcome::landed(LANDING_STRATEGY_MERGE, after.clone())
        );
        assert!(repo.join("feature.txt").exists() && repo.join("other.txt").exists());
        assert!(!wt.exists());
        let shas = range_shas(&repo, &format!("{before}..{after}"));
        assert_eq!(shas.len(), 1);
        assert_eq!(trailer_value(&repo, &shas[0], "Flywheel-Task"), "t1");
        let lands = landed(&store);
        assert_eq!(lands[0].rung, RUNG_REBASE);
        assert_eq!(lands[0].landed_ref, after);
    }

    #[test]
    fn post_rebase_reverify_failure_parks_divergent_base_with_grader_output() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        commit(
            &wt,
            "reverify_output.txt",
            "REVERIFY_GRADER_NONCE_C42",
            "probe",
        );
        commit(&repo, "peer.txt", "advanced", "advance base with peer.txt");
        let base_advanced = rev(&repo, "main");
        let grader = "cat reverify_output.txt; test ! -f peer.txt";
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &[grader]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. } if park_kind == PARK_KIND_DIVERGENT_BASE)
        );
        assert_eq!(rev(&repo, "main"), base_advanced);
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_DIVERGENT_BASE);
        assert_eq!(parks[0].receipts.len(), 1);
        assert!(!parks[0].receipts[0].passed);
        assert_eq!(parks[0].receipts[0].grader_name.as_deref(), Some(grader));
        assert!(
            parks[0].receipts[0]
                .output_excerpt
                .contains("REVERIFY_GRADER_NONCE_C42")
        );
        assert!(landed(&store).is_empty());
    }

    #[test]
    fn post_rebase_standing_verify_failure_parks_standing_verify() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store))
            .with_verify_command("cat check_output.txt; exit 1");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        commit(
            &wt,
            "check_output.txt",
            "STANDING_REBASE_NONCE_A17",
            "probe",
        );
        commit(&repo, "peer.txt", "advanced", "advance base");
        let base_advanced = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(rev(&repo, "main"), base_advanced);
        assert!(!repo.join("feature.txt").exists());
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_STANDING_VERIFY);
        assert!(
            parks[0].receipts[0]
                .output_excerpt
                .contains("STANDING_REBASE_NONCE_A17")
        );
    }

    fn worktree_listed(repo: &Path, path: &Path) -> bool {
        git_ok(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|listed| Path::new(listed).ends_with(path.file_name().unwrap()))
    }

    #[test]
    fn reland_candidate_is_the_branch_rebased_onto_the_base_and_leaves_submit_its_rebase() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "test -f base.txt");
        commit(&wt, "feature.txt", "work\n", "task work");
        commit(&repo, "base.txt", "advanced\n", "base advances");
        let branch = s.branch("t1", "01-phase");
        let (head_before, base_before) = (rev(&repo, &branch), rev(&repo, "main"));
        let req = submit_req(&tf, "t1", &wt, Status::Done, &["test -f base.txt"]);

        let tree = s.landing_candidate(&req).unwrap();
        let scratch = tree.path().to_path_buf();
        assert!(scratch.join("feature.txt").is_file() && scratch.join("base.txt").is_file());
        assert!(is_ancestor(
            &repo,
            &base_before,
            &git_ok(&scratch, &["rev-parse", "HEAD"])
        ));
        assert_eq!(rev(&repo, &branch), head_before);
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(!wt.join("base.txt").exists());
        assert!(!is_ancestor(&repo, &base_before, &branch));
        assert!(worktree_listed(&repo, &scratch));
        drop(tree);
        assert!(!scratch.exists(), "the scratch tree is removed on drop");
        assert!(!worktree_listed(&repo, &scratch));

        let outcome = s.submit(&req);
        assert!(outcome.is_landed(), "{outcome:?}");
        assert_eq!(landed(&store)[0].rung, RUNG_REBASE);
    }

    #[test]
    fn reland_candidate_falls_back_to_the_merged_tree_when_the_rebase_conflicts() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let head = merge_bearing_branch(&wt);
        commit(&repo, "file.txt", "line1-main\n", "base advances");
        let req = submit_req(&tf, "t1", &wt, Status::Done, &["true"]);
        let tree = s.landing_candidate(&req).unwrap();
        assert_eq!(
            fs::read_to_string(tree.path().join("file.txt")).unwrap(),
            "line1-main\n"
        );
        let merged = git_ok(tree.path(), &["rev-parse", "HEAD"]);
        assert!(is_ancestor(&repo, &head, &merged) && is_ancestor(&repo, "main", &merged));
        assert_eq!(rev(&repo, &s.branch("t1", "01-phase")), head);
    }

    #[test]
    fn reland_candidate_refuses_a_missing_task_branch() {
        let (_dir, repo) = repo();
        let s = submitter(&repo, ledger());
        let tf = task_file(&repo, "01-phase", "ghost", "true");
        let req = submit_req(&tf, "ghost", &repo.join("nowhere"), Status::Done, &["true"]);
        let err = s.landing_candidate(&req).unwrap_err();
        assert!(
            err.contains("flywheel/01-phase/ghost does not exist"),
            "{err}"
        );
    }

    #[test]
    fn merge_fallback_lands_a_rebase_conflicting_branch() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let branch_head = merge_bearing_branch(&wt);
        commit(&repo, "file.txt", "line1-main\n", "base advances");
        let base_before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        let lands = landed(&store);
        assert_eq!(lands.len(), 1);
        assert_eq!(lands[0].strategy, LANDING_STRATEGY_MERGE);
        assert_eq!(lands[0].rung, RUNG_MERGE_FALLBACK);
        assert_ne!(rev(&repo, "main"), base_before);
        assert!(is_ancestor(&repo, &branch_head, "main"));
        assert_eq!(lands[0].landed_ref, rev(&repo, "main"));
        assert_eq!(
            outcome,
            SubmitOutcome::landed(LANDING_STRATEGY_MERGE, rev(&repo, "main"))
        );
        assert!(parked(&store).is_empty());
        assert!(!wt.exists());
    }

    #[test]
    fn merge_fallback_lands_when_base_not_checked_out() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let branch_head = merge_bearing_branch(&wt);
        commit(&repo, "file.txt", "line1-main\n", "base advances");
        git_ok(&repo, &["checkout", "-q", "-b", "operator"]);
        let base_before = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(landed(&store)[0].rung, RUNG_MERGE_FALLBACK);
        assert_ne!(rev(&repo, "main"), base_before);
        assert!(is_ancestor(&repo, &branch_head, "main"));
    }

    #[test]
    fn merge_fallback_grader_failure_on_merged_tree_parks_preserved() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let grader = "test ! -f poison.txt";
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", grader);
        let branch_head = merge_bearing_branch(&wt);
        fs::write(repo.join("file.txt"), "line1-main\n").unwrap();
        commit(&repo, "poison.txt", "boom\n", "base advances and poisons");
        let base_before = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &[grader]));
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(landed(&store).is_empty());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_DIVERGENT_BASE);
        assert!(LANDING_PARK_KINDS.contains(&parks[0].park_kind.as_str()));
        assert!(parks[0].receipts.iter().any(|r| !r.passed));
        assert!(branch_exists(&repo, "flywheel/01-phase/t1"));
        assert_eq!(
            rev(&repo, "flywheel/01-phase/t1"),
            branch_head,
            "reset off the merge commit"
        );
        assert!(wt.is_dir());
    }

    #[test]
    fn merge_fallback_standing_verify_failure_resets_and_parks() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store)).with_verify_command("test ! -f poison.txt");
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let branch_head = merge_bearing_branch(&wt);
        fs::write(repo.join("file.txt"), "line1-main\n").unwrap();
        commit(&repo, "poison.txt", "boom\n", "base advances and poisons");
        let base_before = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks[0].park_kind, PARK_KIND_STANDING_VERIFY);
        assert!(
            parks[0].detail.contains("against the merged tree"),
            "{}",
            parks[0].detail
        );
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
    }

    #[test]
    fn merge_fallback_held_out_gate_blocks_the_merged_tree() {
        let (_dir, repo) = repo();
        let store = ledger();
        let root = repo.parent().unwrap().join("held-out");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("t1.json"),
            r#"[{"type": "command", "run": "echo ORACLE_SAW_POISON; test ! -f poison.txt", "name": "oracle"}]"#,
        )
        .unwrap();
        let s = submitter(&repo, Arc::clone(&store))
            .with_held_out_source(Arc::new(FilesystemHeldOutGraderSource::new(&root)));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let branch_head = merge_bearing_branch(&wt);
        fs::write(repo.join("file.txt"), "line1-main\n").unwrap();
        commit(&repo, "poison.txt", "boom\n", "base advances and poisons");
        let base_before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. } if park_kind == PARK_KIND_HELD_OUT_GATE)
        );
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_HELD_OUT_GATE);
        assert_eq!(parks[0].receipts.len(), 1);
        assert_eq!(parks[0].receipts[0].grader_name.as_deref(), Some("oracle"));
        assert!(!parks[0].receipts[0].passed);
        assert!(
            parks[0].receipts[0]
                .output_excerpt
                .contains("ORACLE_SAW_POISON")
        );
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);

        fs::write(
            root.join("t2.json"),
            r#"[{"type": "command", "run": "test -f file.txt"}]"#,
        )
        .unwrap();
        let (tf2, wt2) = prepared(&s, &repo, "01-phase", "t2", "true");
        commit(&wt2, "file.txt", "line1-branch-2\n", "diverge file.txt");
        commit(&wt2, "file.txt", "line1-main\n", "revert file.txt");
        commit(&repo, "file.txt", "line1-main-2\n", "base advances again");
        let mut req = submit_req(&tf2, "t2", &wt2, Status::Done, &["true"]);
        req.task_id = "t2".into();
        assert!(s.submit(&req).is_landed());
    }

    #[test]
    fn merge_conflict_with_rung_disabled_parks_merge_conflict_cleanly() {
        let (_dir, repo) = repo();
        let store = ledger();
        let s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        let branch_head = commit(&wt, "file.txt", "line1-branch\n", "edit file.txt");
        commit(&repo, "file.txt", "line1-main\n", "base advances");
        let base_before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, .. } if park_kind == PARK_KIND_MERGE_CONFLICT)
        );
        assert!(landed(&store).is_empty());
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_MERGE_CONFLICT);
        assert_eq!(parks[0].agent_turns, None);
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert!(wt.is_dir());
        assert!(
            !git(&wt, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                .unwrap()
                .ok()
        );
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    fn resolving_driver(
        turns: u32,
        wall: f64,
        calls: Arc<Mutex<Vec<ConflictResolutionRequest>>>,
    ) -> ConflictResolver {
        Arc::new(move |request| {
            calls.lock().unwrap().push(request.clone());
            assert!(
                git(
                    &request.worktree,
                    &["rev-parse", "-q", "--verify", "MERGE_HEAD"]
                )
                .unwrap()
                .ok()
            );
            fs::write(request.worktree.join("file.txt"), "line1-resolved\n").unwrap();
            git_ok(&request.worktree, &["add", "-A"]);
            Ok(ConflictResolutionReport {
                turns,
                wall_seconds: wall,
            })
        })
    }

    fn drive_to_conflict(
        s: &GitWorktreeSubmitter,
        repo: &Path,
        run: &str,
    ) -> (PathBuf, PathBuf, String, String) {
        let (tf, wt) = prepared(s, repo, "01-phase", "t1", run);
        let branch_head = commit(&wt, "file.txt", "line1-branch\n", "edit file.txt");
        commit(repo, "file.txt", "line1-main\n", "base advances");
        let base_before = rev(repo, "main");
        (tf, wt, branch_head, base_before)
    }

    #[test]
    fn agent_resolution_lands_a_merge_conflicting_branch_with_usage() {
        let (_dir, repo) = repo();
        let store = ledger();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let s = submitter(&repo, Arc::clone(&store))
            .with_recovery_agent(30, 900.0, Some("claude-test".into()))
            .with_resolve_conflict(resolving_driver(4, 2.0, Arc::clone(&calls)));
        let (tf, wt, branch_head, base_before) = drive_to_conflict(&s, &repo, "true");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].worktree, wt);
        assert_eq!(calls[0].max_turns, 30);
        assert_eq!(calls[0].max_wall_seconds, 900.0);
        assert_eq!(calls[0].model.as_deref(), Some("claude-test"));
        assert!(calls[0].prompt.contains("`flywheel/01-phase/t1`"));
        let lands = landed(&store);
        assert_eq!(lands.len(), 1);
        assert_eq!(lands[0].rung, RUNG_AGENT_RESOLVED);
        assert_eq!(lands[0].agent_turns, Some(4));
        assert_eq!(lands[0].agent_wall_seconds, Some(2.0));
        assert_ne!(rev(&repo, "main"), base_before);
        assert!(is_ancestor(&repo, &branch_head, "main"));
        assert_eq!(lands[0].landed_ref, rev(&repo, "main"));
        assert!(outcome.is_landed());
        assert!(parked(&store).is_empty());
        assert_eq!(
            fs::read_to_string(repo.join("file.txt")).unwrap(),
            "line1-resolved\n"
        );
    }

    #[test]
    fn zero_turns_disables_the_rung_and_no_session_runs() {
        let (_dir, repo) = repo();
        let store = ledger();
        let never: ConflictResolver =
            Arc::new(|_| panic!("resolver must not run when the rung is disabled"));
        let s = submitter(&repo, Arc::clone(&store))
            .with_recovery_agent(0, 900.0, None)
            .with_resolve_conflict(never);
        let (tf, wt, branch_head, base_before) = drive_to_conflict(&s, &repo, "true");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(landed(&store).is_empty());
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_MERGE_CONFLICT);
        assert_eq!(parks[0].agent_turns, None);
        assert_eq!(parks[0].agent_wall_seconds, None);
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    #[test]
    fn armed_rung_without_a_wired_resolver_parks_merge_conflict() {
        let (_dir, repo) = repo();
        let store = ledger();
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let mut s = submitter(&repo, Arc::clone(&store)).with_recovery_agent(5, 10.0, None);
        s.log = Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned()));
        let (tf, wt, _head, base_before) = drive_to_conflict(&s, &repo, "true");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert_eq!(rev(&repo, "main"), base_before);
        assert_eq!(parked(&store)[0].park_kind, PARK_KIND_MERGE_CONFLICT);
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("no conflict resolver is wired"))
        );
    }

    #[test]
    fn bound_exhaustion_parks_preserved_with_usage() {
        let (_dir, repo) = repo();
        let store = ledger();
        let giveup: ConflictResolver = Arc::new(|_| {
            Ok(ConflictResolutionReport {
                turns: 30,
                wall_seconds: 900.0,
            })
        });
        let s = submitter(&repo, Arc::clone(&store))
            .with_recovery_agent(30, 900.0, None)
            .with_resolve_conflict(giveup);
        let (tf, wt, branch_head, base_before) = drive_to_conflict(&s, &repo, "true");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(landed(&store).is_empty());
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_MERGE_CONFLICT);
        assert_eq!(parks[0].agent_turns, Some(30));
        assert_eq!(parks[0].agent_wall_seconds, Some(900.0));
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert!(wt.is_dir());
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    #[test]
    fn resolution_that_edits_a_protected_path_parks_and_nothing_lands() {
        let (_dir, repo) = repo();
        let store = ledger();
        let tampering: ConflictResolver = Arc::new(|request| {
            fs::write(request.worktree.join("file.txt"), "line1-resolved\n").unwrap();
            fs::write(request.worktree.join("conftest.py"), "tampered\n").unwrap();
            git_ok(&request.worktree, &["add", "-A"]);
            Ok(ConflictResolutionReport {
                turns: 3,
                wall_seconds: 1.5,
            })
        });
        let s = submitter(&repo, Arc::clone(&store))
            .with_protected_paths(["conftest.py"])
            .with_recovery_agent(30, 900.0, None)
            .with_resolve_conflict(tampering);
        let (tf, wt, branch_head, base_before) = drive_to_conflict(&s, &repo, "true");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, detail }
            if park_kind == PARK_KIND_PROTECTED_PATHS
                && detail.contains("conftest.py")
                && detail.contains("was resolved by a bounded agent session"))
        );
        assert!(landed(&store).is_empty());
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(!repo.join("conftest.py").exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_PROTECTED_PATHS);
        assert_eq!(parks[0].agent_turns, Some(3));
        assert_eq!(parks[0].agent_wall_seconds, Some(1.5));
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert!(wt.is_dir());
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    #[test]
    fn resolved_tree_failing_reverify_parks_with_receipts_and_usage() {
        let (_dir, repo) = repo();
        let store = ledger();
        let grader = "test ! -f poison.txt";
        let s = submitter(&repo, Arc::clone(&store))
            .with_recovery_agent(30, 900.0, None)
            .with_resolve_conflict(resolving_driver(5, 3.0, Arc::new(Mutex::new(Vec::new()))));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", grader);
        let branch_head = commit(&wt, "file.txt", "line1-branch\n", "edit file.txt");
        fs::write(repo.join("file.txt"), "line1-main\n").unwrap();
        commit(&repo, "poison.txt", "boom\n", "base advances and poisons");
        let base_before = rev(&repo, "main");
        s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &[grader]));
        assert_eq!(rev(&repo, "main"), base_before);
        assert!(landed(&store).is_empty());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_DIVERGENT_BASE);
        assert!(
            parks[0]
                .detail
                .contains("was resolved by a bounded agent session")
        );
        assert!(parks[0].receipts.iter().any(|r| !r.passed));
        assert_eq!(parks[0].agent_turns, Some(5));
        assert_eq!(parks[0].agent_wall_seconds, Some(3.0));
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert!(wt.is_dir());
    }

    #[test]
    fn session_crash_parks_and_submit_does_not_fail() {
        let (_dir, repo) = repo();
        let store = ledger();
        let crashing: ConflictResolver =
            Arc::new(|_| Err(ConflictResolutionError("agent session crashed".into())));
        let s = submitter(&repo, Arc::clone(&store))
            .with_recovery_agent(30, 900.0, None)
            .with_resolve_conflict(crashing);
        let (tf, wt, branch_head, base_before) = drive_to_conflict(&s, &repo, "true");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, detail }
            if park_kind == PARK_KIND_MERGE_CONFLICT && detail.contains("agent session crashed"))
        );
        assert!(landed(&store).is_empty());
        assert_eq!(rev(&repo, "main"), base_before);
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].agent_turns, Some(0));
        assert!(parks[0].agent_wall_seconds.is_some());
        assert_eq!(rev(&repo, "flywheel/01-phase/t1"), branch_head);
        assert!(
            !git(&wt, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                .unwrap()
                .ok()
        );
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]), "");
    }

    #[test]
    fn unexpected_failure_is_contained_as_a_submit_error_park() {
        let (_dir, repo) = repo();
        let store = ledger();
        let mut s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        let blocker = repo.join(".flywheel").join("blocker");
        fs::write(&blocker, "file").unwrap();
        s.lock_path = blocker.join(".merge.lock");
        let before = rev(&repo, "main");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(
            matches!(&outcome, SubmitOutcome::Parked { park_kind, detail }
            if park_kind == PARK_KIND_SUBMIT_ERROR && detail.contains("MergeLockError"))
        );
        assert_eq!(rev(&repo, "main"), before);
        assert!(wt.exists());
        let parks = parked(&store);
        assert_eq!(parks.len(), 1);
        assert_eq!(parks[0].park_kind, PARK_KIND_SUBMIT_ERROR);
    }

    struct DecliningGuard(AtomicUsize);

    impl LedgerWriteGuard for DecliningGuard {
        fn guard(
            &self,
            _repo_root: &Path,
            _run_id: &str,
            _append: &mut dyn FnMut() -> Result<(), StoreError>,
        ) -> Result<(), LedgerWriteError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(LedgerWriteError::Declined("disk below threshold".into()))
        }
    }

    #[test]
    fn ledger_guard_can_decline_the_witness_without_changing_the_outcome() {
        let (_dir, repo) = repo();
        let store = ledger();
        let guard = Arc::new(DecliningGuard(AtomicUsize::new(0)));
        let s = submitter(&repo, Arc::clone(&store)).with_ledger_guard(guard.clone());
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        let outcome = s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]));
        assert!(outcome.is_landed());
        assert_eq!(guard.0.load(Ordering::SeqCst), 1);
        assert!(
            landed(&store).is_empty(),
            "the declined append was never attempted"
        );
    }

    #[test]
    fn missing_store_or_lifecycle_degrades_to_log_only() {
        let (_dir, repo) = repo();
        let store = Arc::new(InMemoryStore::new());
        let mut s = submitter(&repo, Arc::clone(&store));
        let (tf, wt) = prepared(&s, &repo, "01-phase", "t1", "true");
        commit(&wt, "feature.txt", "x", "work");
        fs::write(wt.join("stray"), "x").unwrap();
        assert!(
            s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]))
                .is_parked()
        );
        assert!(store.list_domain_events("run-1").unwrap().is_empty());
        s.store = None;
        assert!(
            s.submit(&submit_req(&tf, "t1", &wt, Status::Done, &["true"]))
                .is_parked()
        );
        assert!(wt.exists());
    }

    #[test]
    fn reverify_recorder_lists_by_run_and_attempt() {
        let recorder = ReverifyRecorder::new();
        let mut record = GraderResultRecord {
            run_id: "run-1".into(),
            attempt_number: 0,
            ordinal: 0,
            grader_type: flywheel_core::task::GraderType::Command,
            grader_spec: JsonObject::new(),
            passed: true,
            duration_ms: 1,
            payload: JsonObject::new(),
            ts: Utc::now(),
            grader_name: None,
            id: None,
        };
        let stored = recorder.append_grader_result(&record).unwrap();
        assert_eq!(stored.id, Some(1));
        record.attempt_number = 1;
        recorder.append_grader_result(&record).unwrap();
        assert_eq!(recorder.list_grader_results("run-1", 0).unwrap().len(), 1);
        assert_eq!(recorder.list_grader_results("run-1", 1).unwrap().len(), 1);
        assert_eq!(recorder.list_grader_results("other", 0).unwrap().len(), 0);
        assert_eq!(recorder.records().len(), 2);
    }

    mod landing_batch;
    mod landing_invariants;
    mod landing_queue;
}
