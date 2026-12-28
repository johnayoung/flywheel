use crate::history::receipt_for;
use crate::sources::WorkItem;
use flywheel_core::lifecycle::{Lifecycle, Status};
use flywheel_core::store::{
    GraderResultStore, LifecycleFilter, LifecycleStore, StoreError, TaskStore,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollupStatus {
    Verified,
    Accepted,
    InProgress,
    Blocked,
    Failed,
    BlockedByPrereq,
    NotStarted,
}

impl RollupStatus {
    pub const ALL: [RollupStatus; 7] = [
        RollupStatus::Verified,
        RollupStatus::Accepted,
        RollupStatus::InProgress,
        RollupStatus::Blocked,
        RollupStatus::Failed,
        RollupStatus::BlockedByPrereq,
        RollupStatus::NotStarted,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RollupStatus::Verified => "verified",
            RollupStatus::Accepted => "accepted",
            RollupStatus::InProgress => "in_progress",
            RollupStatus::Blocked => "blocked",
            RollupStatus::Failed => "failed",
            RollupStatus::BlockedByPrereq => "blocked_by_prereq",
            RollupStatus::NotStarted => "not_started",
        }
    }

    pub const fn is_done(self) -> bool {
        matches!(self, RollupStatus::Verified | RollupStatus::Accepted)
    }
}

impl fmt::Display for RollupStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const STATUS_WIDTH: usize = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Fresh,
    InProgress,
    Retryable,
    Interrupted,
    AwaitingApproval,
    Done,
}

impl TaskState {
    pub const fn as_str(self) -> &'static str {
        match self {
            TaskState::Fresh => "fresh",
            TaskState::InProgress => "in_progress",
            TaskState::Retryable => "retryable",
            TaskState::Interrupted => "interrupted",
            TaskState::AwaitingApproval => "awaiting_approval",
            TaskState::Done => "done",
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatusRow {
    pub task_file: Option<PathBuf>,
    pub task_id: String,
    pub state: TaskState,
    pub latest_run_id: Option<String>,
    pub latest_status: Option<Status>,
    pub latest_error: String,
    pub blocked_requires: Option<String>,
    pub awaiting_manual_ordinal: Option<u32>,
    pub prerequisites: Vec<String>,
    pub source_ref: String,
}

impl TaskStatusRow {
    pub fn fresh(task_id: impl Into<String>) -> Self {
        Self {
            task_file: None,
            task_id: task_id.into(),
            state: TaskState::Fresh,
            latest_run_id: None,
            latest_status: None,
            latest_error: String::new(),
            blocked_requires: None,
            awaiting_manual_ordinal: None,
            prerequisites: Vec::new(),
            source_ref: String::new(),
        }
    }
}

fn classify_lifecycles(task_id: &str, lifecycles: &[Lifecycle]) -> TaskStatusRow {
    let Some(latest) = lifecycles.first() else {
        return TaskStatusRow::fresh(task_id);
    };
    let state = if lifecycles.iter().any(|lc| lc.status == Status::Done) {
        TaskState::Done
    } else if lifecycles.iter().any(|lc| {
        matches!(
            lc.status,
            Status::Pending | Status::Ready | Status::Running | Status::Validating
        )
    }) {
        TaskState::InProgress
    } else {
        match latest.status {
            Status::Ready | Status::Running | Status::Validating => TaskState::InProgress,
            Status::AwaitingApproval => TaskState::AwaitingApproval,
            Status::Interrupted => TaskState::Interrupted,
            Status::Failed | Status::FailedValidation | Status::InternalError => {
                TaskState::Retryable
            }
            Status::Pending | Status::Done => TaskState::InProgress,
        }
    };
    TaskStatusRow {
        task_file: None,
        task_id: task_id.to_owned(),
        state,
        latest_run_id: Some(latest.run_id.clone()),
        latest_status: Some(latest.status),
        latest_error: latest.error.clone(),
        blocked_requires: latest.blocked_requires_json.clone(),
        awaiting_manual_ordinal: latest.awaiting_manual_ordinal,
        prerequisites: Vec::new(),
        source_ref: String::new(),
    }
}

pub fn task_state<S: LifecycleStore + ?Sized>(
    store: &S,
    task_id: &str,
) -> Result<TaskStatusRow, StoreError> {
    let lifecycles = store.list_lifecycles(&LifecycleFilter::default().with_task_id(task_id))?;
    Ok(classify_lifecycles(task_id, &lifecycles))
}

pub fn status_rows_for_items<S: LifecycleStore + ?Sized>(
    items: &[WorkItem],
    store: &S,
) -> Result<Vec<TaskStatusRow>, StoreError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let task_ids: BTreeSet<&str> = items.iter().map(|item| item.task.id.as_str()).collect();
    let filter = LifecycleFilter::default().with_task_ids(task_ids);
    let mut by_task: HashMap<String, Vec<Lifecycle>> = HashMap::new();
    for lifecycle in store.list_lifecycles(&filter)? {
        by_task
            .entry(lifecycle.task_id.clone())
            .or_default()
            .push(lifecycle);
    }
    Ok(items
        .iter()
        .map(|item| {
            let lifecycles = by_task.get(&item.task.id).map_or(&[][..], Vec::as_slice);
            let mut row = classify_lifecycles(&item.task.id, lifecycles);
            row.task_file = item.local_path.clone();
            row.prerequisites = item.prerequisites.clone();
            row.source_ref = item.source_ref.clone();
            row
        })
        .collect())
}

fn tasks_with_done_lifecycle<S: LifecycleStore + ?Sized>(
    store: &S,
    task_ids: &BTreeSet<&str>,
) -> Result<BTreeSet<String>, StoreError> {
    let filter = LifecycleFilter::default()
        .with_statuses([Status::Done])
        .with_task_ids(task_ids.iter().copied());
    Ok(store
        .list_lifecycles(&filter)?
        .into_iter()
        .map(|lifecycle| lifecycle.task_id)
        .collect())
}

fn archive_root_for_rows(rows: &[TaskStatusRow]) -> Option<PathBuf> {
    for row in rows {
        let Some(task_file) = &row.task_file else {
            continue;
        };
        for parent in task_file.ancestors().skip(1) {
            if parent.file_name().is_some_and(|name| name == "active") {
                let archive = parent.parent()?.join("archive");
                return archive.is_dir().then_some(archive);
            }
        }
    }
    None
}

fn archived_task_file_exists(archive_root: &Path, task_id: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(archive_root) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.path().join(format!("{task_id}.json")).is_file())
}

pub fn satisfied_prerequisites_from_store<S: LifecycleStore + ?Sized>(
    rows: &[TaskStatusRow],
    store: &S,
) -> Result<BTreeSet<String>, StoreError> {
    let listed: BTreeSet<&str> = rows.iter().map(|row| row.task_id.as_str()).collect();
    let candidates: BTreeSet<&str> = rows
        .iter()
        .flat_map(|row| row.prerequisites.iter().map(String::as_str))
        .filter(|id| !listed.contains(id))
        .collect();
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let archive_root = archive_root_for_rows(rows);
    let done_in_store = tasks_with_done_lifecycle(store, &candidates)?;
    let mut satisfied = BTreeSet::new();
    for id in candidates {
        let done = done_in_store.contains(id)
            || archive_root
                .as_deref()
                .is_some_and(|root| archived_task_file_exists(root, id));
        if done {
            satisfied.insert(id.to_owned());
        }
    }
    Ok(satisfied)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrerequisiteReachabilityHold {
    pub task_id: String,
    pub blocking_phase: String,
    pub held_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRollup {
    pub task_id: String,
    pub phase: String,
    pub status: RollupStatus,
    pub passed_graders: usize,
    pub total_graders: usize,
    pub prerequisites: Vec<String>,
    pub unsatisfied_prerequisites: Vec<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseRollup {
    pub name: String,
    pub tasks: Vec<TaskRollup>,
}

impl PhaseRollup {
    pub fn verified(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.status == RollupStatus::Verified)
            .count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rollup {
    pub phases: Vec<PhaseRollup>,
    pub totals: Vec<(RollupStatus, usize)>,
}

impl Rollup {
    pub fn total(&self, status: RollupStatus) -> usize {
        self.totals
            .iter()
            .find(|(s, _)| *s == status)
            .map_or(0, |(_, n)| *n)
    }

    pub fn tasks(&self) -> impl Iterator<Item = &TaskRollup> {
        self.phases.iter().flat_map(|p| p.tasks.iter())
    }
}

fn phase_of(row: &TaskStatusRow) -> String {
    let dir_name = row
        .task_file
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    if let Some(name) = dir_name {
        return name;
    }
    if !row.source_ref.is_empty() {
        return row.source_ref.clone();
    }
    "external".to_owned()
}

fn verification_evidence<S: LifecycleStore + GraderResultStore + TaskStore + ?Sized>(
    store: &S,
    task_id: &str,
) -> Result<(RollupStatus, usize, usize, String), StoreError> {
    let filter = LifecycleFilter::default()
        .with_statuses([Status::Done])
        .with_task_id(task_id);
    let done = store.list_lifecycles(&filter)?;
    let Some(lc) = done.first() else {
        return Ok((
            RollupStatus::Accepted,
            0,
            0,
            "done run unavailable -- unverified".to_owned(),
        ));
    };
    let mut attempts: Vec<u32> = lc.attempts.iter().map(|a| a.number).collect();
    attempts.sort_unstable_by(|a, b| b.cmp(a));
    let mut receipts = Vec::new();
    for number in attempts {
        receipts = store.list_grader_results(&lc.run_id, number)?;
        if !receipts.is_empty() {
            break;
        }
    }
    let (passed, failed, total) = if lc.task_content_hash.is_empty() {
        let passed = receipts.iter().filter(|r| r.passed).count();
        (passed, receipts.len() - passed, receipts.len())
    } else {
        let Some(task) = store.load_task_for_run(&lc.run_id)? else {
            return Ok((
                RollupStatus::Accepted,
                0,
                0,
                "pinned task unavailable -- unverified".to_owned(),
            ));
        };
        let mut passed = 0;
        let mut failed = 0;
        for (index, grader) in task.graders.iter().enumerate() {
            match receipt_for(&receipts, index, grader) {
                Some(r) if r.passed => passed += 1,
                Some(_) => failed += 1,
                None => {}
            }
        }
        (passed, failed, task.graders.len())
    };
    if total > 0 && passed == total {
        return Ok((RollupStatus::Verified, passed, total, String::new()));
    }
    let detail = if total == 0 {
        "done with no graders -- agent claim, unverified".to_owned()
    } else {
        let missing = total - passed - failed;
        format!("graders {passed}/{total} passed, {failed} failed, {missing} missing -- unverified")
    };
    Ok((RollupStatus::Accepted, passed, total, detail))
}

fn classify<S: LifecycleStore + GraderResultStore + TaskStore + ?Sized>(
    row: &TaskStatusRow,
    store: &S,
) -> Result<(RollupStatus, usize, usize, String), StoreError> {
    Ok(match row.state {
        TaskState::Done => return verification_evidence(store, &row.task_id),
        TaskState::InProgress => {
            let detail = row
                .latest_status
                .map_or_else(|| "active".to_owned(), |s| s.as_str().to_owned());
            (RollupStatus::InProgress, 0, 0, detail)
        }
        TaskState::AwaitingApproval => (
            RollupStatus::Blocked,
            0,
            0,
            "awaiting operator approval".to_owned(),
        ),
        TaskState::Interrupted => {
            let detail = if row.latest_error.is_empty() {
                "interrupted".to_owned()
            } else {
                row.latest_error.clone()
            };
            (RollupStatus::Blocked, 0, 0, detail)
        }
        TaskState::Retryable => (RollupStatus::Failed, 0, 0, row.latest_error.clone()),
        TaskState::Fresh => (RollupStatus::NotStarted, 0, 0, String::new()),
    })
}

pub fn build_rollup<S: LifecycleStore + GraderResultStore + TaskStore + ?Sized>(
    rows: &[TaskStatusRow],
    store: &S,
    reachability_holds: &BTreeMap<String, PrerequisiteReachabilityHold>,
) -> Result<Rollup, StoreError> {
    build_rollup_landed(rows, store, reachability_holds, &BTreeMap::new())
}

pub fn build_rollup_landed<S: LifecycleStore + GraderResultStore + TaskStore + ?Sized>(
    rows: &[TaskStatusRow],
    store: &S,
    reachability_holds: &BTreeMap<String, PrerequisiteReachabilityHold>,
    unlanded_holds: &BTreeMap<String, Vec<String>>,
) -> Result<Rollup, StoreError> {
    let mut classified = Vec::with_capacity(rows.len());
    let mut status_by_id: BTreeMap<&str, RollupStatus> = BTreeMap::new();
    for row in rows {
        let (status, passed, total, detail) = classify(row, store)?;
        classified.push((row, status, passed, total, detail));
        status_by_id.insert(&row.task_id, status);
    }

    let store_done = satisfied_prerequisites_from_store(rows, store)?;

    let mut phases: Vec<PhaseRollup> = Vec::new();
    let mut phase_index: BTreeMap<String, usize> = BTreeMap::new();
    let mut totals: Vec<(RollupStatus, usize)> = Vec::new();
    for (row, mut status, passed, total, mut detail) in classified {
        let mut unsatisfied: Vec<String> = Vec::new();
        if status == RollupStatus::NotStarted && !row.prerequisites.is_empty() {
            let unlanded = unlanded_holds.get(&row.task_id);
            let is_unlanded = |id: &str| unlanded.is_some_and(|ids| ids.iter().any(|u| u == id));
            let mut incomplete: Vec<String> = Vec::new();
            let mut waiting_on_landing: Vec<String> = Vec::new();
            for id in &row.prerequisites {
                if is_unlanded(id) {
                    unsatisfied.push(id.clone());
                    waiting_on_landing.push(id.clone());
                } else if !status_by_id.get(id.as_str()).is_some_and(|s| s.is_done())
                    && !store_done.contains(id.as_str())
                {
                    unsatisfied.push(id.clone());
                    incomplete.push(id.clone());
                }
            }
            if !unsatisfied.is_empty() {
                status = RollupStatus::BlockedByPrereq;
                let mut parts = Vec::new();
                if !incomplete.is_empty() {
                    parts.push(format!("waiting on: {}", incomplete.join(", ")));
                }
                if !waiting_on_landing.is_empty() {
                    parts.push(format!(
                        "waiting on landing: {}",
                        waiting_on_landing.join(", ")
                    ));
                }
                detail = parts.join("; ");
            }
        }
        if status == RollupStatus::NotStarted
            && let Some(hold) = reachability_holds.get(&row.task_id)
        {
            status = RollupStatus::BlockedByPrereq;
            unsatisfied = hold.held_by.clone();
            detail = format!(
                "prerequisite landed but not reachable; waiting on phase {} to merge: {}",
                hold.blocking_phase,
                hold.held_by.join(", ")
            );
        }
        let phase = phase_of(row);
        let idx = *phase_index.entry(phase.clone()).or_insert_with(|| {
            phases.push(PhaseRollup {
                name: phase.clone(),
                tasks: Vec::new(),
            });
            phases.len() - 1
        });
        match totals.iter_mut().find(|(s, _)| *s == status) {
            Some((_, n)) => *n += 1,
            None => totals.push((status, 1)),
        }
        phases[idx].tasks.push(TaskRollup {
            task_id: row.task_id.clone(),
            phase,
            status,
            passed_graders: passed,
            total_graders: total,
            prerequisites: row.prerequisites.clone(),
            unsatisfied_prerequisites: unsatisfied,
            detail,
        });
    }
    Ok(Rollup { phases, totals })
}

pub fn compute_rollup<S: LifecycleStore + GraderResultStore + TaskStore + ?Sized>(
    items: &[WorkItem],
    store: &S,
) -> Result<Rollup, StoreError> {
    let rows = status_rows_for_items(items, store)?;
    build_rollup(&rows, store, &BTreeMap::new())
}

fn detail_for(task: &TaskRollup) -> String {
    if task.status == RollupStatus::Verified {
        format!(
            "graders {}/{} passed",
            task.passed_graders, task.total_graders
        )
    } else {
        task.detail.clone()
    }
}

pub fn render_rollup_text(rollup: &Rollup) -> String {
    let mut lines =
        vec!["rollup -- status is derived from grader evidence, not self-reported".to_owned()];
    if rollup.phases.is_empty() {
        lines.push("(no tasks)".to_owned());
        return lines.join("\n");
    }
    let width = rollup
        .tasks()
        .map(|t| t.task_id.chars().count())
        .max()
        .unwrap_or(0);
    for phase in &rollup.phases {
        lines.push(String::new());
        lines.push(format!(
            "  {}  ({}/{} verified)",
            phase.name,
            phase.verified(),
            phase.tasks.len()
        ));
        for task in &phase.tasks {
            let detail = detail_for(task);
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!("  {detail}")
            };
            lines.push(format!(
                "    {:<STATUS_WIDTH$}  {:<width$}{suffix}",
                task.status.as_str(),
                task.task_id,
            ));
        }
    }
    lines.push(String::new());
    let ordered: Vec<String> = RollupStatus::ALL
        .iter()
        .filter_map(|status| {
            let count = rollup.total(*status);
            (count > 0).then(|| format!("{} {count}", status.as_str()))
        })
        .collect();
    let totals = if ordered.is_empty() {
        "(none)".to_owned()
    } else {
        ordered.join("  ")
    };
    lines.push(format!("  totals: {totals}"));
    lines.join("\n")
}

pub fn rollup_to_json(rollup: &Rollup) -> Value {
    let totals: serde_json::Map<String, Value> = rollup
        .totals
        .iter()
        .map(|(status, n)| (status.as_str().to_owned(), json!(n)))
        .collect();
    json!({
        "totals": totals,
        "phases": rollup.phases.iter().map(|phase| json!({
            "name": phase.name,
            "verified": phase.verified(),
            "task_count": phase.tasks.len(),
            "tasks": phase.tasks.iter().map(|task| json!({
                "task_id": task.task_id,
                "status": task.status.as_str(),
                "graders": {
                    "passed": task.passed_graders,
                    "total": task.total_graders,
                },
                "prerequisites": task.prerequisites,
                "unsatisfied_prerequisites": task.unsatisfied_prerequisites,
                "detail": task.detail,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use flywheel_core::lifecycle::{Attempt, Outcome};
    use flywheel_core::store::{AttemptStore, GraderResultRecord};
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_core::task::{CommandGrader, Grader, GraderType, Task};
    use serde_json::Map;
    use tempfile::TempDir;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 19, 0, 0, 0).unwrap()
    }

    fn task(task_id: &str) -> Task {
        let mut t = Task::new(
            format!("Goal {task_id}"),
            vec![Grader::Command(CommandGrader::new("true").unwrap())],
        );
        t.id = task_id.to_owned();
        t
    }

    fn item(task_id: &str, phase: &str, prerequisites: &[&str]) -> WorkItem {
        let mut item = WorkItem::new(task(task_id), format!("{phase}/{task_id}.json"))
            .with_prerequisites(prerequisites.iter().copied());
        item.local_path = Some(
            Path::new(".flywheel/tasks/active")
                .join(phase)
                .join(format!("{task_id}.json")),
        );
        item
    }

    fn lifecycle_through(task_id: &str, run_id: &str, path: &[(Status, &str)]) -> Lifecycle {
        let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
        for (status, error) in path {
            lc.transition_to(*status, error, Some(now())).unwrap();
        }
        lc
    }

    fn seed_done(store: &InMemoryStore, task_id: &str) -> String {
        seed_done_with_hash(store, task_id, String::new())
    }

    fn seed_done_with_hash(store: &InMemoryStore, task_id: &str, hash: String) -> String {
        let run_id = format!("run-{task_id}-ok");
        let mut lc = lifecycle_through(
            task_id,
            &run_id,
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Validating, ""),
                (Status::Done, ""),
            ],
        );
        lc.task_content_hash = hash;
        store.create_lifecycle(&lc).unwrap();
        run_id
    }

    fn attempt(run_id: &str, number: u32, outcome: Outcome) -> Attempt {
        let mut a = Attempt::new(number, now(), run_id);
        a.ended_at = Some(now());
        a.outcome = Some(outcome);
        a
    }

    fn grader(run_id: &str, number: u32, ordinal: u32, passed: bool) -> GraderResultRecord {
        GraderResultRecord {
            run_id: run_id.to_owned(),
            attempt_number: number,
            ordinal,
            grader_type: GraderType::Command,
            grader_spec: Map::new(),
            passed,
            duration_ms: 1,
            payload: Map::new(),
            ts: now(),
            grader_name: None,
            id: None,
        }
    }

    fn seed_verified(store: &InMemoryStore, task_id: &str, passed: bool) {
        let run_id = seed_done(store, task_id);
        store
            .save_attempt(&run_id, &attempt(&run_id, 1, Outcome::Succeeded), None)
            .unwrap();
        store
            .append_grader_result(&grader(&run_id, 1, 0, passed))
            .unwrap();
    }

    fn seed_running(store: &InMemoryStore, task_id: &str) {
        let lc = lifecycle_through(
            task_id,
            &format!("run-{task_id}-running"),
            &[(Status::Ready, ""), (Status::Running, "")],
        );
        store.create_lifecycle(&lc).unwrap();
    }

    fn seed_failed(store: &InMemoryStore, task_id: &str) {
        let lc = lifecycle_through(
            task_id,
            &format!("run-{task_id}-fail"),
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Failed, "boom"),
            ],
        );
        store.create_lifecycle(&lc).unwrap();
    }

    fn find<'a>(rollup: &'a Rollup, task_id: &str) -> &'a TaskRollup {
        rollup.tasks().find(|t| t.task_id == task_id).unwrap()
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_interrupted_run_newer_than_a_running_one_keeps_the_task_in_progress() {
        let running =
            lifecycle_through("t", "run-b", &[(Status::Ready, ""), (Status::Running, "")]);
        let interrupted = lifecycle_through("t", "run-a", &[(Status::Interrupted, "")]);
        let row = classify_lifecycles("t", &[interrupted, running]);
        assert_eq!(row.state, TaskState::InProgress);
        assert_eq!(row.latest_run_id.as_deref(), Some("run-a"));
    }

    #[test]
    fn done_with_graders_is_verified_not_accepted() {
        let store = InMemoryStore::new();
        seed_verified(&store, "graded", true);
        let rollup = compute_rollup(&[item("graded", "phase-x", &[])], &store).unwrap();
        let task = &rollup.phases[0].tasks[0];
        assert_eq!(task.status, RollupStatus::Verified);
        assert_eq!((task.passed_graders, task.total_graders), (1, 1));
    }

    #[test]
    fn done_without_graders_is_accepted_not_verified() {
        let store = InMemoryStore::new();
        seed_done(&store, "ungraded");
        let rollup = compute_rollup(&[item("ungraded", "phase-x", &[])], &store).unwrap();
        let task = &rollup.phases[0].tasks[0];
        assert_eq!(task.status, RollupStatus::Accepted);
        assert_eq!((task.passed_graders, task.total_graders), (0, 0));
    }

    #[test]
    fn done_with_a_red_grader_is_accepted_with_partial_evidence() {
        let store = InMemoryStore::new();
        seed_verified(&store, "red", false);
        let rollup = compute_rollup(&[item("red", "phase-x", &[])], &store).unwrap();
        let task = &rollup.phases[0].tasks[0];
        assert_eq!(task.status, RollupStatus::Accepted);
        assert_eq!((task.passed_graders, task.total_graders), (0, 1));
    }

    #[test]
    fn pinned_rollup_requires_every_grader_on_one_attempt() {
        let store = InMemoryStore::new();
        let mut pinned = task("graded");
        pinned
            .graders
            .push(Grader::Command(CommandGrader::new("check").unwrap()));
        let hash = store.save_task(&pinned, now()).unwrap();
        let run = seed_done_with_hash(&store, "graded", hash);
        let items = [item("graded", "p", &[])];
        let check = |passed: usize, failed: usize, missing: usize| {
            let rollup = compute_rollup(&items, &store).unwrap();
            let payload = rollup_to_json(&rollup);
            let row = &payload["phases"][0]["tasks"][0];
            assert_eq!(row["graders"], json!({"passed": passed, "total": 2}));
            assert_eq!(row["status"], "accepted");
            let detail = format!(
                "graders {passed}/2 passed, {failed} failed, {missing} missing -- unverified"
            );
            assert_eq!(row["detail"], detail);
            assert!(render_rollup_text(&rollup).contains(&detail));
        };
        for number in 1..=3 {
            store
                .save_attempt(&run, &attempt(&run, number, Outcome::Succeeded), None)
                .unwrap();
        }
        check(0, 0, 2);
        let append = |number, ordinal, passed| {
            store
                .append_grader_result(&grader(&run, number, ordinal, passed))
                .unwrap();
        };
        append(1, 1, true);
        append(2, 0, true);
        check(1, 0, 1);
        append(2, 0, true);
        append(2, 2, true);
        let mut wrong = grader(&run, 2, 1, true);
        wrong.grader_type = GraderType::Rubric;
        store.append_grader_result(&wrong).unwrap();
        check(1, 0, 1);
        append(2, 1, false);
        check(1, 1, 0);
        append(2, 1, true);
        let rollup = compute_rollup(&items, &store).unwrap();
        let row = find(&rollup, "graded");
        assert_eq!(row.status, RollupStatus::Verified);
        assert_eq!((row.passed_graders, row.total_graders), (2, 2));
    }

    #[test]
    fn only_legacy_runs_fall_back_to_receipts() {
        let store = InMemoryStore::new();
        for id in ["legacy", "empty", "missing"] {
            let mut definition = task(id);
            definition.graders.clear();
            let digest = store.save_task(&definition, now()).unwrap();
            let hash = match id {
                "legacy" => String::new(),
                "empty" => digest,
                _ => "unknown".to_owned(),
            };
            let run = seed_done_with_hash(&store, id, hash);
            store
                .save_attempt(&run, &attempt(&run, 1, Outcome::Succeeded), None)
                .unwrap();
            store
                .append_grader_result(&grader(&run, 1, 0, true))
                .unwrap();
            let rollup = compute_rollup(&[item(id, "p", &[])], &store).unwrap();
            let row = find(&rollup, id);
            if id == "legacy" {
                assert_eq!(row.status, RollupStatus::Verified);
            } else {
                assert_eq!(row.status, RollupStatus::Accepted);
                assert_eq!(row.total_graders, 0);
                assert!(row.detail.contains(if id == "empty" {
                    "no graders"
                } else {
                    "pinned task unavailable"
                }));
            }
        }
    }

    #[test]
    fn evidence_reads_the_latest_receipt_bearing_attempt() {
        let store = InMemoryStore::new();
        let run_id = seed_done(&store, "retried");
        for (n, outcome) in [
            (1, Outcome::ValidationFailed),
            (2, Outcome::Succeeded),
            (3, Outcome::Succeeded),
        ] {
            store
                .save_attempt(&run_id, &attempt(&run_id, n, outcome), None)
                .unwrap();
        }
        store
            .append_grader_result(&grader(&run_id, 1, 0, false))
            .unwrap();
        store
            .append_grader_result(&grader(&run_id, 2, 0, true))
            .unwrap();
        store
            .append_grader_result(&grader(&run_id, 2, 1, true))
            .unwrap();
        let rollup = compute_rollup(&[item("retried", "p", &[])], &store).unwrap();
        let task = find(&rollup, "retried");
        assert_eq!(task.status, RollupStatus::Verified);
        assert_eq!((task.passed_graders, task.total_graders), (2, 2));
    }

    #[test]
    fn running_failed_and_fresh_classification() {
        let store = InMemoryStore::new();
        seed_running(&store, "active");
        seed_failed(&store, "broken");
        let rollup = compute_rollup(
            &[
                item("active", "phase-x", &[]),
                item("broken", "phase-x", &[]),
                item("fresh", "phase-x", &[]),
            ],
            &store,
        )
        .unwrap();
        assert_eq!(find(&rollup, "active").status, RollupStatus::InProgress);
        assert_eq!(find(&rollup, "active").detail, "running");
        assert_eq!(find(&rollup, "broken").status, RollupStatus::Failed);
        assert_eq!(find(&rollup, "broken").detail, "boom");
        assert_eq!(find(&rollup, "fresh").status, RollupStatus::NotStarted);
    }

    #[test]
    fn interrupted_and_awaiting_approval_are_blocked() {
        let store = InMemoryStore::new();
        let paused = lifecycle_through(
            "g",
            "run-g",
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Interrupted, ""),
            ],
        );
        store.create_lifecycle(&paused).unwrap();
        let gated = lifecycle_through(
            "h",
            "run-h",
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Validating, ""),
                (Status::AwaitingApproval, ""),
            ],
        );
        store.create_lifecycle(&gated).unwrap();
        let rollup = compute_rollup(&[item("g", "p", &[]), item("h", "p", &[])], &store).unwrap();
        assert_eq!(find(&rollup, "g").status, RollupStatus::Blocked);
        assert_eq!(find(&rollup, "g").detail, "interrupted");
        assert_eq!(find(&rollup, "h").status, RollupStatus::Blocked);
        assert_eq!(find(&rollup, "h").detail, "awaiting operator approval");
    }

    #[test]
    fn internal_error_and_failed_validation_are_retryable_and_done_wins() {
        let store = InMemoryStore::new();
        let strand = lifecycle_through(
            "s",
            "run-s",
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::InternalError, "worker died"),
            ],
        );
        store.create_lifecycle(&strand).unwrap();
        seed_done(&store, "d");
        seed_failed(&store, "d");
        let rows =
            status_rows_for_items(&[item("s", "p", &[]), item("d", "p", &[])], &store).unwrap();
        assert_eq!(rows[0].state, TaskState::Retryable);
        assert_eq!(rows[0].latest_error, "worker died");
        assert_eq!(rows[0].latest_status, Some(Status::InternalError));
        assert_eq!(rows[1].state, TaskState::Done);
        assert_eq!(rows[1].latest_run_id.as_deref(), Some("run-d-fail"));
        assert_eq!(rows[1].task_file, item("d", "p", &[]).local_path);
    }

    #[test]
    fn batched_classification_matches_per_task_reads_on_sqlite() {
        use flywheel_core::store_sqlite::SqliteStore;
        type Run<'a> = (&'a str, &'a str, &'a [(Status, &'a str)]);
        let dir = TempDir::new().unwrap();
        let store = SqliteStore::open(dir.path().join("flywheel.db")).unwrap();
        let runs: [Run; 6] = [
            (
                "done-then-failed",
                "r1",
                &[
                    (Status::Ready, ""),
                    (Status::Running, ""),
                    (Status::Validating, ""),
                    (Status::Done, ""),
                ],
            ),
            (
                "done-then-failed",
                "r2",
                &[
                    (Status::Ready, ""),
                    (Status::Running, ""),
                    (Status::Failed, "late"),
                ],
            ),
            (
                "retryable",
                "r3",
                &[
                    (Status::Ready, ""),
                    (Status::Running, ""),
                    (Status::Failed, "boom"),
                ],
            ),
            (
                "in-progress",
                "r4",
                &[(Status::Ready, ""), (Status::Running, "")],
            ),
            (
                "interrupted",
                "r5",
                &[
                    (Status::Ready, ""),
                    (Status::Running, ""),
                    (Status::Interrupted, ""),
                ],
            ),
            ("not-listed", "r6", &[(Status::Ready, "")]),
        ];
        for (task_id, run_id, path) in runs {
            store
                .create_lifecycle(&lifecycle_through(task_id, run_id, path))
                .unwrap();
        }
        let items = [
            item("fresh", "p", &[]),
            item("done-then-failed", "p", &[]),
            item("retryable", "p", &["done-then-failed"]),
            item("in-progress", "q", &[]),
            item("interrupted", "q", &["retryable", "fresh"]),
            item("retryable", "q", &[]),
        ];
        let batched = status_rows_for_items(&items, &store).unwrap();
        let per_task: Vec<TaskStatusRow> = items
            .iter()
            .map(|item| {
                let mut row = task_state(&store, &item.task.id).unwrap();
                row.task_file = item.local_path.clone();
                row.prerequisites = item.prerequisites.clone();
                row.source_ref = item.source_ref.clone();
                row
            })
            .collect();
        assert_eq!(batched, per_task);
        let states: Vec<TaskState> = batched.iter().map(|row| row.state).collect();
        assert_eq!(
            states,
            [
                TaskState::Fresh,
                TaskState::Done,
                TaskState::Retryable,
                TaskState::InProgress,
                TaskState::Interrupted,
                TaskState::Retryable,
            ]
        );
        assert!(status_rows_for_items(&[], &store).unwrap().is_empty());
    }

    #[test]
    fn unlisted_prerequisites_resolve_against_sqlite_in_one_read() {
        use flywheel_core::store_sqlite::SqliteStore;
        let dir = TempDir::new().unwrap();
        let store = SqliteStore::open(dir.path().join("flywheel.db")).unwrap();
        let done = [
            (Status::Ready, ""),
            (Status::Running, ""),
            (Status::Validating, ""),
            (Status::Done, ""),
        ];
        store
            .create_lifecycle(&lifecycle_through("gone-done", "r1", &done))
            .unwrap();
        store
            .create_lifecycle(&lifecycle_through(
                "gone-failed",
                "r2",
                &[
                    (Status::Ready, ""),
                    (Status::Running, ""),
                    (Status::Failed, "x"),
                ],
            ))
            .unwrap();
        let rows = status_rows_for_items(
            &[item(
                "dependent",
                "p",
                &["gone-done", "gone-failed", "gone-missing"],
            )],
            &store,
        )
        .unwrap();
        assert_eq!(
            satisfied_prerequisites_from_store(&rows, &store).unwrap(),
            BTreeSet::from(["gone-done".to_owned()])
        );
    }

    #[test]
    fn unsatisfied_prerequisite_blocks_a_fresh_task() {
        let store = InMemoryStore::new();
        seed_failed(&store, "dep");
        let rollup = compute_rollup(
            &[item("dep", "p", &[]), item("dependent", "p", &["dep"])],
            &store,
        )
        .unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::BlockedByPrereq);
        assert_eq!(dependent.unsatisfied_prerequisites, strs(&["dep"]));
        assert_eq!(dependent.detail, "waiting on: dep");
    }

    #[test]
    fn satisfied_prerequisite_leaves_dependent_ready() {
        let store = InMemoryStore::new();
        seed_verified(&store, "dep", true);
        let rollup = compute_rollup(
            &[item("dep", "p", &[]), item("dependent", "p", &["dep"])],
            &store,
        )
        .unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::NotStarted);
        assert!(dependent.unsatisfied_prerequisites.is_empty());
    }

    #[test]
    fn accepted_prerequisite_counts_as_done() {
        let store = InMemoryStore::new();
        seed_done(&store, "dep");
        let rollup = compute_rollup(
            &[item("dep", "p", &[]), item("dependent", "p", &["dep"])],
            &store,
        )
        .unwrap();
        assert_eq!(find(&rollup, "dependent").status, RollupStatus::NotStarted);
    }

    #[test]
    fn unlisted_store_done_prereq_unblocks_dependent() {
        let store = InMemoryStore::new();
        seed_done(&store, "A");
        let rollup = compute_rollup(&[item("dependent", "p", &["A"])], &store).unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::NotStarted);
        assert!(dependent.unsatisfied_prerequisites.is_empty());
    }

    #[test]
    fn unlisted_prereq_only_failed_keeps_dependent_blocked() {
        let store = InMemoryStore::new();
        seed_failed(&store, "A");
        let rollup = compute_rollup(&[item("dependent", "p", &["A"])], &store).unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::BlockedByPrereq);
        assert_eq!(dependent.unsatisfied_prerequisites, strs(&["A"]));
        assert!(dependent.detail.contains('A'));
    }

    #[test]
    fn unlisted_prereq_with_no_lifecycle_keeps_dependent_blocked() {
        let store = InMemoryStore::new();
        let rollup = compute_rollup(&[item("dependent", "p", &["A"])], &store).unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::BlockedByPrereq);
        assert_eq!(dependent.unsatisfied_prerequisites, strs(&["A"]));
    }

    #[test]
    fn mixed_unlisted_prereqs_list_only_the_missing_id() {
        let store = InMemoryStore::new();
        seed_done(&store, "A");
        let rollup = compute_rollup(&[item("dependent", "p", &["A", "B"])], &store).unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::BlockedByPrereq);
        assert_eq!(dependent.unsatisfied_prerequisites, strs(&["B"]));
        assert_eq!(dependent.detail, "waiting on: B");
    }

    #[test]
    fn all_unlisted_prereqs_store_done_reports_not_started() {
        let store = InMemoryStore::new();
        seed_done(&store, "A");
        seed_done(&store, "B");
        let rollup = compute_rollup(&[item("dependent", "p", &["A", "B"])], &store).unwrap();
        let dependent = find(&rollup, "dependent");
        assert_eq!(dependent.status, RollupStatus::NotStarted);
        assert!(dependent.unsatisfied_prerequisites.is_empty());
    }

    #[test]
    fn archived_task_file_satisfies_an_unlisted_prereq() {
        let dir = TempDir::new().unwrap();
        let tasks = dir.path().join("tasks");
        let archived = tasks.join("archive").join("00-old");
        std::fs::create_dir_all(&archived).unwrap();
        std::fs::write(archived.join("old.json"), "{}").unwrap();
        let active = tasks.join("active").join("10-new");
        std::fs::create_dir_all(&active).unwrap();
        let mut dependent = WorkItem::new(task("dependent"), "10-new/dependent.json")
            .with_prerequisites(["old", "gone"]);
        dependent.local_path = Some(active.join("dependent.json"));
        let store = InMemoryStore::new();
        let rows = status_rows_for_items(&[dependent], &store).unwrap();
        let satisfied = satisfied_prerequisites_from_store(&rows, &store).unwrap();
        assert_eq!(satisfied, BTreeSet::from(["old".to_owned()]));
        let rollup = build_rollup(&rows, &store, &BTreeMap::new()).unwrap();
        assert_eq!(
            find(&rollup, "dependent").unsatisfied_prerequisites,
            strs(&["gone"])
        );
    }

    #[test]
    fn reachability_hold_blocks_an_otherwise_ready_dependent() {
        let store = InMemoryStore::new();
        seed_verified(&store, "dep", true);
        seed_failed(&store, "other");
        let rows = status_rows_for_items(
            &[
                item("dep", "p1", &[]),
                item("ready", "p2", &["dep"]),
                item("still-blocked", "p2", &["other"]),
            ],
            &store,
        )
        .unwrap();
        let holds = BTreeMap::from([
            (
                "ready".to_owned(),
                PrerequisiteReachabilityHold {
                    task_id: "ready".to_owned(),
                    blocking_phase: "p1".to_owned(),
                    held_by: strs(&["dep"]),
                },
            ),
            (
                "still-blocked".to_owned(),
                PrerequisiteReachabilityHold {
                    task_id: "still-blocked".to_owned(),
                    blocking_phase: "p1".to_owned(),
                    held_by: strs(&["other"]),
                },
            ),
        ]);
        let rollup = build_rollup(&rows, &store, &holds).unwrap();
        let held = find(&rollup, "ready");
        assert_eq!(held.status, RollupStatus::BlockedByPrereq);
        assert_eq!(held.unsatisfied_prerequisites, strs(&["dep"]));
        assert_eq!(
            held.detail,
            "prerequisite landed but not reachable; waiting on phase p1 to merge: dep"
        );
        assert_eq!(find(&rollup, "still-blocked").detail, "waiting on: other");
    }

    #[test]
    fn phase_grouping_and_totals() {
        let store = InMemoryStore::new();
        seed_verified(&store, "a", true);
        seed_running(&store, "b");
        let rollup = compute_rollup(
            &[
                item("a", "phase-1", &[]),
                item("b", "phase-1", &[]),
                item("c", "phase-2", &[]),
            ],
            &store,
        )
        .unwrap();
        let names: Vec<&str> = rollup.phases.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["phase-1", "phase-2"]);
        assert_eq!(rollup.phases[0].verified(), 1);
        assert_eq!(
            rollup.totals,
            vec![
                (RollupStatus::Verified, 1),
                (RollupStatus::InProgress, 1),
                (RollupStatus::NotStarted, 1),
            ]
        );
        assert_eq!(rollup.total(RollupStatus::Failed), 0);
    }

    #[test]
    fn external_items_group_under_their_source_ref() {
        let store = InMemoryStore::new();
        let external = WorkItem::new(task("ext"), "octo/widgets#7");
        let nameless = WorkItem::new(task("anon"), "");
        let rollup = compute_rollup(&[external, nameless], &store).unwrap();
        let names: Vec<&str> = rollup.phases.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["octo/widgets#7", "external"]);
    }

    #[test]
    fn json_shape_is_evidence_first() {
        let store = InMemoryStore::new();
        seed_verified(&store, "a", true);
        let rollup = compute_rollup(&[item("a", "phase-1", &[])], &store).unwrap();
        let payload = rollup_to_json(&rollup);
        assert_eq!(payload["totals"], json!({"verified": 1}));
        let phase = &payload["phases"][0];
        assert_eq!(phase["name"], "phase-1");
        assert_eq!(phase["verified"], 1);
        assert_eq!(
            phase["tasks"][0],
            json!({
                "task_id": "a",
                "status": "verified",
                "graders": {"passed": 1, "total": 1},
                "prerequisites": [],
                "unsatisfied_prerequisites": [],
                "detail": "",
            })
        );
    }

    #[test]
    fn empty_rollup_renders_cleanly() {
        let store = InMemoryStore::new();
        let rollup = compute_rollup(&[], &store).unwrap();
        assert!(rollup.phases.is_empty());
        assert!(rollup.totals.is_empty());
        assert_eq!(
            render_rollup_text(&rollup),
            "rollup -- status is derived from grader evidence, not self-reported\n(no tasks)"
        );
        assert_eq!(
            serde_json::to_string_pretty(&rollup_to_json(&rollup)).unwrap(),
            "{\n  \"totals\": {},\n  \"phases\": []\n}"
        );
    }

    fn fixture_rollup() -> Rollup {
        let store = InMemoryStore::new();
        let rid = seed_done(&store, "a");
        store
            .save_attempt(&rid, &attempt(&rid, 1, Outcome::ValidationFailed), None)
            .unwrap();
        store
            .save_attempt(&rid, &attempt(&rid, 2, Outcome::Succeeded), None)
            .unwrap();
        store
            .append_grader_result(&grader(&rid, 1, 0, false))
            .unwrap();
        store
            .append_grader_result(&grader(&rid, 2, 0, true))
            .unwrap();
        store
            .append_grader_result(&grader(&rid, 2, 1, true))
            .unwrap();
        seed_done(&store, "b");
        seed_running(&store, "c");
        seed_failed(&store, "d");
        let paused = lifecycle_through(
            "g",
            "run-g",
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Interrupted, "paused"),
            ],
        );
        store.create_lifecycle(&paused).unwrap();
        let gated = lifecycle_through(
            "h",
            "run-h",
            &[
                (Status::Ready, ""),
                (Status::Running, ""),
                (Status::Validating, ""),
                (Status::AwaitingApproval, ""),
            ],
        );
        store.create_lifecycle(&gated).unwrap();
        let rid = seed_done(&store, "i");
        store
            .save_attempt(&rid, &attempt(&rid, 1, Outcome::Succeeded), None)
            .unwrap();
        store
            .append_grader_result(&grader(&rid, 1, 0, true))
            .unwrap();
        store
            .append_grader_result(&grader(&rid, 1, 1, false))
            .unwrap();
        seed_done(&store, "z");
        let items = vec![
            item("a", "p1", &[]),
            item("b", "p1", &[]),
            item("c", "p1", &[]),
            item("d", "p2", &[]),
            item("e", "p2", &["d", "z", "missing"]),
            item("f-long-task-id", "p2", &["z"]),
            item("g", "p2", &[]),
            item("h", "p2", &[]),
            item("i", "p1", &[]),
            WorkItem::new(task("ext"), "octo/widgets#7"),
        ];
        compute_rollup(&items, &store).unwrap()
    }

    #[test]
    fn render_text_matches_golden_byte_for_byte() {
        let expected = "\
rollup -- status is derived from grader evidence, not self-reported

  p1  (1/4 verified)
    verified           a               graders 2/2 passed
    accepted           b               done with no graders -- agent claim, unverified
    in_progress        c               running
    accepted           i               graders 1/2 passed, 1 failed, 0 missing -- unverified

  p2  (0/5 verified)
    failed             d               boom
    blocked_by_prereq  e               waiting on: d, missing
    not_started        f-long-task-id
    blocked            g               paused
    blocked            h               awaiting operator approval

  octo/widgets#7  (0/1 verified)
    not_started        ext           \n
  totals: verified 1  accepted 2  in_progress 1  blocked 2  failed 1  blocked_by_prereq 1  not_started 2";
        let text = render_rollup_text(&fixture_rollup());
        assert_eq!(text, expected);
        assert!(text.is_ascii());
    }

    #[test]
    fn render_json_matches_golden_byte_for_byte() {
        let expected = r#"{
  "totals": {
    "verified": 1,
    "accepted": 2,
    "in_progress": 1,
    "failed": 1,
    "blocked_by_prereq": 1,
    "not_started": 2,
    "blocked": 2
  },
  "phases": [
    {
      "name": "p1",
      "verified": 1,
      "task_count": 4,
      "tasks": [
        {
          "task_id": "a",
          "status": "verified",
          "graders": {
            "passed": 2,
            "total": 2
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": ""
        },
        {
          "task_id": "b",
          "status": "accepted",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "done with no graders -- agent claim, unverified"
        },
        {
          "task_id": "c",
          "status": "in_progress",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "running"
        },
        {
          "task_id": "i",
          "status": "accepted",
          "graders": {
            "passed": 1,
            "total": 2
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "graders 1/2 passed, 1 failed, 0 missing -- unverified"
        }
      ]
    },
    {
      "name": "p2",
      "verified": 0,
      "task_count": 5,
      "tasks": [
        {
          "task_id": "d",
          "status": "failed",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "boom"
        },
        {
          "task_id": "e",
          "status": "blocked_by_prereq",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [
            "d",
            "z",
            "missing"
          ],
          "unsatisfied_prerequisites": [
            "d",
            "missing"
          ],
          "detail": "waiting on: d, missing"
        },
        {
          "task_id": "f-long-task-id",
          "status": "not_started",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [
            "z"
          ],
          "unsatisfied_prerequisites": [],
          "detail": ""
        },
        {
          "task_id": "g",
          "status": "blocked",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "paused"
        },
        {
          "task_id": "h",
          "status": "blocked",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": "awaiting operator approval"
        }
      ]
    },
    {
      "name": "octo/widgets#7",
      "verified": 0,
      "task_count": 1,
      "tasks": [
        {
          "task_id": "ext",
          "status": "not_started",
          "graders": {
            "passed": 0,
            "total": 0
          },
          "prerequisites": [],
          "unsatisfied_prerequisites": [],
          "detail": ""
        }
      ]
    }
  ]
}"#;
        let json = serde_json::to_string_pretty(&rollup_to_json(&fixture_rollup())).unwrap();
        assert_eq!(json, expected);
    }
}
