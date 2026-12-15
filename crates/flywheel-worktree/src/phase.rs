use crate::submitter::{Logger, git, merge_lock_unless, merge_lock_wait};
use chrono::{DateTime, Utc};
use flywheel_core::events::{DomainEventKind, DomainEventPayload, LANDING_STRAND_KINDS};
use flywheel_core::lifecycle::Status;
use flywheel_core::loaders::{TaskLoadError, load_task_file};
use flywheel_core::loop_path_marker::{LoopPathSignal, detect_loop_path_signals};
use flywheel_core::store::{DomainEventStore, LifecycleFilter, LifecycleStore, StoreError};
use flywheel_core::task::Task;
use flywheel_orchestrator::claims::{
    ClaimStore, ClaimStoreError, RESOLUTION_ATTRIBUTION_OPERATOR, RESOLUTION_ATTRIBUTION_PROBE,
    STOP_INDETERMINATE_LANDING, STOP_RESOLVED,
};
use flywheel_orchestrator::policy::WorkPolicy;
use flywheel_orchestrator::sources::{WorkSourceError, iter_active_phase_dirs, phase_task_files};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const IN_LOOP_VERIFICATION_TAG: &str = "in-loop-verification";

pub const LOOP_BASE_FILENAME: &str = ".loop-base";

pub const LOOP_BASE_REF_PREFIX: &str = "refs/flywheel/loop-base/";

pub const LOOP_PATH_OPTOUT_FILENAME: &str = "loop-path-exempt.md";

const LOOP_PATH_OPTOUT_REQUIRED_KEYS: [&str; 3] = ["phase", "author", "reason"];

fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn loop_base_ref(phase_dir: &Path) -> String {
    format!("{LOOP_BASE_REF_PREFIX}{}", dir_name(phase_dir))
}

fn git_capture(repo_root: &Path, args: &[&str]) -> (bool, String) {
    match git(repo_root, args) {
        Ok(out) => (out.ok(), out.stdout),
        Err(_) => (false, String::new()),
    }
}

pub fn read_phase_base(phase_dir: &Path, repo_root: Option<&Path>) -> Option<String> {
    let base_file = phase_dir.join(LOOP_BASE_FILENAME);
    if base_file.is_file() {
        let sha = fs::read_to_string(&base_file)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if !sha.is_empty() {
            return Some(sha);
        }
    }
    let repo_root = repo_root?;
    let (ok, out) = git_capture(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &loop_base_ref(phase_dir),
        ],
    );
    if !ok {
        return None;
    }
    let sha = out.trim();
    (!sha.is_empty()).then(|| sha.to_owned())
}

pub fn write_phase_base_if_missing(repo_root: &Path, phase_dir: &Path) -> bool {
    if !phase_dir.is_dir() {
        return false;
    }
    if read_phase_base(phase_dir, Some(repo_root)).is_some() {
        return false;
    }
    let (ok, out) = git_capture(repo_root, &["rev-parse", "HEAD"]);
    if !ok {
        return false;
    }
    let sha = out.trim();
    if sha.is_empty() {
        return false;
    }
    git_capture(repo_root, &["update-ref", &loop_base_ref(phase_dir), sha]).0
}

fn materialize_loop_base(repo_root: &Path, phase_name: &str, dest: &Path) {
    if dest.join(LOOP_BASE_FILENAME).is_file() {
        return;
    }
    let reference = format!("{LOOP_BASE_REF_PREFIX}{phase_name}");
    let (ok, out) = git_capture(repo_root, &["rev-parse", "--verify", "--quiet", &reference]);
    if !ok {
        return;
    }
    let sha = out.trim();
    if !sha.is_empty() && fs::write(dest.join(LOOP_BASE_FILENAME), format!("{sha}\n")).is_err() {
        return;
    }
    git_capture(repo_root, &["update-ref", "-d", &reference]);
}

pub fn phase_diff_vs_base(repo_root: &Path, phase_dir: &Path) -> String {
    let Some(base) = read_phase_base(phase_dir, Some(repo_root)) else {
        return String::new();
    };
    let (ok, out) = git_capture(repo_root, &["diff", &base, "HEAD"]);
    if ok { out } else { String::new() }
}

pub fn record_phase_bases(
    repo_root: &Path,
    tasks_dir: &Path,
    lock_path: &Path,
    log: &Logger,
) -> Result<usize, ArchiveError> {
    record_phase_bases_unless(repo_root, tasks_dir, lock_path, log, &|| false)?.ok_or_else(|| {
        ArchiveError::Io {
            path: lock_path.to_path_buf(),
            source: std::io::Error::other("the merge lock wait stopped without a stop request"),
        }
    })
}

pub fn record_phase_bases_unless(
    repo_root: &Path,
    tasks_dir: &Path,
    lock_path: &Path,
    log: &Logger,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<usize>, ArchiveError> {
    if !tasks_dir.join("active").is_dir() {
        return Ok(Some(0));
    }
    let lock = merge_lock_unless(lock_path, merge_lock_wait(), stopped).map_err(|source| {
        ArchiveError::Io {
            path: lock_path.to_path_buf(),
            source,
        }
    })?;
    let Some(_lock) = lock else {
        return Ok(None);
    };
    let mut recorded = 0;
    for phase_dir in iter_active_phase_dirs(tasks_dir)? {
        if write_phase_base_if_missing(repo_root, &phase_dir) {
            recorded += 1;
        }
    }
    if recorded > 0 {
        log(&format!("Recorded base sha for {recorded} phase(s)"));
    }
    Ok(Some(recorded))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LoopPathOptOutError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopPathOptOut {
    pub phase: String,
    pub author: String,
    pub reason: String,
}

pub fn load_loop_path_optout(
    phase_dir: &Path,
) -> Result<Option<LoopPathOptOut>, LoopPathOptOutError> {
    let artifact = phase_dir.join(LOOP_PATH_OPTOUT_FILENAME);
    if !artifact.is_file() {
        return Ok(None);
    }
    let source = artifact.display().to_string();
    let text = fs::read_to_string(&artifact)
        .map_err(|err| LoopPathOptOutError(format!("{source}: cannot read opt-out: {err}")))?;
    let fields = parse_optout_frontmatter(&text, &source)?;
    let missing: Vec<&str> = LOOP_PATH_OPTOUT_REQUIRED_KEYS
        .iter()
        .copied()
        .filter(|key| fields.get(*key).is_none_or(String::is_empty))
        .collect();
    if !missing.is_empty() {
        return Err(LoopPathOptOutError(format!(
            "{source}: opt-out front-matter is missing required key(s): {}",
            missing.join(", ")
        )));
    }
    Ok(Some(LoopPathOptOut {
        phase: fields["phase"].clone(),
        author: fields["author"].clone(),
        reason: fields["reason"].clone(),
    }))
}

fn parse_optout_frontmatter(
    text: &str,
    source: &str,
) -> Result<BTreeMap<String, String>, LoopPathOptOutError> {
    let mut lines = text.lines();
    if lines.next().is_none_or(|first| first.trim() != "---") {
        return Err(LoopPathOptOutError(format!(
            "{source}: opt-out must start with a '---' front-matter delimiter"
        )));
    }
    let mut fields = BTreeMap::new();
    let mut closed = false;
    for raw in lines {
        if raw.trim() == "---" {
            closed = true;
            break;
        }
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let Some((key, value)) = raw.split_once(':') else {
            return Err(LoopPathOptOutError(format!(
                "{source}: malformed front-matter line (expected 'key: value'): {raw:?}"
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(LoopPathOptOutError(format!(
                "{source}: malformed front-matter line (empty key): {raw:?}"
            )));
        }
        fields.insert(key.to_owned(), value.trim().to_owned());
    }
    if !closed {
        return Err(LoopPathOptOutError(format!(
            "{source}: opt-out front-matter is not closed by a matching '---' line"
        )));
    }
    Ok(fields)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandingState {
    Landed,
    NotLanded,
    Indeterminate,
}

pub trait ArchiveStore: LifecycleStore + DomainEventStore {}

impl<T: LifecycleStore + DomainEventStore + ?Sized> ArchiveStore for T {}

#[derive(Clone, Copy, Default)]
pub struct ArchiveOptions<'a> {
    pub repo_root: Option<&'a Path>,
    pub log: Option<&'a Logger>,
    pub phase_verify: Option<&'a str>,
    pub landing_base: Option<&'a str>,
    pub claims: Option<&'a dyn ClaimStore>,
    pub now: Option<&'a (dyn Fn() -> DateTime<Utc> + 'a)>,
}

impl std::fmt::Debug for ArchiveOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveOptions")
            .field("repo_root", &self.repo_root)
            .field("phase_verify", &self.phase_verify)
            .field("landing_base", &self.landing_base)
            .field("claims", &self.claims.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Source(#[from] WorkSourceError),
    #[error(transparent)]
    TaskLoad(#[from] TaskLoadError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Claims(#[from] ClaimStoreError),
}

pub fn archive_completed_phases(
    tasks_dir: &Path,
    store: &dyn ArchiveStore,
    options: &ArchiveOptions<'_>,
) -> Result<Vec<PathBuf>, ArchiveError> {
    let mut moved = Vec::new();
    let archive_root = tasks_dir.join("archive");
    fs::create_dir_all(&archive_root).map_err(|source| ArchiveError::Io {
        path: archive_root.clone(),
        source,
    })?;
    let clock = || options.now.map_or_else(Utc::now, |now| now());
    let log = |message: String| {
        if let Some(log) = options.log {
            log(&message);
        }
    };

    for phase_dir in iter_active_phase_dirs(tasks_dir)? {
        let task_files = phase_task_files(&phase_dir)?;
        if task_files.is_empty() {
            continue;
        }
        let mut loaded_tasks = Vec::with_capacity(task_files.len());
        for path in &task_files {
            loaded_tasks.push(load_task_file(path)?);
        }
        let done = done_task_ids(store, &loaded_tasks)?;
        if !loaded_tasks.iter().all(|task| done.contains(&task.id)) {
            continue;
        }
        let phase_name = dir_name(&phase_dir);

        let mut landing_states: BTreeMap<String, LandingState> = BTreeMap::new();
        if let (Some(repo_root), Some(landing_base)) = (options.repo_root, options.landing_base) {
            let mut blocking = false;
            for task in &loaded_tasks {
                if let Some(claims) = options.claims
                    && has_operator_resolution(claims, store, &task.id)?
                {
                    continue;
                }
                let state =
                    probe_task_landing(store, repo_root, &phase_dir, &task.id, landing_base)?;
                landing_states.insert(task.id.clone(), state);
                if state == LandingState::Landed {
                    continue;
                }
                blocking = true;
                log(format_landing_refusal(&phase_name, &task.id, state));
                if state == LandingState::Indeterminate
                    && let Some(claims) = options.claims
                {
                    record_indeterminate_landing(claims, &task.id, &phase_name, clock())?;
                }
            }
            if blocking {
                continue;
            }
        }

        if let Some(repo_root) = options.repo_root {
            let signals = detect_loop_path_signals(&phase_diff_vs_base(repo_root, &phase_dir));
            if !signals.is_empty() && !loop_path_gate_satisfied(&phase_dir, &loaded_tasks, store)? {
                log(format_gate_refusal(&phase_name, &signals));
                continue;
            }
        }

        if let (Some(repo_root), Some(command)) = (options.repo_root, options.phase_verify) {
            let (code, tail) = run_phase_verify(command, repo_root);
            if code != Some(0) {
                log(format_phase_verify_refusal(
                    &phase_name,
                    command,
                    code,
                    &tail,
                ));
                continue;
            }
        }

        let dest =
            match archive_destination(&archive_root, &phase_name, &task_files, &loaded_tasks)? {
                Ok(dest) => dest,
                Err(refusal) => {
                    log(refusal);
                    continue;
                }
            };
        fs::rename(&phase_dir, &dest).map_err(|source| ArchiveError::Io {
            path: phase_dir.clone(),
            source,
        })?;
        if let Some(repo_root) = options.repo_root {
            materialize_loop_base(repo_root, &phase_name, &dest);
            commit_archive_move(repo_root, &phase_dir, &dest, &log);
        }
        if let Some(claims) = options.claims {
            resolve_surfaced_stops(
                claims,
                &loaded_tasks,
                &phase_name,
                &landing_states,
                options.landing_base,
                &clock,
            )?;
        }
        moved.push(dest);
    }
    Ok(moved)
}

fn archived_task_ids(dir: &Path) -> Result<BTreeSet<String>, ArchiveError> {
    let mut ids = BTreeSet::new();
    for path in phase_task_files(dir)? {
        if let Some(stem) = path.file_stem() {
            ids.insert(stem.to_string_lossy().into_owned());
        }
        if let Some(id) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|data| data.get("id").and_then(|id| id.as_str().map(str::to_owned)))
        {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn archive_destination(
    archive_root: &Path,
    phase_name: &str,
    task_files: &[PathBuf],
    tasks: &[Task],
) -> Result<Result<PathBuf, String>, ArchiveError> {
    let base = archive_root.join(phase_name);
    if !base.exists() {
        return Ok(Ok(base));
    }
    let resurrected = |dest: &Path| {
        format!(
            "Refusing to archive phase {phase_name}: {} already exists; resolve the duplicate \
             by hand (an earlier archive whose active/ deletion was never committed \
             resurrects on the next checkout)",
            dest.display()
        )
    };
    let active_ids: BTreeSet<String> = tasks
        .iter()
        .map(|task| task.id.clone())
        .chain(task_files.iter().filter_map(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        }))
        .collect();
    let mut generations = vec![base.clone()];
    let prefix = format!("{phase_name}-");
    for entry in fs::read_dir(archive_root).map_err(|source| ArchiveError::Io {
        path: archive_root.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| ArchiveError::Io {
            path: archive_root.to_path_buf(),
            source,
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_generation = name
            .strip_prefix(&prefix)
            .is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n >= 2) && !n.starts_with('0'));
        if is_generation && entry.path().is_dir() {
            generations.push(entry.path());
        }
    }
    for generation in &generations {
        let archived = archived_task_ids(generation)?;
        if generation == &base && archived.is_empty() {
            return Ok(Err(resurrected(&base)));
        }
        if let Some(shared) = active_ids.intersection(&archived).next() {
            return Ok(Err(format!(
                "Refusing to archive phase {phase_name}: task {shared} is already archived under \
                 {}; resolve the duplicate by hand (an earlier archive whose active/ deletion \
                 was never committed resurrects on the next checkout)",
                generation.display()
            )));
        }
    }
    let mut n: u32 = 2;
    loop {
        let dest = archive_root.join(format!("{phase_name}-{n}"));
        if !dest.exists() {
            return Ok(Ok(dest));
        }
        n += 1;
    }
}

pub fn archive_phases(
    tasks_dir: &Path,
    store: &dyn ArchiveStore,
    claims: Option<&dyn ClaimStore>,
    log: &Logger,
    sweep: &ArchiveSweep<'_>,
) -> Result<Vec<PathBuf>, ArchiveError> {
    let options = ArchiveOptions {
        repo_root: sweep.repo_root,
        log: Some(log),
        phase_verify: sweep.policy.and_then(|p| p.phase_verify.as_deref()),
        landing_base: sweep.landing_base,
        claims,
        now: None,
    };
    let moved = archive_completed_phases(tasks_dir, store, &options)?;
    for dest in &moved {
        log(&format!("Archived phase: {}", dest.display()));
    }
    Ok(moved)
}

#[derive(Clone, Copy, Default)]
pub struct ArchiveSweep<'a> {
    pub repo_root: Option<&'a Path>,
    pub landing_base: Option<&'a str>,
    pub policy: Option<&'a WorkPolicy>,
}

impl std::fmt::Debug for ArchiveSweep<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSweep")
            .field("repo_root", &self.repo_root)
            .field("landing_base", &self.landing_base)
            .field("policy", &self.policy.is_some())
            .finish()
    }
}

fn has_done_lifecycle(store: &dyn ArchiveStore, task_id: &str) -> Result<bool, StoreError> {
    let filter = LifecycleFilter::default()
        .with_statuses([Status::Done])
        .with_task_id(task_id);
    Ok(!store.list_lifecycles(&filter)?.is_empty())
}

fn done_task_ids(store: &dyn ArchiveStore, tasks: &[Task]) -> Result<HashSet<String>, StoreError> {
    let filter = LifecycleFilter::default()
        .with_statuses([Status::Done])
        .with_task_ids(tasks.iter().map(|task| task.id.as_str()));
    Ok(store
        .list_lifecycles(&filter)?
        .into_iter()
        .map(|lc| lc.task_id)
        .collect())
}

fn latest_run_id(store: &dyn ArchiveStore, task_id: &str) -> Result<Option<String>, StoreError> {
    let filter = LifecycleFilter::default().with_task_id(task_id);
    Ok(store
        .list_lifecycles(&filter)?
        .into_iter()
        .next()
        .map(|lc| lc.run_id))
}

fn run_has_landed_receipt(store: &dyn ArchiveStore, run_id: &str) -> Result<bool, StoreError> {
    Ok(store
        .list_domain_events(run_id)?
        .iter()
        .any(|event| matches!(event.payload, DomainEventPayload::Landed(_))))
}

fn resolve_ref(repo_root: &Path, branch: &str) -> Option<String> {
    let (ok, out) = git_capture(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    );
    if !ok {
        return None;
    }
    let sha = out.trim();
    (!sha.is_empty()).then(|| sha.to_owned())
}

fn is_ancestor(repo_root: &Path, ancestor: &str, rev: &str) -> bool {
    git_capture(repo_root, &["merge-base", "--is-ancestor", ancestor, rev]).0
}

fn all_patches_absorbed(repo_root: &Path, head: &str, landing_base: &str) -> bool {
    let (ok, out) = git_capture(repo_root, &["cherry", landing_base, head]);
    if !ok {
        return false;
    }
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    !lines.is_empty() && lines.iter().all(|line| line.starts_with('-'))
}

fn probe_task_landing(
    store: &dyn ArchiveStore,
    repo_root: &Path,
    phase_dir: &Path,
    task_id: &str,
    landing_base: &str,
) -> Result<LandingState, StoreError> {
    if let Some(run_id) = latest_run_id(store, task_id)?
        && run_has_landed_receipt(store, &run_id)?
    {
        return Ok(LandingState::Landed);
    }
    let branch = format!("flywheel/{}/{task_id}", dir_name(phase_dir));
    let Some(head) = resolve_ref(repo_root, &branch) else {
        return Ok(LandingState::Indeterminate);
    };
    if is_ancestor(repo_root, &head, landing_base)
        || all_patches_absorbed(repo_root, &head, landing_base)
    {
        return Ok(LandingState::Landed);
    }
    Ok(LandingState::NotLanded)
}

fn format_landing_refusal(phase_name: &str, task_id: &str, state: LandingState) -> String {
    let cause = if state == LandingState::Indeterminate {
        "its landing state cannot be determined (no landing receipt and neither its branch nor \
         a recorded head resolves for the ancestry probe)"
    } else {
        "its recorded work is not landed (no landing receipt and its branch head is not an \
         ancestor of the landing base)"
    };
    format!("Refusing to archive phase {phase_name}: task {task_id} is not landed -- {cause}")
}

fn record_indeterminate_landing(
    claims: &dyn ClaimStore,
    task_id: &str,
    phase_name: &str,
    now: DateTime<Utc>,
) -> Result<(), ClaimStoreError> {
    let events = claims.list_subject_stop_events(task_id)?;
    if events
        .last()
        .is_some_and(|latest| latest.kind == STOP_INDETERMINATE_LANDING)
    {
        return Ok(());
    }
    claims.record_stop_event(
        STOP_INDETERMINATE_LANDING,
        task_id,
        &format!(
            "phase {phase_name:?} cannot archive: task {task_id:?} has no landing receipt and \
             neither its branch nor a recorded head resolves for the ancestry probe"
        ),
        now,
        "",
    )
}

fn has_operator_resolution(
    claims: &dyn ClaimStore,
    store: &dyn ArchiveStore,
    task_id: &str,
) -> Result<bool, ArchiveError> {
    let events = claims.list_subject_stop_events(task_id)?;
    let Some(latest) = events.last() else {
        return Ok(false);
    };
    if latest.kind != STOP_RESOLVED || latest.attribution != RESOLUTION_ATTRIBUTION_OPERATOR {
        return Ok(false);
    }
    let filter = LifecycleFilter::default()
        .with_task_id(task_id)
        .with_statuses([Status::Done]);
    let Some(latest_done) = store.list_lifecycles(&filter)?.into_iter().next() else {
        return Ok(true);
    };
    let newer_strand = store
        .latest_domain_event_of_kind(&latest_done.run_id, DomainEventKind::LandingParked)?
        .is_some_and(|event| match &event.payload {
            DomainEventPayload::LandingParked(parked) => {
                LANDING_STRAND_KINDS.contains(&parked.park_kind.as_str())
                    && event.ts > latest.occurred_at
            }
            _ => false,
        });
    Ok(!newer_strand)
}

fn resolve_surfaced_stops(
    claims: &dyn ClaimStore,
    tasks: &[Task],
    phase_name: &str,
    landing_states: &BTreeMap<String, LandingState>,
    landing_base: Option<&str>,
    clock: &dyn Fn() -> DateTime<Utc>,
) -> Result<(), ClaimStoreError> {
    for task in tasks {
        let events = claims.list_subject_stop_events(&task.id)?;
        let Some(latest) = events.last() else {
            continue;
        };
        if latest.kind == STOP_RESOLVED {
            continue;
        }
        let latest_kind = latest.kind.as_str();
        if LANDING_STRAND_KINDS.contains(&latest_kind) || latest_kind == STOP_INDETERMINATE_LANDING
        {
            if landing_states.get(&task.id) == Some(&LandingState::Landed) {
                claims.record_stop_event(
                    STOP_RESOLVED,
                    &task.id,
                    &format!(
                        "phase {phase_name:?} archived after the landing probe confirmed this \
                         task's work reachable from landing base {:?}; supersedes the surfaced \
                         landing strand ({latest_kind:?})",
                        landing_base.unwrap_or_default()
                    ),
                    clock(),
                    RESOLUTION_ATTRIBUTION_PROBE,
                )?;
            }
            continue;
        }
        claims.record_stop_event(
            STOP_RESOLVED,
            &task.id,
            &format!(
                "phase {phase_name:?} archived with every task done and its exit gates passed; \
                 supersedes the surfaced stop ({latest_kind:?})"
            ),
            clock(),
            "",
        )?;
    }
    Ok(())
}

fn loop_path_gate_satisfied(
    phase_dir: &Path,
    tasks: &[Task],
    store: &dyn ArchiveStore,
) -> Result<bool, StoreError> {
    if let Ok(Some(_)) = load_loop_path_optout(phase_dir) {
        return Ok(true);
    }
    for task in tasks {
        if task.tags.iter().any(|t| t == IN_LOOP_VERIFICATION_TAG)
            && has_done_lifecycle(store, &task.id)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn format_gate_refusal(phase_name: &str, signals: &BTreeSet<LoopPathSignal>) -> String {
    let names = signals
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Refusing to archive phase {phase_name}: loop-path signal(s) [{names}] detected and \
         neither a DONE {IN_LOOP_VERIFICATION_TAG} task nor a {LOOP_PATH_OPTOUT_FILENAME} opt-out \
         is present"
    )
}

fn run_phase_verify(command: &str, repo_root: &Path) -> (Option<i32>, String) {
    match Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let text = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            let trimmed = text.trim();
            let count = trimmed.chars().count();
            let tail: String = trimmed.chars().skip(count.saturating_sub(2000)).collect();
            (output.status.code(), tail)
        }
        Err(err) => (None, format!("cannot spawn {command:?}: {err}")),
    }
}

fn format_phase_verify_refusal(
    phase_name: &str,
    command: &str,
    code: Option<i32>,
    tail: &str,
) -> String {
    let exit = code.map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let mut message = format!(
        "Refusing to archive phase {phase_name}: phase-verify command {command:?} failed against \
         the merged base (exit {exit})"
    );
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(tail);
    }
    message
}

fn commit_archive_move(repo_root: &Path, active_dir: &Path, dest: &Path, log: &dyn Fn(String)) {
    let active = active_dir.to_string_lossy().into_owned();
    let archived = dest.to_string_lossy().into_owned();
    let (ok, tracked) = git_capture(repo_root, &["ls-files", "--", &active]);
    if !ok || tracked.trim().is_empty() {
        return;
    }
    let name = dir_name(dest);
    let (mut ok, mut out) = git_capture(repo_root, &["add", "-A", "--", &active, &archived]);
    if ok {
        (ok, out) = git_capture(
            repo_root,
            &[
                "commit",
                "-m",
                &format!("chore: archive completed phase {name}"),
                "--",
                &active,
                &archived,
            ],
        );
    }
    if !ok {
        let last = out.trim().lines().last().unwrap_or("git failed").to_owned();
        log(format!(
            "archival move of {name} left uncommitted ({last}); commit {active} and {archived} \
             by hand to keep the queue's git truth in step"
        ));
        return;
    }
    log(format!("Committed archival of phase {name}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submitter::merge_lock;
    use crate::submitter::test_support::{
        commit, git_ok, init_repo, is_ancestor as git_is_ancestor, rev,
    };
    use flywheel_core::events::{
        DomainEvent, LANDING_STRATEGY_MERGE, Landed, PARK_KIND_DIVERGENT_BASE,
    };
    use flywheel_core::lifecycle::Lifecycle;
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_orchestrator::claims::{InMemoryClaimStore, STOP_DANGLING_PREREQUISITE};
    use std::sync::Arc;
    use std::sync::Mutex;

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        init_repo(&path);
        (dir, path)
    }

    fn capture_log() -> (Logger, Arc<Mutex<Vec<String>>>) {
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let log: Logger = Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned()));
        (log, lines)
    }

    #[test]
    fn record_phase_bases_captures_once_and_is_idempotent() {
        let (_dir, repo) = repo();
        let tasks_dir = repo.join(".flywheel").join("tasks");
        let phase_dir = tasks_dir.join("active").join("01-phase");
        fs::create_dir_all(&phase_dir).unwrap();
        let lock_path = repo.join(".flywheel").join(".merge.lock");
        let (log, lines) = capture_log();
        let head_at_capture = rev(&repo, "main");

        assert_eq!(
            record_phase_bases(&repo, &tasks_dir, &lock_path, &log).unwrap(),
            1
        );
        assert!(!phase_dir.join(".loop-base").exists());
        assert_eq!(
            rev(&repo, "refs/flywheel/loop-base/01-phase"),
            head_at_capture
        );
        assert_eq!(rev(&repo, "main"), head_at_capture);
        assert_eq!(
            read_phase_base(&phase_dir, Some(&repo)).as_deref(),
            Some(head_at_capture.as_str())
        );
        assert_eq!(read_phase_base(&phase_dir, None), None);
        assert!(
            lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "Recorded base sha for 1 phase(s)")
        );

        commit(&repo, "advance.txt", "x", "advance main");
        assert_eq!(
            record_phase_bases(&repo, &tasks_dir, &lock_path, &log).unwrap(),
            0
        );
        assert_eq!(
            rev(&repo, "refs/flywheel/loop-base/01-phase"),
            head_at_capture
        );
        fs::write(phase_dir.join(".loop-base"), "deadbeef\n").unwrap();
        assert_eq!(
            read_phase_base(&phase_dir, Some(&repo)).as_deref(),
            Some("deadbeef")
        );
        assert_eq!(
            record_phase_bases(&repo, &repo.join("nope"), &lock_path, &log).unwrap(),
            0
        );
        assert!(!write_phase_base_if_missing(
            &repo,
            &tasks_dir.join("active").join("absent")
        ));
    }

    #[test]
    fn opt_out_parses_valid_front_matter_and_rejects_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let phase = dir.path().join("01-phase");
        fs::create_dir_all(&phase).unwrap();
        assert_eq!(load_loop_path_optout(&phase).unwrap(), None);
        assert_eq!(
            load_loop_path_optout(&dir.path().join("absent")).unwrap(),
            None
        );

        let artifact = phase.join(LOOP_PATH_OPTOUT_FILENAME);
        fs::write(
            &artifact,
            "---\n# a comment\nphase: 01-phase\nauthor: op\n\nreason: no new loop path\nextra: ok\n---\nProse: ignored\n",
        )
        .unwrap();
        assert_eq!(
            load_loop_path_optout(&phase).unwrap(),
            Some(LoopPathOptOut {
                phase: "01-phase".into(),
                author: "op".into(),
                reason: "no new loop path".into(),
            })
        );

        fs::write(&artifact, "phase: x\n").unwrap();
        assert!(
            load_loop_path_optout(&phase)
                .unwrap_err()
                .0
                .contains("must start with")
        );
        fs::write(&artifact, "---\nphase: x\n").unwrap();
        assert!(
            load_loop_path_optout(&phase)
                .unwrap_err()
                .0
                .contains("not closed")
        );
        fs::write(&artifact, "---\nnot a pair\n---\n").unwrap();
        assert!(
            load_loop_path_optout(&phase)
                .unwrap_err()
                .0
                .contains("expected 'key: value'")
        );
        fs::write(&artifact, "---\n: value\n---\n").unwrap();
        assert!(
            load_loop_path_optout(&phase)
                .unwrap_err()
                .0
                .contains("empty key")
        );
        fs::write(&artifact, "---\nphase: x\nauthor:\n---\n").unwrap();
        let err = load_loop_path_optout(&phase).unwrap_err();
        assert!(
            err.0.contains("missing required key(s): author, reason"),
            "{err}"
        );
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        tasks_dir: PathBuf,
        store: InMemoryStore,
        claims: InMemoryClaimStore,
    }

    impl Fixture {
        fn new() -> Self {
            let (dir, repo) = repo();
            let tasks_dir = repo.join(".flywheel").join("tasks");
            fs::create_dir_all(tasks_dir.join("active")).unwrap();
            fs::write(repo.join(".gitignore"), "/.flywheel/\n").unwrap();
            git_ok(&repo, &["add", ".gitignore"]);
            git_ok(&repo, &["commit", "-q", "-m", "ignore queue"]);
            Self {
                _dir: dir,
                repo,
                tasks_dir,
                store: InMemoryStore::new(),
                claims: InMemoryClaimStore::new(),
            }
        }

        fn phase(&self, name: &str) -> PathBuf {
            let dir = self.tasks_dir.join("active").join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn task(&self, phase: &str, task_id: &str, tags: &[&str]) -> PathBuf {
            let path = self.phase(phase).join(format!("{task_id}.json"));
            fs::write(
                &path,
                serde_json::json!({
                    "id": task_id,
                    "goal": "g",
                    "graders": [{"type": "command", "run": "true"}],
                    "tags": tags,
                })
                .to_string(),
            )
            .unwrap();
            path
        }

        fn done(&self, task_id: &str, run_id: &str) {
            self.done_at(task_id, run_id, Utc::now());
        }

        fn done_at(&self, task_id: &str, run_id: &str, at: chrono::DateTime<Utc>) {
            let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
            for st in [
                Status::Ready,
                Status::Running,
                Status::Validating,
                Status::Done,
            ] {
                lc.transition_to(st, "", Some(at)).unwrap();
            }
            self.store.create_lifecycle(&lc).unwrap();
        }

        fn running(&self, task_id: &str, run_id: &str) {
            let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
            for st in [Status::Ready, Status::Running] {
                lc.transition_to(st, "", Some(Utc::now())).unwrap();
            }
            self.store.create_lifecycle(&lc).unwrap();
        }

        fn landed_receipt(&self, run_id: &str) {
            let lc = self.store.load_lifecycle(run_id).unwrap().unwrap();
            let event = DomainEvent::new(
                run_id,
                Utc::now(),
                DomainEventPayload::Landed(Landed {
                    strategy: LANDING_STRATEGY_MERGE.into(),
                    landed_ref: "abc".into(),
                    batch: Some(flywheel_core::events::LandedBatch::single("batch-abc")),
                    ..Landed::default()
                }),
            );
            self.store.append_domain_event(&event, lc.version).unwrap();
        }

        fn sweep(&self, options: ArchiveOptions<'_>) -> (Vec<PathBuf>, Vec<String>) {
            let (log, lines) = capture_log();
            let options = ArchiveOptions {
                log: Some(&log),
                ..options
            };
            let moved = archive_completed_phases(&self.tasks_dir, &self.store, &options).unwrap();
            let logged = lines.lock().unwrap().clone();
            (moved, logged)
        }

        fn archived(&self, name: &str) -> bool {
            !self.tasks_dir.join("active").join(name).exists()
                && self.tasks_dir.join("archive").join(name).is_dir()
        }
    }

    #[test]
    fn all_done_phase_archives_and_non_done_phase_stays() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.task("01-phase", "t2", &[]);
        f.task("02-phase", "t3", &[]);
        f.phase("03-empty");
        f.done("t1", "run-t1");
        f.done("t2", "run-t2");
        f.running("t3", "run-t3");
        let (moved, logged) = f.sweep(ArchiveOptions::default());
        assert_eq!(moved, vec![f.tasks_dir.join("archive").join("01-phase")]);
        assert!(f.archived("01-phase"));
        assert!(!f.archived("02-phase"));
        assert!(f.tasks_dir.join("active").join("03-empty").is_dir());
        assert!(logged.is_empty());
        assert!(f.sweep(ArchiveOptions::default()).0.is_empty());
        f.done("t3", "run-t3-again");
        assert_eq!(f.sweep(ArchiveOptions::default()).0.len(), 1);
    }

    #[test]
    fn existing_archive_destination_is_refused_loudly() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        fs::create_dir_all(f.tasks_dir.join("archive").join("01-phase")).unwrap();
        let (moved, logged) = f.sweep(ArchiveOptions::default());
        assert!(moved.is_empty());
        assert!(f.tasks_dir.join("active").join("01-phase").is_dir());
        assert_eq!(logged.len(), 1);
        assert!(
            logged[0].starts_with("Refusing to archive phase 01-phase:"),
            "{}",
            logged[0]
        );
        assert!(logged[0].contains("already exists"));
    }

    fn emit_autopilot_generation(f: &Fixture, task_id: &str) -> String {
        use flywheel_core::task::{CommandGrader, Grader};
        use flywheel_orchestrator::autopilot::{
            AUTOPILOT_PHASE, EmittedTask, Finding, GraderSource, ScoreBreakdown, Tier,
            emit_emitted_task,
        };
        let task = Task::new(
            format!("Goal for {task_id}."),
            vec![Grader::Command(CommandGrader::new("true").unwrap())],
        )
        .with_id(task_id);
        let emitted = EmittedTask::new(
            Finding::new(format!("find-{task_id}"), Tier::TestCoverage, task_id),
            task,
            "true",
            GraderSource::RepoCommand,
            "Cargo.toml",
        );
        let breakdown = ScoreBreakdown {
            tier: Tier::TestCoverage,
            tier_weight: 1,
            urgency: 1,
            importance: 1,
            blocks: 0,
            effort: 1,
            final_score: 10.0,
            preemptive: false,
        };
        let written = emit_emitted_task(&emitted, &breakdown, &f.tasks_dir, AUTOPILOT_PHASE)
            .unwrap()
            .expect("a fresh id is emitted");
        assert_eq!(
            written.parent().unwrap(),
            f.tasks_dir.join("active").join(AUTOPILOT_PHASE)
        );
        let phase = written.parent().unwrap().to_path_buf();
        assert!(write_phase_base_if_missing(&f.repo, &phase));
        f.done(task_id, &format!("run-{task_id}"));
        rev(&f.repo, "HEAD")
    }

    #[test]
    fn a_recurring_phase_name_archives_each_generation_to_its_own_destination() {
        let f = Fixture::new();
        let armed = ArchiveOptions {
            repo_root: Some(&f.repo),
            ..ArchiveOptions::default()
        };
        let archive = f.tasks_dir.join("archive");
        let mut bases = Vec::new();
        for (generation, task_id) in ["add-retry", "add-parser-tests", "fix-timeout"]
            .into_iter()
            .enumerate()
        {
            commit(
                &f.repo,
                &format!("gen{generation}.txt"),
                "x\n",
                &format!("generation {generation}"),
            );
            bases.push(emit_autopilot_generation(&f, task_id));
            let (moved, logged) = f.sweep(armed);
            assert!(logged.is_empty(), "generation {generation}: {logged:?}");
            let dest = if generation == 0 {
                archive.join("autopilot")
            } else {
                archive.join(format!("autopilot-{}", generation + 1))
            };
            assert_eq!(moved, vec![dest.clone()]);
            assert!(!f.tasks_dir.join("active").join("autopilot").exists());
            assert!(dest.join(format!("{task_id}.json")).is_file());
            assert_eq!(
                fs::read_to_string(dest.join(LOOP_BASE_FILENAME))
                    .unwrap()
                    .trim(),
                bases[generation]
            );
            assert!(
                !git(
                    &f.repo,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        "refs/flywheel/loop-base/autopilot"
                    ]
                )
                .unwrap()
                .ok()
            );
        }
        assert!(archive.join("autopilot/add-retry.json").is_file());
        assert!(archive.join("autopilot-2/add-parser-tests.json").is_file());
        assert!(!archive.join("autopilot/add-parser-tests.json").exists());
    }

    #[test]
    fn a_resurrected_copy_of_any_archived_generation_is_still_refused() {
        let f = Fixture::new();
        f.task("autopilot", "add-retry", &[]);
        f.done("add-retry", "run-add-retry");
        assert_eq!(f.sweep(ArchiveOptions::default()).0.len(), 1);
        f.task("autopilot", "add-parser-tests", &[]);
        f.done("add-parser-tests", "run-add-parser-tests");
        assert_eq!(
            f.sweep(ArchiveOptions::default()).0,
            vec![f.tasks_dir.join("archive").join("autopilot-2")]
        );
        for resurrected in ["add-retry", "add-parser-tests"] {
            f.task("autopilot", resurrected, &[]);
            let (moved, logged) = f.sweep(ArchiveOptions::default());
            assert!(moved.is_empty(), "{resurrected}: {moved:?}");
            assert_eq!(logged.len(), 1);
            assert!(
                logged[0].starts_with("Refusing to archive phase autopilot:"),
                "{}",
                logged[0]
            );
            assert!(logged[0].contains(resurrected), "{}", logged[0]);
            assert!(
                f.tasks_dir
                    .join("active/autopilot")
                    .join(format!("{resurrected}.json"))
                    .is_file()
            );
            fs::remove_dir_all(f.tasks_dir.join("active/autopilot")).unwrap();
        }
        assert!(!f.tasks_dir.join("archive/autopilot-3").exists());
    }

    #[test]
    fn landed_predicate_blocks_unlanded_and_surfaces_indeterminate_once() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let armed = ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            claims: Some(&f.claims),
            ..ArchiveOptions::default()
        };
        let (moved, logged) = f.sweep(armed);
        assert!(moved.is_empty());
        assert!(logged[0].contains("cannot be determined"), "{}", logged[0]);
        f.sweep(armed);
        let stops = f.claims.list_subject_stop_events("t1").unwrap();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].kind, STOP_INDETERMINATE_LANDING);

        git_ok(&f.repo, &["branch", "flywheel/01-phase/t1", "main"]);
        git_ok(&f.repo, &["checkout", "-q", "flywheel/01-phase/t1"]);
        commit(&f.repo, "work.txt", "w", "task work");
        git_ok(&f.repo, &["checkout", "-q", "main"]);
        let (moved, logged) = f.sweep(armed);
        assert!(moved.is_empty());
        assert!(
            logged[0].contains("not an ancestor of the landing base"),
            "{}",
            logged[0]
        );

        git_ok(&f.repo, &["merge", "--ff-only", "flywheel/01-phase/t1"]);
        let (moved, _) = f.sweep(armed);
        assert_eq!(moved.len(), 1);
        let stops = f.claims.list_subject_stop_events("t1").unwrap();
        assert_eq!(stops.last().unwrap().kind, STOP_RESOLVED);
        assert_eq!(
            stops.last().unwrap().attribution,
            RESOLUTION_ATTRIBUTION_PROBE
        );
    }

    #[test]
    fn landed_receipt_fast_path_and_operator_resolution_unblock() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.task("01-phase", "t2", &[]);
        f.done("t1", "run-t1");
        f.done("t2", "run-t2");
        f.landed_receipt("run-t1");
        let armed = ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            claims: Some(&f.claims),
            ..ArchiveOptions::default()
        };
        let (moved, logged) = f.sweep(armed);
        assert!(moved.is_empty());
        assert_eq!(logged.len(), 1);
        assert!(logged[0].contains("task t2"), "{}", logged[0]);
        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t2",
                "abandoned",
                Utc::now(),
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        let (moved, _) = f.sweep(armed);
        assert_eq!(moved.len(), 1);
    }

    #[test]
    fn patch_absorbed_branch_counts_as_landed() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        git_ok(&f.repo, &["checkout", "-q", "-b", "flywheel/01-phase/t1"]);
        commit(&f.repo, "work.txt", "w", "task work");
        git_ok(&f.repo, &["checkout", "-q", "main"]);
        commit(&f.repo, "other.txt", "o", "sibling");
        git_ok(&f.repo, &["cherry-pick", "flywheel/01-phase/t1"]);
        assert!(!git_is_ancestor(&f.repo, "flywheel/01-phase/t1", "main"));
        let (moved, _) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1);
    }

    #[test]
    fn loop_path_gate_requires_verification_task_or_opt_out() {
        let f = Fixture::new();
        let phase = f.phase("01-phase");
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        assert!(write_phase_base_if_missing(&f.repo, &phase));
        fs::create_dir_all(f.repo.join("pkg/schema")).unwrap();
        commit(
            &f.repo,
            "pkg/schema/x.sql",
            "CREATE TABLE foo (id INTEGER);\n",
            "schema",
        );
        let armed = ArchiveOptions {
            repo_root: Some(&f.repo),
            ..ArchiveOptions::default()
        };
        let (moved, logged) = f.sweep(armed);
        assert!(moved.is_empty());
        assert!(
            logged[0].contains("loop-path signal(s) [schema_column_or_table]"),
            "{}",
            logged[0]
        );

        fs::write(
            phase.join(LOOP_PATH_OPTOUT_FILENAME),
            "---\nphase: 01-phase\n",
        )
        .unwrap();
        assert!(f.sweep(armed).0.is_empty());
        fs::write(
            phase.join(LOOP_PATH_OPTOUT_FILENAME),
            "---\nphase: 01-phase\nauthor: op\nreason: covered elsewhere\n---\n",
        )
        .unwrap();
        let (moved, _) = f.sweep(armed);
        assert_eq!(moved.len(), 1);
        let dest = f.tasks_dir.join("archive/01-phase");
        assert!(dest.join(LOOP_BASE_FILENAME).is_file());
        assert!(
            !git(
                &f.repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "refs/flywheel/loop-base/01-phase"
                ]
            )
            .unwrap()
            .ok()
        );

        let phase2 = f.phase("02-phase");
        f.task("02-phase", "t2", &[IN_LOOP_VERIFICATION_TAG]);
        f.done("t2", "run-t2");
        assert!(write_phase_base_if_missing(&f.repo, &phase2));
        commit(
            &f.repo,
            "pkg/schema/y.sql",
            "CREATE TABLE bar (id INTEGER);\n",
            "schema 2",
        );
        assert_eq!(f.sweep(armed).0.len(), 1);
    }

    #[test]
    fn phase_verify_gate_blocks_on_failure_and_quotes_the_tail() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            phase_verify: Some("echo integration broke >&2; exit 7"),
            ..ArchiveOptions::default()
        });
        assert!(moved.is_empty());
        assert!(
            logged[0].contains("(exit 7): integration broke"),
            "{}",
            logged[0]
        );
        let (moved, _) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            phase_verify: Some("test -f README.md"),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1);
    }

    #[test]
    fn archival_move_is_committed_when_the_queue_is_tracked() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        git_ok(&f.repo, &["rm", "-q", ".gitignore"]);
        git_ok(&f.repo, &["add", "-A"]);
        git_ok(&f.repo, &["commit", "-m", "queue"]);
        fs::write(f.repo.join("unrelated.txt"), "staged but untouched").unwrap();
        git_ok(&f.repo, &["add", "unrelated.txt"]);
        let before = rev(&f.repo, "main");
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1);
        assert!(
            logged
                .iter()
                .any(|l| l == "Committed archival of phase 01-phase"),
            "{logged:?}"
        );
        assert_ne!(rev(&f.repo, "main"), before);
        assert_eq!(
            git_ok(&f.repo, &["log", "-1", "--format=%s"]),
            "chore: archive completed phase 01-phase"
        );
        assert!(git_ok(&f.repo, &["ls-files", ".flywheel/tasks/active"]).is_empty());
        assert!(!git_ok(&f.repo, &["ls-files", ".flywheel/tasks/archive/01-phase"]).is_empty());
        assert!(git_ok(&f.repo, &["diff", "--cached", "--name-only"]).contains("unrelated.txt"));
    }

    #[test]
    fn archive_resolves_surfaced_non_landing_stops_and_leaves_unproven_strands() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.task("01-phase", "t2", &[]);
        f.done("t1", "run-t1");
        f.done("t2", "run-t2");
        f.claims
            .record_stop_event(STOP_DANGLING_PREREQUISITE, "t1", "stranded", Utc::now(), "")
            .unwrap();
        f.claims
            .record_stop_event(PARK_KIND_DIVERGENT_BASE, "t2", "parked", Utc::now(), "")
            .unwrap();
        let (moved, _) = f.sweep(ArchiveOptions {
            claims: Some(&f.claims),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1);
        let t1 = f.claims.list_subject_stop_events("t1").unwrap();
        assert_eq!(t1.last().unwrap().kind, STOP_RESOLVED);
        assert_eq!(t1.last().unwrap().attribution, "");
        let t2 = f.claims.list_subject_stop_events("t2").unwrap();
        assert_eq!(t2.last().unwrap().kind, PARK_KIND_DIVERGENT_BASE);
    }

    #[test]
    fn archive_phases_wrapper_keeps_phase_verify_armed_without_a_publisher() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let (log, lines) = capture_log();
        let policy = WorkPolicy {
            phase_verify: Some("exit 9".into()),
            ..WorkPolicy::default()
        };
        let sweep = ArchiveSweep {
            repo_root: Some(&f.repo),
            policy: Some(&policy),
            ..ArchiveSweep::default()
        };
        let moved = archive_phases(&f.tasks_dir, &f.store, None, &log, &sweep).unwrap();
        assert!(moved.is_empty());
        assert!(lines.lock().unwrap()[0].contains("phase-verify command"));
    }

    fn write_task_json(path: &Path, task_id: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            serde_json::json!({
                "id": task_id,
                "goal": "g",
                "graders": [{"type": "command", "run": "true"}],
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn an_empty_loop_base_dotfile_falls_back_to_the_ref() {
        let f = Fixture::new();
        let phase_dir = f.phase("01-phase");
        assert!(write_phase_base_if_missing(&f.repo, &phase_dir));
        let head = rev(&f.repo, "HEAD");
        for blank in ["", " \n"] {
            fs::write(phase_dir.join(LOOP_BASE_FILENAME), blank).unwrap();
            assert_eq!(
                read_phase_base(&phase_dir, Some(&f.repo)).as_deref(),
                Some(head.as_str())
            );
            assert_eq!(read_phase_base(&phase_dir, None), None);
        }
    }

    #[test]
    fn a_phase_name_git_rejects_as_a_ref_records_no_base() {
        let f = Fixture::new();
        let phase_dir = f.phase("bad..name");
        assert!(!write_phase_base_if_missing(&f.repo, &phase_dir));
        let (log, lines) = capture_log();
        let lock_path = f.repo.join(".flywheel").join(".merge.lock");
        assert_eq!(
            record_phase_bases(&f.repo, &f.tasks_dir, &lock_path, &log).unwrap(),
            0
        );
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn record_phase_bases_waits_for_the_merge_lock() {
        let f = Fixture::new();
        let phase_dir = f.phase("01-phase");
        let lock_path = f.repo.join(".flywheel").join(".merge.lock");
        let held = merge_lock(&lock_path).unwrap();
        let (repo, tasks_dir, thread_lock) = (f.repo.clone(), f.tasks_dir.clone(), lock_path);
        let recorder = std::thread::spawn(move || {
            let (log, _) = capture_log();
            record_phase_bases(&repo, &tasks_dir, &thread_lock, &log).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(
            read_phase_base(&phase_dir, Some(&f.repo)),
            None,
            "a base was recorded while another worker held the merge lock"
        );
        drop(held);
        assert_eq!(recorder.join().unwrap(), 1);
        assert!(read_phase_base(&phase_dir, Some(&f.repo)).is_some());
    }

    #[test]
    fn materialize_keeps_a_committed_dotfile_and_retries_a_failed_write() {
        let f = Fixture::new();
        let head = rev(&f.repo, "HEAD");
        let reference = format!("{LOOP_BASE_REF_PREFIX}01-phase");
        let dest = f.tasks_dir.join("archive").join("01-phase");
        fs::create_dir_all(&dest).unwrap();

        git_ok(&f.repo, &["update-ref", &reference, &head]);
        fs::create_dir(dest.join(LOOP_BASE_FILENAME)).unwrap();
        materialize_loop_base(&f.repo, "01-phase", &dest);
        assert_eq!(rev(&f.repo, &reference), head);

        fs::remove_dir(dest.join(LOOP_BASE_FILENAME)).unwrap();
        materialize_loop_base(&f.repo, "01-phase", &dest);
        assert_eq!(
            fs::read_to_string(dest.join(LOOP_BASE_FILENAME)).unwrap(),
            format!("{head}\n")
        );
        assert!(!branch_or_ref_exists(&f.repo, &reference));

        fs::write(dest.join(LOOP_BASE_FILENAME), "legacy-sha\n").unwrap();
        git_ok(&f.repo, &["update-ref", &reference, &head]);
        materialize_loop_base(&f.repo, "01-phase", &dest);
        assert_eq!(
            fs::read_to_string(dest.join(LOOP_BASE_FILENAME)).unwrap(),
            "legacy-sha\n"
        );
    }

    fn branch_or_ref_exists(repo: &Path, reference: &str) -> bool {
        git(repo, &["rev-parse", "--verify", "--quiet", reference])
            .unwrap()
            .ok()
    }

    #[test]
    fn a_phase_with_any_unfinished_task_stays_active() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.task("01-phase", "t2", &[]);
        f.done("t1", "run-t1");
        f.running("t2", "run-t2");
        let (moved, _) = f.sweep(ArchiveOptions::default());
        assert!(moved.is_empty());
        assert!(f.tasks_dir.join("active").join("01-phase").is_dir());
    }

    #[test]
    fn a_determinate_strand_is_logged_but_not_surfaced_as_indeterminate() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        git_ok(&f.repo, &["branch", "flywheel/01-phase/t1", "main"]);
        git_ok(&f.repo, &["checkout", "-q", "flywheel/01-phase/t1"]);
        commit(&f.repo, "work.txt", "w", "task work");
        git_ok(&f.repo, &["checkout", "-q", "main"]);
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            claims: Some(&f.claims),
            ..ArchiveOptions::default()
        });
        assert!(moved.is_empty());
        assert!(logged[0].contains("is not landed"), "{logged:?}");
        assert!(f.claims.list_subject_stop_events("t1").unwrap().is_empty());
    }

    #[test]
    fn a_partly_absorbed_branch_is_not_landed() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        git_ok(&f.repo, &["checkout", "-q", "-b", "flywheel/01-phase/t1"]);
        let first = commit(&f.repo, "a.txt", "a", "first half");
        commit(&f.repo, "b.txt", "b", "second half");
        git_ok(&f.repo, &["checkout", "-q", "main"]);
        commit(&f.repo, "main.txt", "m", "main moves on");
        git_ok(&f.repo, &["cherry-pick", &first]);
        assert!(!git_is_ancestor(&f.repo, &first, "main"));
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            ..ArchiveOptions::default()
        });
        assert!(moved.is_empty());
        assert!(logged[0].contains("is not landed"), "{logged:?}");
    }

    fn armed_landing(f: &Fixture, with_claims: bool) -> ArchiveOptions<'_> {
        ArchiveOptions {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            claims: with_claims.then_some(&f.claims as &dyn ClaimStore),
            ..ArchiveOptions::default()
        }
    }

    #[test]
    fn the_landed_receipt_is_read_from_the_latest_run_only() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        let first = Utc::now();
        f.done_at("t1", "run-a", first);
        f.done_at("t1", "run-b", first + chrono::Duration::seconds(1));
        f.landed_receipt("run-b");
        let (moved, logged) = f.sweep(armed_landing(&f, false));
        assert_eq!(moved.len(), 1, "{logged:?}");

        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let lc = f.store.load_lifecycle("run-t1").unwrap().unwrap();
        let parked = DomainEvent::new(
            "run-t1",
            Utc::now(),
            DomainEventPayload::LandingParked(flywheel_core::events::LandingParked {
                park_kind: PARK_KIND_DIVERGENT_BASE.into(),
                ..flywheel_core::events::LandingParked::default()
            }),
        );
        f.store.append_domain_event(&parked, lc.version).unwrap();
        let (moved, logged) = f.sweep(armed_landing(&f, false));
        assert!(moved.is_empty());
        assert!(logged[0].contains("cannot be determined"), "{logged:?}");
    }

    #[test]
    fn only_the_latest_operator_resolution_skips_the_landing_probe() {
        for attribution in ["", RESOLUTION_ATTRIBUTION_PROBE] {
            let f = Fixture::new();
            f.task("01-phase", "t1", &[]);
            f.done("t1", "run-t1");
            f.claims
                .record_stop_event(STOP_RESOLVED, "t1", "earlier", Utc::now(), attribution)
                .unwrap();
            let (moved, logged) = f.sweep(armed_landing(&f, true));
            assert!(moved.is_empty(), "attribution {attribution:?}");
            assert!(logged[0].contains("cannot be determined"), "{logged:?}");
        }
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t1",
                "abandoned",
                Utc::now(),
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        f.claims
            .record_stop_event(PARK_KIND_DIVERGENT_BASE, "t1", "parked", Utc::now(), "")
            .unwrap();
        let (moved, logged) = f.sweep(armed_landing(&f, true));
        assert!(moved.is_empty());
        assert!(logged[0].contains("cannot be determined"), "{logged:?}");
    }

    fn park(f: &Fixture, run_id: &str, park_kind: &str, ts: DateTime<Utc>) {
        let lc = f.store.load_lifecycle(run_id).unwrap().unwrap();
        let parked = DomainEvent::new(
            run_id,
            ts,
            DomainEventPayload::LandingParked(flywheel_core::events::LandingParked {
                park_kind: park_kind.into(),
                ..flywheel_core::events::LandingParked::default()
            }),
        );
        f.store.append_domain_event(&parked, lc.version).unwrap();
    }

    #[test]
    fn an_operator_resolution_older_than_the_latest_landing_park_does_not_skip_the_probe() {
        let t0 = Utc::now();
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        park(&f, "run-t1", PARK_KIND_DIVERGENT_BASE, t0);
        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t1",
                "abandoned",
                t0 + chrono::Duration::seconds(1),
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        park(
            &f,
            "run-t1",
            PARK_KIND_DIVERGENT_BASE,
            t0 + chrono::Duration::seconds(2),
        );
        let (moved, logged) = f.sweep(armed_landing(&f, true));
        assert!(moved.is_empty(), "{logged:?}");
        assert!(logged[0].contains("cannot be determined"), "{logged:?}");

        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t1",
                "abandoned again",
                t0 + chrono::Duration::seconds(3),
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        let (moved, logged) = f.sweep(armed_landing(&f, true));
        assert_eq!(moved.len(), 1, "{logged:?}");

        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t1",
                "abandoned",
                t0,
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        park(
            &f,
            "run-t1",
            flywheel_core::events::PARK_KIND_MERGE_CONFLICT,
            t0 + chrono::Duration::seconds(1),
        );
        let (moved, logged) = f.sweep(armed_landing(&f, true));
        assert_eq!(moved.len(), 1, "{logged:?}");

        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done_at("t1", "run-a", t0);
        park(
            &f,
            "run-a",
            PARK_KIND_DIVERGENT_BASE,
            t0 + chrono::Duration::seconds(5),
        );
        f.done_at("t1", "run-b", t0 + chrono::Duration::seconds(1));
        park(&f, "run-b", PARK_KIND_DIVERGENT_BASE, t0);
        f.claims
            .record_stop_event(
                STOP_RESOLVED,
                "t1",
                "abandoned",
                t0 + chrono::Duration::seconds(1),
                RESOLUTION_ATTRIBUTION_OPERATOR,
            )
            .unwrap();
        let (moved, logged) = f.sweep(armed_landing(&f, true));
        assert_eq!(moved.len(), 1, "{logged:?}");
    }

    #[test]
    fn an_already_resolved_stop_is_not_stamped_again_on_archive() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        f.claims
            .record_stop_event(STOP_DANGLING_PREREQUISITE, "t1", "stranded", Utc::now(), "")
            .unwrap();
        f.claims
            .record_stop_event(STOP_RESOLVED, "t1", "handled", Utc::now(), "")
            .unwrap();
        let (moved, _) = f.sweep(ArchiveOptions {
            claims: Some(&f.claims),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1);
        assert_eq!(f.claims.list_subject_stop_events("t1").unwrap().len(), 2);
    }

    #[test]
    fn phase_verify_fails_closed_on_a_signal_and_runs_in_the_repo_root() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            phase_verify: Some("kill -9 $$"),
            ..ArchiveOptions::default()
        });
        assert!(moved.is_empty());
        assert!(logged[0].contains("(exit signal)"), "{logged:?}");

        let noisy = "printf START; i=0; while [ $i -lt 700 ]; do printf xyz; i=$((i+1)); done; \
                     printf END; exit 3";
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            phase_verify: Some(noisy),
            ..ArchiveOptions::default()
        });
        assert!(moved.is_empty());
        let tail = logged[0].split_once("(exit 3): ").unwrap().1;
        assert_eq!(tail.chars().count(), 2000);
        assert!(tail.ends_with("xyzEND"), "{tail}");
        assert!(!tail.contains("START"), "{tail}");

        fs::write(f.repo.join("verify-marker"), "").unwrap();
        let (moved, logged) = f.sweep(ArchiveOptions {
            repo_root: Some(&f.repo),
            phase_verify: Some("test -f verify-marker"),
            ..ArchiveOptions::default()
        });
        assert_eq!(moved.len(), 1, "{logged:?}");
    }

    #[test]
    fn a_resurrected_duplicate_is_matched_by_task_id_or_by_file_stem() {
        let f = Fixture::new();
        let archive = f.tasks_dir.join("archive");
        let active = f.tasks_dir.join("active");
        let cases = [
            ("p1", "old-name", "t1", "t1", "t1"),
            ("p2", "t2", "renamed", "t2", "t2-new"),
            ("p3", "t3", "t3", "new-file", "t3"),
        ];
        for (phase, archived_file, archived_id, active_file, active_id) in cases {
            write_task_json(
                &archive.join(phase).join(format!("{archived_file}.json")),
                archived_id,
            );
            write_task_json(
                &active.join(phase).join(format!("{active_file}.json")),
                active_id,
            );
            f.done(active_id, &format!("run-{phase}"));
        }
        let (moved, logged) = f.sweep(ArchiveOptions::default());
        assert!(moved.is_empty(), "{moved:?}");
        assert_eq!(logged.len(), 3, "{logged:?}");
        for (line, phase) in logged.iter().zip(["p1", "p2", "p3"]) {
            assert!(
                line.starts_with(&format!("Refusing to archive phase {phase}: task ")),
                "{line}"
            );
            assert!(active.join(phase).is_dir());
        }
    }

    #[test]
    fn a_non_directory_generation_name_is_skipped_not_scanned_or_reused() {
        let f = Fixture::new();
        let archive = f.tasks_dir.join("archive");
        write_task_json(&archive.join("auto").join("a.json"), "a");
        fs::write(archive.join("auto-2"), "not a phase").unwrap();
        f.task("auto", "b", &[]);
        f.done("b", "run-b");
        let (moved, logged) = f.sweep(ArchiveOptions::default());
        assert_eq!(moved, vec![archive.join("auto-3")], "{logged:?}");
        assert!(archive.join("auto-2").is_file());
    }

    #[test]
    fn archive_phases_wrapper_arms_the_landed_predicate() {
        let f = Fixture::new();
        f.task("01-phase", "t1", &[]);
        f.done("t1", "run-t1");
        let (log, lines) = capture_log();
        let sweep = ArchiveSweep {
            repo_root: Some(&f.repo),
            landing_base: Some("main"),
            ..ArchiveSweep::default()
        };
        let moved = archive_phases(&f.tasks_dir, &f.store, None, &log, &sweep).unwrap();
        assert!(moved.is_empty());
        assert!(lines.lock().unwrap()[0].contains("cannot be determined"));
    }
}
