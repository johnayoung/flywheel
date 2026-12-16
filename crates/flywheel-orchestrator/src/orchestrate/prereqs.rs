use crate::claims::{ClaimStore, ClaimStoreError, RESOLUTION_ATTRIBUTIONS, STOP_RESOLVED};
use crate::rollup::{PrerequisiteReachabilityHold, TaskState, TaskStatusRow};
use chrono::{DateTime, Utc};
use flywheel_core::events::{DomainEventKind, DomainEventPayload};
use flywheel_core::lifecycle::Status;
use flywheel_core::store::{HarnessStore, LifecycleFilter, LifecycleStore, StoreError};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Command;

pub const DEFAULT_MAX_TURNS: u32 = 500;
pub const DEFAULT_MAX_RETRIES: u32 = 1;

pub const STRANDED_STATUSES: [Status; 2] = [Status::Running, Status::Validating];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestLifecycleRow {
    pub run_id: String,
    pub status: Status,
    pub error: String,
    pub blocked_requires_json: Option<String>,
    pub awaiting_manual_ordinal: Option<u32>,
}

pub fn latest_lifecycle_row<S: LifecycleStore + ?Sized>(
    store: &S,
    task_id: &str,
) -> Result<Option<LatestLifecycleRow>, StoreError> {
    let lifecycles = store.list_lifecycles(&LifecycleFilter::default().with_task_id(task_id))?;
    Ok(lifecycles.into_iter().next().map(|lc| LatestLifecycleRow {
        run_id: lc.run_id,
        status: lc.status,
        error: lc.error,
        blocked_requires_json: lc.blocked_requires_json,
        awaiting_manual_ordinal: lc.awaiting_manual_ordinal,
    }))
}

pub fn stranded_run_ids<S: LifecycleStore + ?Sized>(
    store: &S,
    task_id: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let mut filter = LifecycleFilter::default().with_statuses(STRANDED_STATUSES);
    if let Some(task_id) = task_id {
        filter = filter.with_task_id(task_id);
    }
    let lifecycles = store.list_lifecycles(&filter)?;
    Ok(lifecycles.into_iter().rev().map(|lc| lc.run_id).collect())
}

pub fn seeded_run_ids<S: LifecycleStore + ?Sized>(store: &S) -> Result<Vec<String>, StoreError> {
    let filter = LifecycleFilter::default().with_statuses([Status::Pending]);
    let lifecycles = store.list_lifecycles(&filter)?;
    Ok(lifecycles.into_iter().rev().map(|lc| lc.run_id).collect())
}

#[derive(Debug, thiserror::Error)]
pub enum LandingRecordError {
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Claims(#[from] ClaimStoreError),
}

impl From<LandingRecordError> for super::OrchestrateError {
    fn from(err: LandingRecordError) -> Self {
        match err {
            LandingRecordError::Store(err) => Self::Store(err),
            LandingRecordError::Claims(err) => Self::Claims(err),
        }
    }
}

impl From<LandingRecordError> for super::ScopeError {
    fn from(err: LandingRecordError) -> Self {
        match err {
            LandingRecordError::Store(err) => Self::Store(err),
            LandingRecordError::Claims(err) => Self::Claims(err),
        }
    }
}

impl From<LandingRecordError> for crate::workflow::WorkflowError {
    fn from(err: LandingRecordError) -> Self {
        match err {
            LandingRecordError::Store(err) => Self::Store(err),
            LandingRecordError::Claims(err) => Self::Claims(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlandedPrerequisite {
    pub task_id: String,
    pub run_id: String,
    pub park_kind: String,
}

impl UnlandedPrerequisite {
    pub fn in_flight(&self) -> bool {
        self.park_kind.is_empty()
    }

    pub fn describe(&self) -> String {
        if self.in_flight() {
            format!("{} (landing in progress)", self.task_id)
        } else {
            format!(
                "{} (park kind {}; run `fw reland {}`)",
                self.task_id, self.park_kind, self.task_id
            )
        }
    }
}

pub fn resolved_since_latest_park(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    task_id: &str,
    run_id: &str,
) -> Result<bool, LandingRecordError> {
    let Some(resolved_at) = claims
        .list_subject_stop_events(task_id)?
        .into_iter()
        .filter(|event| {
            event.kind == STOP_RESOLVED
                && RESOLUTION_ATTRIBUTIONS.contains(&event.attribution.as_str())
        })
        .map(|event| event.occurred_at)
        .next_back()
    else {
        return Ok(false);
    };
    Ok(control
        .latest_domain_event_of_kind(run_id, DomainEventKind::LandingParked)?
        .is_some_and(|park| park.ts <= resolved_at))
}

pub fn unlanded_prerequisite(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    task_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<UnlandedPrerequisite>, LandingRecordError> {
    let Some(done) = control
        .list_lifecycles(
            &LifecycleFilter::default()
                .with_task_id(task_id)
                .with_statuses([Status::Done]),
        )?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let run_id = done.run_id;
    if control
        .latest_domain_event_of_kind(&run_id, DomainEventKind::Landed)?
        .is_some()
    {
        return Ok(None);
    }
    if let Some(park) =
        control.latest_domain_event_of_kind(&run_id, DomainEventKind::LandingParked)?
    {
        if resolved_since_latest_park(control, claims, task_id, &run_id)? {
            return Ok(None);
        }
        let park_kind = match park.payload {
            DomainEventPayload::LandingParked(parked) if !parked.park_kind.is_empty() => {
                parked.park_kind
            }
            _ => "unknown".to_owned(),
        };
        return Ok(Some(UnlandedPrerequisite {
            task_id: task_id.to_owned(),
            run_id,
            park_kind,
        }));
    }
    let mid_landing = claims
        .load_claim(task_id)?
        .is_some_and(|claim| claim.lease_expires_at > now);
    Ok(mid_landing.then(|| UnlandedPrerequisite {
        task_id: task_id.to_owned(),
        run_id,
        park_kind: String::new(),
    }))
}

pub fn unlanded_prerequisites_of(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    rows: &[TaskStatusRow],
    prerequisites: &[String],
    now: DateTime<Utc>,
) -> Result<Vec<UnlandedPrerequisite>, LandingRecordError> {
    let mut unlanded = Vec::new();
    for prereq in prerequisites {
        let listed_done = rows
            .iter()
            .any(|row| &row.task_id == prereq && row.state == TaskState::Done);
        if !listed_done {
            continue;
        }
        if let Some(hold) = unlanded_prerequisite(control, claims, prereq, now)? {
            unlanded.push(hold);
        }
    }
    Ok(unlanded)
}

pub fn unlanded_prerequisite_holds(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    rows: &[TaskStatusRow],
    now: DateTime<Utc>,
) -> Result<BTreeMap<String, Vec<UnlandedPrerequisite>>, LandingRecordError> {
    let state_by_id: HashMap<&str, TaskState> = rows
        .iter()
        .map(|row| (row.task_id.as_str(), row.state))
        .collect();
    let mut verdicts: HashMap<String, Option<UnlandedPrerequisite>> = HashMap::new();
    let mut holds = BTreeMap::new();
    for row in rows {
        if row.state == TaskState::Done {
            continue;
        }
        let mut unlanded = Vec::new();
        for prereq in &row.prerequisites {
            if state_by_id.get(prereq.as_str()) != Some(&TaskState::Done) {
                continue;
            }
            let verdict = match verdicts.get(prereq) {
                Some(verdict) => verdict.clone(),
                None => {
                    let verdict = unlanded_prerequisite(control, claims, prereq, now)?;
                    verdicts.insert(prereq.clone(), verdict.clone());
                    verdict
                }
            };
            if let Some(hold) = verdict {
                unlanded.push(hold);
            }
        }
        if !unlanded.is_empty() {
            holds.insert(row.task_id.clone(), unlanded);
        }
    }
    Ok(holds)
}

fn git_capture(repo_root: &Path, args: &[&str]) -> (i32, String) {
    match Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
    {
        Ok(output) => (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ),
        Err(_) => (-1, String::new()),
    }
}

fn phase_of_row(row: &TaskStatusRow) -> String {
    row.task_file
        .as_deref()
        .and_then(|path| path.parent())
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn phase_branches_present(repo_root: &Path) -> bool {
    let (rc, out) = git_capture(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/flywheel/phase/",
        ],
    );
    rc == 0 && !out.trim().is_empty()
}

fn resolve_phase_branch_tip(repo_root: &Path, phase_branch: &str) -> Option<String> {
    let reference = format!("refs/heads/{phase_branch}");
    let (rc, out) = git_capture(repo_root, &["rev-parse", "--verify", "--quiet", &reference]);
    if rc != 0 {
        return None;
    }
    let tip = out.trim();
    (!tip.is_empty()).then(|| tip.to_owned())
}

fn is_ancestor(repo_root: &Path, ancestor: &str, rev: &str) -> bool {
    let (rc, _) = git_capture(repo_root, &["merge-base", "--is-ancestor", ancestor, rev]);
    rc == 0
}

pub fn reachability_held_prerequisites(
    rows: &[TaskStatusRow],
    repo_root: Option<&Path>,
    true_base: Option<&str>,
) -> BTreeMap<String, PrerequisiteReachabilityHold> {
    let (Some(root), Some(base)) = (repo_root, true_base) else {
        return BTreeMap::new();
    };
    if rows.is_empty() || !phase_branches_present(root) {
        return BTreeMap::new();
    }
    let phase_by_id: HashMap<&str, String> = rows
        .iter()
        .map(|row| (row.task_id.as_str(), phase_of_row(row)))
        .collect();
    let state_by_id: HashMap<&str, TaskState> = rows
        .iter()
        .map(|row| (row.task_id.as_str(), row.state))
        .collect();
    let mut tip_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut ancestor_cache: HashMap<String, bool> = HashMap::new();

    let mut holds = BTreeMap::new();
    for row in rows {
        let dep_phase = &phase_by_id[row.task_id.as_str()];
        if dep_phase.is_empty() {
            continue;
        }
        let mut held_by: Vec<String> = Vec::new();
        let mut blocking_phase = String::new();
        for prereq_id in &row.prerequisites {
            let Some(prereq_phase) = phase_by_id.get(prereq_id.as_str()) else {
                continue;
            };
            if prereq_phase.is_empty() || prereq_phase == dep_phase {
                continue;
            }
            if state_by_id.get(prereq_id.as_str()) != Some(&TaskState::Done) {
                continue;
            }
            let tip = tip_cache
                .entry(prereq_phase.clone())
                .or_insert_with(|| {
                    resolve_phase_branch_tip(root, &format!("flywheel/phase/{prereq_phase}"))
                })
                .clone();
            let Some(tip) = tip else {
                continue;
            };
            let reachable = *ancestor_cache
                .entry(tip.clone())
                .or_insert_with(|| is_ancestor(root, &tip, base));
            if reachable {
                continue;
            }
            held_by.push(prereq_id.clone());
            if blocking_phase.is_empty() {
                blocking_phase = prereq_phase.clone();
            }
        }
        if !held_by.is_empty() {
            holds.insert(
                row.task_id.clone(),
                PrerequisiteReachabilityHold {
                    task_id: row.task_id.clone(),
                    blocking_phase,
                    held_by,
                },
            );
        }
    }
    holds
}
