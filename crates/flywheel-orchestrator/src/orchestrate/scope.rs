use super::prereqs::{
    UnlandedPrerequisite, reachability_held_prerequisites, unlanded_prerequisites_of,
};
use crate::claims::{
    ClaimStore, ClaimStoreError, RESOLUTION_ATTRIBUTION_PROBE, RESOLUTION_ATTRIBUTION_RELAND,
    RESOLUTION_ATTRIBUTIONS, STOP_PREPARE_SKIP, STOP_RESOLVED,
};
use crate::rollup::{TaskState, TaskStatusRow, status_rows_for_items, task_state};
use crate::sources::{WorkItem, WorkSource, WorkSourceError};
use crate::work_graph::WorkGraph;
use chrono::{DateTime, Utc};
use flywheel_core::events::{DomainEventKind, DomainEventPayload};
use flywheel_core::lifecycle::Status;
use flywheel_core::store::{HarnessStore, LifecycleFilter, StoreError};
use flywheel_core::validation::validate_task;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskScope {
    ids: BTreeSet<String>,
    since: DateTime<Utc>,
}

impl TaskScope {
    pub fn new(ids: impl IntoIterator<Item = String>, since: DateTime<Utc>) -> Self {
        Self {
            ids: ids.into_iter().collect(),
            since,
        }
    }

    pub fn contains(&self, task_id: &str) -> bool {
        self.ids.contains(task_id)
    }

    pub fn ids(&self) -> &BTreeSet<String> {
        &self.ids
    }

    pub fn since(&self) -> DateTime<Utc> {
        self.since
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

pub(crate) fn in_scope(scope: Option<&TaskScope>, task_id: &str) -> bool {
    scope.is_none_or(|scope| scope.contains(task_id))
}

pub const PREPARE_SKIPS_TO_SETTLE: usize = 3;

#[derive(Clone, Copy, Default)]
pub struct ScopeEnv<'a> {
    pub repo_root: Option<&'a Path>,
    pub true_base: Option<&'a str>,
    pub claims: Option<&'a dyn ClaimStore>,
    pub pause_account: Option<&'a str>,
    pub now: Option<DateTime<Utc>>,
}

pub(crate) fn failed_under_scope(
    control: &dyn HarnessStore,
    row: &TaskStatusRow,
    scope: &TaskScope,
) -> Result<bool, StoreError> {
    if row.state != TaskState::Retryable {
        return Ok(false);
    }
    let Some(run_id) = &row.latest_run_id else {
        return Ok(false);
    };
    let Some(lifecycle) = control.load_lifecycle(run_id)? else {
        return Ok(false);
    };
    Ok(lifecycle
        .timestamps
        .get(&lifecycle.status)
        .is_some_and(|at| *at >= scope.since))
}

#[derive(Debug, Clone, Default)]
pub struct ScopeRequest {
    pub tasks: Vec<String>,
    pub with_prerequisites: bool,
    pub worker_capabilities: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmetPrerequisite {
    pub task_id: String,
    pub prerequisite: String,
    pub state: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("no task given")]
    Empty,
    #[error("unknown task {}: the work source does not list {} and the store never finished {}", .0.join(", "), if .0.len() == 1 { "it" } else { "them" }, if .0.len() == 1 { "it" } else { "them" })]
    Unknown(Vec<String>),
    #[error("{}", render_unmet(.0))]
    UnmetPrerequisites(Vec<UnmetPrerequisite>),
    #[error("{}", render_unrunnable(.0))]
    Unrunnable(Vec<(String, String)>),
    #[error("{}", render_held(.0))]
    Held(Vec<(String, String)>),
    #[error("{}", render_unlanded(.0))]
    UnlandedPrerequisites(Vec<(String, Vec<UnlandedPrerequisite>)>),
    #[error("reading the store: {0}")]
    Store(#[from] StoreError),
    #[error("reading the orchestrator store: {0}")]
    Claims(#[from] ClaimStoreError),
    #[error("listing the work source: {0}")]
    Source(#[from] WorkSourceError),
}

fn render_unmet(unmet: &[UnmetPrerequisite]) -> String {
    let mut by_task: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for u in unmet {
        by_task
            .entry(u.task_id.as_str())
            .or_default()
            .push(format!("{} ({})", u.prerequisite, u.state));
    }
    by_task
        .into_iter()
        .map(|(task, prereqs)| {
            format!(
                "task {task} waits on unmet prerequisite{} {}",
                if prereqs.len() == 1 { "" } else { "s" },
                prereqs.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn render_unlanded(tasks: &[(String, Vec<UnlandedPrerequisite>)]) -> String {
    tasks
        .iter()
        .map(|(task, unlanded)| {
            let names: Vec<String> = unlanded
                .iter()
                .map(UnlandedPrerequisite::describe)
                .collect();
            format!(
                "task {task} waits on unlanded prerequisite{} {}",
                if names.len() == 1 { "" } else { "s" },
                names.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn render_held(tasks: &[(String, String)]) -> String {
    tasks
        .iter()
        .map(|(task, why)| format!("task {task} {why}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn render_unrunnable(tasks: &[(String, String)]) -> String {
    tasks
        .iter()
        .map(|(task, why)| format!("task {task} cannot run here: {why}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopePlan {
    pub named: Vec<String>,
    pub added: Vec<String>,
}

impl ScopePlan {
    pub fn members(&self) -> BTreeSet<String> {
        self.named.iter().chain(&self.added).cloned().collect()
    }

    pub fn scope(&self, since: DateTime<Utc>) -> TaskScope {
        TaskScope::new(self.members(), since)
    }
}

struct Listing {
    items: HashMap<String, WorkItem>,
    order: Vec<String>,
    rows: HashMap<String, TaskStatusRow>,
    row_list: Vec<TaskStatusRow>,
    excluded: HashMap<String, String>,
}

impl Listing {
    fn read(source: &dyn WorkSource, control: &dyn HarnessStore) -> Result<Self, ScopeError> {
        let items = source.list_work()?;
        let rows = status_rows_for_items(&items, control)?;
        let validation = WorkGraph::build(items.iter().cloned());
        Ok(Self {
            order: items.iter().map(|i| i.task.id.clone()).collect(),
            rows: rows
                .iter()
                .map(|r| (r.task_id.clone(), r.clone()))
                .collect(),
            row_list: rows,
            excluded: validation
                .excluded
                .into_iter()
                .map(|e| (e.task_id, e.reason))
                .collect(),
            items: items.into_iter().map(|i| (i.task.id.clone(), i)).collect(),
        })
    }

    fn state(&self, task_id: &str) -> Option<TaskState> {
        self.rows.get(task_id).map(|r| r.state)
    }

    fn reachability_holds(&self, env: &ScopeEnv<'_>) -> HashMap<String, String> {
        let base = env.true_base.unwrap_or("HEAD");
        reachability_held_prerequisites(&self.row_list, env.repo_root, env.true_base)
            .into_iter()
            .map(|(task_id, hold)| {
                let why = format!(
                    "waits for done prerequisite{} {} to reach {base}: merge flywheel/phase/{} first",
                    if hold.held_by.len() == 1 { "" } else { "s" },
                    hold.held_by.join(", "),
                    hold.blocking_phase
                );
                (task_id, why)
            })
            .collect()
    }
}

fn store_done(control: &dyn HarnessStore, task_id: &str) -> Result<bool, StoreError> {
    Ok(task_state(control, task_id)?.state == TaskState::Done)
}

pub fn plan_scope(
    source: &dyn WorkSource,
    control: &dyn HarnessStore,
    request: &ScopeRequest,
    env: &ScopeEnv<'_>,
) -> Result<ScopePlan, ScopeError> {
    let mut named: Vec<String> = Vec::new();
    for id in &request.tasks {
        if !named.contains(id) {
            named.push(id.clone());
        }
    }
    if named.is_empty() {
        return Err(ScopeError::Empty);
    }
    let listing = Listing::read(source, control)?;
    let mut unknown = Vec::new();
    for id in &named {
        if listing.state(id).is_none() && !store_done(control, id)? {
            unknown.push(id.clone());
        }
    }
    if !unknown.is_empty() {
        return Err(ScopeError::Unknown(unknown));
    }

    let mut unmet: Vec<UnmetPrerequisite> = Vec::new();
    let mut added: BTreeSet<String> = BTreeSet::new();
    let mut members: BTreeSet<String> = named.iter().cloned().collect();
    let mut frontier: Vec<String> = named.clone();
    while let Some(id) = frontier.pop() {
        let Some(item) = listing.items.get(&id) else {
            continue;
        };
        if listing.state(&id) == Some(TaskState::Done) {
            continue;
        }
        for prereq in &item.prerequisites {
            let state = match listing.state(prereq) {
                Some(TaskState::Done) => continue,
                Some(TaskState::Fresh) => "pending".to_owned(),
                Some(state) => state.as_str().to_owned(),
                None if store_done(control, prereq)? => continue,
                None => "unlisted".to_owned(),
            };
            let pullable = request.with_prerequisites && state != "unlisted";
            if pullable {
                if members.insert(prereq.clone()) {
                    added.insert(prereq.clone());
                    frontier.push(prereq.clone());
                }
            } else if !unmet
                .iter()
                .any(|u| u.task_id == id && &u.prerequisite == prereq)
            {
                unmet.push(UnmetPrerequisite {
                    task_id: id.clone(),
                    prerequisite: prereq.clone(),
                    state,
                });
            }
        }
    }
    if !unmet.is_empty() {
        return Err(ScopeError::UnmetPrerequisites(unmet));
    }

    if let Some(claims) = env.claims {
        let now = Utc::now();
        let mut unlanded: Vec<(String, Vec<UnlandedPrerequisite>)> = Vec::new();
        for id in listing.order.iter().filter(|id| members.contains(*id)) {
            if listing.state(id) == Some(TaskState::Done) {
                continue;
            }
            let holds = unlanded_prerequisites_of(
                control,
                claims,
                &listing.row_list,
                &listing.items[id].prerequisites,
                now,
            )?;
            if !holds.is_empty() {
                unlanded.push((id.clone(), holds));
            }
        }
        if !unlanded.is_empty() {
            return Err(ScopeError::UnlandedPrerequisites(unlanded));
        }
    }

    let mut unrunnable: Vec<(String, String)> = Vec::new();
    for id in listing.order.iter().filter(|id| members.contains(*id)) {
        if listing.state(id) == Some(TaskState::Done) {
            continue;
        }
        let item = &listing.items[id];
        if let Some(reason) = listing.excluded.get(id) {
            unrunnable.push((id.clone(), reason.clone()));
            continue;
        }
        let missing: Vec<&str> = item
            .required_capabilities
            .difference(&request.worker_capabilities)
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            unrunnable.push((
                id.clone(),
                format!(
                    "it requires capabilities this worker lacks ({}; workers advertise none)",
                    missing.join(", ")
                ),
            ));
            continue;
        }
        if let Some(root) = env.repo_root {
            let defects = validate_task(&item.task, root);
            if !defects.is_empty() {
                let details: Vec<String> = defects.into_iter().map(|d| d.detail).collect();
                unrunnable.push((
                    id.clone(),
                    format!("invalid task definition ({})", details.join("; ")),
                ));
            }
        }
    }
    if !unrunnable.is_empty() {
        return Err(ScopeError::Unrunnable(unrunnable));
    }
    let holds = listing.reachability_holds(env);
    let held: Vec<(String, String)> = listing
        .order
        .iter()
        .filter(|id| members.contains(*id))
        .filter_map(|id| holds.get(id).map(|why| (id.clone(), why.clone())))
        .collect();
    if !held.is_empty() {
        return Err(ScopeError::Held(held));
    }
    Ok(ScopePlan {
        named,
        added: listing
            .order
            .iter()
            .filter(|id| added.contains(*id))
            .cloned()
            .collect(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeOutcome {
    Verified,
    Failed { reason: String },
    Parked { reason: String },
    Blocked { prerequisite: String },
    Pending { detail: String },
}

impl ScopeOutcome {
    pub fn is_settled(&self) -> bool {
        !matches!(self, ScopeOutcome::Pending { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            ScopeOutcome::Verified => "verified",
            ScopeOutcome::Failed { .. } => "failed",
            ScopeOutcome::Parked { .. } => "parked",
            ScopeOutcome::Blocked { .. } => "blocked",
            ScopeOutcome::Pending { .. } => "pending",
        }
    }
}

impl fmt::Display for ScopeOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScopeOutcome::Verified => f.write_str(self.label()),
            ScopeOutcome::Failed { reason }
            | ScopeOutcome::Parked { reason }
            | ScopeOutcome::Pending { detail: reason } => {
                if reason.is_empty() {
                    f.write_str(self.label())
                } else {
                    write!(f, "{} ({reason})", self.label())
                }
            }
            ScopeOutcome::Blocked { prerequisite } => {
                write!(f, "blocked (prerequisite {prerequisite} did not verify)")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeVerdict {
    pub outcomes: Vec<(String, ScopeOutcome)>,
    pub prerequisites: Vec<(String, ScopeOutcome)>,
}

impl ScopeVerdict {
    pub fn settled(&self) -> bool {
        self.outcomes.iter().all(|(_, o)| o.is_settled())
    }

    pub fn all_verified(&self) -> bool {
        self.outcomes
            .iter()
            .all(|(_, o)| *o == ScopeOutcome::Verified)
    }

    fn members(&self) -> impl Iterator<Item = (&String, &ScopeOutcome, bool)> {
        let named = self.outcomes.iter().map(|(id, o)| (id, o, false));
        named.chain(self.prerequisites.iter().map(|(id, o)| (id, o, true)))
    }

    pub fn summary(&self) -> String {
        let verified = self
            .members()
            .filter(|(_, o, _)| **o == ScopeOutcome::Verified)
            .count();
        let parts: Vec<String> = self.members().map(member_part).collect();
        format!(
            "scope: {verified}/{} verified -- {}",
            self.outcomes.len() + self.prerequisites.len(),
            parts.join("; ")
        )
    }
}

fn member_part((id, outcome, prerequisite): (&String, &ScopeOutcome, bool)) -> String {
    let lead = if prerequisite { "prerequisite " } else { "" };
    format!("{lead}{id} {}", one_line(&outcome.to_string()))
}

impl ScopeVerdict {
    pub fn waiting_line(&self) -> String {
        let parts: Vec<String> = self
            .members()
            .filter(|(_, o, _)| !o.is_settled())
            .map(member_part)
            .collect();
        format!("scope: waiting -- {}", parts.join("; "))
    }
}

fn one_line(text: &str) -> String {
    const LIMIT: usize = 160;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(LIMIT - 3).collect();
    format!("{cut}...")
}

fn latest_resolution(
    claims: Option<&dyn ClaimStore>,
    task_id: &str,
) -> Result<Option<(DateTime<Utc>, String)>, ClaimStoreError> {
    let Some(claims) = claims else {
        return Ok(None);
    };
    Ok(claims
        .list_subject_stop_events(task_id)?
        .into_iter()
        .filter(|event| {
            event.kind == STOP_RESOLVED
                && RESOLUTION_ATTRIBUTIONS.contains(&event.attribution.as_str())
        })
        .map(|event| (event.occurred_at, event.attribution))
        .next_back())
}

fn landed_resolution(attribution: &str) -> bool {
    attribution == RESOLUTION_ATTRIBUTION_PROBE || attribution == RESOLUTION_ATTRIBUTION_RELAND
}

fn landing_park(
    control: &dyn HarnessStore,
    claims: Option<&dyn ClaimStore>,
    task_id: &str,
) -> Result<Option<String>, ScopeError> {
    let filter = LifecycleFilter::default()
        .with_task_id(task_id)
        .with_statuses([Status::Done]);
    let Some(done) = control.list_lifecycles(&filter)?.into_iter().next() else {
        return Ok(None);
    };
    let Some(park) =
        control.latest_domain_event_of_kind(&done.run_id, DomainEventKind::LandingParked)?
    else {
        return Ok(None);
    };
    let landed_after = control
        .latest_domain_event_of_kind(&done.run_id, DomainEventKind::Landed)?
        .is_some_and(|landed| landed.ts >= park.ts);
    if landed_after {
        return Ok(None);
    }
    if let Some((resolved_at, attribution)) = latest_resolution(claims, task_id)?
        && park.ts <= resolved_at
    {
        return Ok(if landed_resolution(&attribution) {
            None
        } else {
            Some("landing parked, then resolved by the operator without landing".to_owned())
        });
    }
    Ok(match &park.payload {
        DomainEventPayload::LandingParked(parked) if parked.detail.is_empty() => {
            Some(format!("landing parked: {}", parked.park_kind))
        }
        DomainEventPayload::LandingParked(parked) => Some(format!(
            "landing parked: {} -- {}",
            parked.park_kind, parked.detail
        )),
        _ => Some("landing parked".to_owned()),
    })
}

fn last_transition(
    control: &dyn HarnessStore,
    run_id: Option<&String>,
) -> Result<Option<DateTime<Utc>>, StoreError> {
    let Some(run_id) = run_id else {
        return Ok(None);
    };
    Ok(control
        .load_lifecycle(run_id)?
        .and_then(|lifecycle| lifecycle.timestamps.values().max().copied()))
}

fn prepare_skips(
    control: &dyn HarnessStore,
    claims: Option<&dyn ClaimStore>,
    row: &TaskStatusRow,
    scope: &TaskScope,
) -> Result<Vec<String>, ScopeError> {
    let Some(claims) = claims else {
        return Ok(Vec::new());
    };
    let floor = match last_transition(control, row.latest_run_id.as_ref())? {
        Some(moved) if moved > scope.since => moved,
        _ => scope.since,
    };
    Ok(claims
        .list_subject_stop_events(&row.task_id)?
        .into_iter()
        .filter(|event| event.kind == STOP_PREPARE_SKIP && event.occurred_at >= floor)
        .map(|event| event.detail)
        .collect())
}

fn pending_detail(env: &ScopeEnv<'_>, row: &TaskStatusRow) -> Result<String, ClaimStoreError> {
    if let Some(claims) = env.claims
        && let Some(claim) = claims.load_claim(&row.task_id)?
    {
        return Ok(format!("claimed by {}", claim.worker_id));
    }
    if row.state != TaskState::InProgress
        && let (Some(claims), Some(account)) = (env.claims, env.pause_account)
        && let Some(until) =
            claims.session_pause_until(env.now.unwrap_or_else(Utc::now), account)?
    {
        return Ok(format!(
            "session-limit pause until {}",
            crate::workflow::format_pause_time(until)
        ));
    }
    Ok(match row.state {
        TaskState::Fresh => String::new(),
        TaskState::InProgress => "running".to_owned(),
        TaskState::Interrupted => "interrupted; resumes when a worker picks it up".to_owned(),
        TaskState::Retryable => "retryable".to_owned(),
        TaskState::AwaitingApproval | TaskState::Done => row.state.as_str().to_owned(),
    })
}

fn own_outcome(
    control: &dyn HarnessStore,
    listing: &Listing,
    scope: &TaskScope,
    env: &ScopeEnv<'_>,
    holds: &HashMap<String, String>,
    task_id: &str,
) -> Result<ScopeOutcome, ScopeError> {
    let Some(row) = listing.rows.get(task_id) else {
        return Ok(if store_done(control, task_id)? {
            ScopeOutcome::Verified
        } else {
            ScopeOutcome::Parked {
                reason: "no longer listed by the work source".to_owned(),
            }
        });
    };
    Ok(match row.state {
        TaskState::Done => match landing_park(control, env.claims, task_id)? {
            Some(reason) => ScopeOutcome::Parked { reason },
            None => ScopeOutcome::Verified,
        },
        TaskState::AwaitingApproval => ScopeOutcome::Parked {
            reason: "awaiting approval (fw approve / fw reject)".to_owned(),
        },
        TaskState::Interrupted if row.blocked_requires.is_some() => ScopeOutcome::Parked {
            reason: "blocked on its requires predicates".to_owned(),
        },
        TaskState::Retryable if failed_under_scope(control, row, scope)? => ScopeOutcome::Failed {
            reason: row.latest_error.clone(),
        },
        _ => return pending_outcome(control, listing, scope, env, holds, row),
    })
}

fn pending_outcome(
    control: &dyn HarnessStore,
    listing: &Listing,
    scope: &TaskScope,
    env: &ScopeEnv<'_>,
    holds: &HashMap<String, String>,
    row: &TaskStatusRow,
) -> Result<ScopeOutcome, ScopeError> {
    let skips = prepare_skips(control, env.claims, row, scope)?;
    if skips.len() >= PREPARE_SKIPS_TO_SETTLE {
        let last = skips.last().map(String::as_str).unwrap_or_default();
        return Ok(ScopeOutcome::Parked {
            reason: format!(
                "its sandbox failed to prepare {} times: {last}",
                skips.len()
            ),
        });
    }
    if row.state != TaskState::InProgress {
        if let Some(why) = holds.get(&row.task_id) {
            return Ok(ScopeOutcome::Parked {
                reason: why.clone(),
            });
        }
        if let (Some(root), Some(item)) = (env.repo_root, listing.items.get(&row.task_id)) {
            let defects = validate_task(&item.task, root);
            if !defects.is_empty() {
                let details: Vec<String> = defects.into_iter().map(|d| d.detail).collect();
                return Ok(ScopeOutcome::Parked {
                    reason: format!("invalid task definition ({})", details.join("; ")),
                });
            }
        }
    }
    let mut detail = pending_detail(env, row)?;
    if let Some(last) = skips.last() {
        let note = format!("sandbox failed to prepare: {last}");
        detail = if detail.is_empty() {
            note
        } else {
            format!("{detail}; {note}")
        };
    }
    Ok(ScopeOutcome::Pending { detail })
}

pub fn evaluate_scope(
    source: &dyn WorkSource,
    control: &dyn HarnessStore,
    plan: &ScopePlan,
    scope: &TaskScope,
    env: &ScopeEnv<'_>,
) -> Result<ScopeVerdict, ScopeError> {
    let listing = Listing::read(source, control)?;
    let holds = listing.reachability_holds(env);
    let mut own: HashMap<String, ScopeOutcome> = HashMap::new();
    for id in scope.ids() {
        own.insert(
            id.clone(),
            own_outcome(control, &listing, scope, env, &holds, id)?,
        );
    }
    let blocker = |start: &str| -> Option<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = vec![start.to_owned()];
        while let Some(id) = stack.pop() {
            let Some(item) = listing.items.get(&id) else {
                continue;
            };
            for prereq in &item.prerequisites {
                if !scope.contains(prereq) || !seen.insert(prereq.clone()) {
                    continue;
                }
                match own.get(prereq) {
                    Some(ScopeOutcome::Verified) => {}
                    Some(ScopeOutcome::Pending { .. }) | None => stack.push(prereq.clone()),
                    Some(_) => return Some(prereq.clone()),
                }
            }
        }
        None
    };
    let outcome_of = |id: &String| {
        let own_outcome = own.get(id).cloned().unwrap_or(ScopeOutcome::Pending {
            detail: String::new(),
        });
        let outcome = match own_outcome {
            pending @ ScopeOutcome::Pending { .. } => match blocker(id) {
                Some(prerequisite) => ScopeOutcome::Blocked { prerequisite },
                None => pending,
            },
            settled => settled,
        };
        (id.clone(), outcome)
    };
    Ok(ScopeVerdict {
        outcomes: plan.named.iter().map(outcome_of).collect(),
        prerequisites: plan.added.iter().map(outcome_of).collect(),
    })
}
