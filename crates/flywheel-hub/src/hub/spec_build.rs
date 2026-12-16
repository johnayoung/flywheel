use super::reviews::review_prompt;
use super::specs::{BUILD_LOCK, spec_err};
use super::starts::{Opened, refused, running_agent};
use super::{Hub, HubError, HubEvent, SessionView, SpecWork};
use crate::agent::SessionKind;
use crate::config::SpecRole;
use crate::git;
use crate::holds::{Hold, HoldKind};
use crate::reviews::Review;
use crate::specs::build::{self, SpecTask, TaskState};
use crate::specs::{self, Spec};
use crate::state::{
    PendingStart, SessionState, StartPolicy, StateError, WorktreeRequest, new_id, validate_name,
};
use crate::status::State;
use crate::telemetry::now_ms;
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub const QUIET_MS: i64 = 30 * 60 * 1000;
const TICK_EVERY_MS: i64 = 5_000;
const START_GRACE_MS: i64 = 60_000;
const NUDGE_AFTER_MS: i64 = 90_000;
const REVIEW_ROUNDS: i64 = 3;
pub(crate) const SENT_BACK: &str = "sent back";
pub(crate) const CHECKING: &str = "running its checks";
pub(crate) const CHECKS_FAILED: &str = "checks failed";
const REFUSED: &str = "its work was refused";
const CHECK_ROUNDS: u32 = 5;
const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90 * 60);
const CHECK_TAIL_CHARS: usize = 1200;
const UNREPORTED: &str = "(no report: the builder's turn ended on committed work, which the hub \
     took as done)";
pub(super) const MAX_ACTIVE_TASKS: usize = 3;
static LAND_ONE: Mutex<()> = Mutex::new(());
const CLAIM_WAIT_MS: i64 = 2 * 60 * 60 * 1000;
const MAX_REPORT_CHARS: usize = 4000;
const LAND_TAIL_CHARS: usize = 1500;

#[derive(Default)]
pub(crate) struct BuildRuntime {
    work: Mutex<Option<Arc<dyn SpecWork>>>,
    landing: Mutex<HashSet<(String, String)>>,
    flying: Mutex<HashSet<String>>,
    nudged: Mutex<HashSet<String>>,
    checking: Mutex<std::collections::HashMap<(String, String), String>>,
    check_tries: Mutex<std::collections::HashMap<(String, String), u32>>,
    last_tick: AtomicI64,
    swept: Mutex<HashSet<String>>,
    looks: Mutex<std::collections::HashMap<(String, String), (i64, i64)>>,
    opened: i64,
}

impl BuildRuntime {
    pub(crate) fn opened_at(now: i64) -> Self {
        Self {
            opened: now,
            ..Self::default()
        }
    }

    pub(super) fn sweep_once(&self, id: &str) -> bool {
        lock(&self.swept).insert(id.to_owned())
    }

    pub(super) fn look_due(&self, id: &str, branch: &str, now: i64) -> bool {
        lock(&self.looks)
            .get(&(id.to_owned(), branch.to_owned()))
            .is_none_or(|(next, _)| now >= *next)
    }

    pub(super) fn look_later(&self, id: &str, branch: &str, now: i64, cap: i64) {
        let mut looks = lock(&self.looks);
        let key = (id.to_owned(), branch.to_owned());
        let gap = looks
            .get(&key)
            .map_or(TICK_EVERY_MS, |(_, gap)| (gap * 2).min(cap));
        looks.insert(key, (now + gap, gap));
    }

    pub(super) fn look_done(&self, id: &str, branch: &str) {
        lock(&self.looks).remove(&(id.to_owned(), branch.to_owned()));
    }
}

pub(crate) struct Flying<'a> {
    runtime: &'a BuildRuntime,
    id: String,
}

impl Drop for Flying<'_> {
    fn drop(&mut self) {
        lock(&self.runtime.flying).remove(&self.id);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unclean(dir: &std::path::Path) -> Option<String> {
    let st = git::status(dir, None).ok()?;
    (st.dirty + st.untracked > 0).then(|| {
        format!(
            "your worktree has {} uncommitted change(s) and {} untracked file(s)",
            st.dirty, st.untracked
        )
    })
}

fn command_checks(task: &SpecTask) -> Vec<build::TaskCheck> {
    task.checks
        .iter()
        .filter(|c| c.kind == "command" && !c.how.trim().is_empty())
        .cloned()
        .collect()
}

fn landed_already(folder: &std::path::Path, head: &str) -> bool {
    match git::git_answer(folder, &["cherry", "HEAD", head]) {
        Ok((true, out)) => !out.lines().any(|l| l.starts_with('+')),
        _ => false,
    }
}

fn counts(r: &Review) -> String {
    let f = &r.findings;
    format!(
        "critical {}, high {}, medium {}, low {}, info {}",
        f.critical, f.high, f.medium, f.low, f.info
    )
}

impl Hub {
    pub fn set_spec_work(&self, work: Arc<dyn SpecWork>) {
        *lock(&self.builds.work) = Some(work);
    }

    pub(super) fn spec_work(&self) -> Option<Arc<dyn SpecWork>> {
        lock(&self.builds.work).clone()
    }

    pub(super) fn spec_linked(&self, pending: &PendingStart, view: &SessionView) {
        self.draft_review_linked(pending, view);
        for role in [build::BUILDER, build::REVIEWER] {
            let key = format!("{role}:{}", pending.id);
            let Ok(Some((spec, task))) = self.specs.task_of_start(&key) else {
                continue;
            };
            let linked = if role == build::BUILDER {
                self.link_builder(&spec, &task.task_id, &view.record.id)
            } else {
                self.link_reviewer(&spec, &task.task_id, &view.record.id)
            };
            if !linked && self.task_withdrawn(&spec, &task.task_id) {
                self.stop_session(&view.record.id);
            }
        }
    }

    fn task_withdrawn(&self, spec: &str, task: &str) -> bool {
        self.specs
            .tasks(spec)
            .ok()
            .and_then(|t| t.into_iter().find(|t| t.task_id == task))
            .is_some_and(|t| t.state == TaskState::Withdrawn)
    }

    pub(super) fn stop_session(&self, session: &str) {
        let _ = self.kill_session(session);
    }

    pub(super) fn link_builder(&self, spec: &str, task: &str, session: &str) -> bool {
        let now = now_ms();
        let linked = self.specs.link_builder(
            spec,
            task,
            &[TaskState::Starting, TaskState::Pending],
            session,
            now,
        );
        match linked {
            Ok(true) => {}
            Ok(false) => return false,
            Err(e) => {
                eprintln!("fw hub: spec {spec}: linking builder of {task}: {e:?}");
                return false;
            }
        }
        if let Err(e) = self
            .specs
            .note_session(spec, task, session, build::BUILDER, now)
        {
            eprintln!("fw hub: spec {spec}: noting builder of {task}: {e:?}");
        }
        lock(&self.builds.check_tries).remove(&(spec.to_owned(), task.to_owned()));
        self.set_hub_label(
            session,
            super::specs::SPEC_TASK_LABEL,
            Some(&format!("{spec}/{task}")),
        );
        let lead = self.specs.get(spec).ok().and_then(|r| r.spec.session_id);
        self.set_hub_label(session, super::specs::SPEC_SESSION_LABEL, lead.as_deref());
        self.spec_changed(
            spec,
            "spec.build",
            Some(session),
            json!({ "spec": spec, "task": task }),
        );
        true
    }

    fn link_reviewer(&self, spec: &str, task: &str, session: &str) -> bool {
        let now = now_ms();
        match self.specs.link_reviewer(spec, task, session, now) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(e) => {
                eprintln!("fw hub: spec {spec}: linking reviewer of {task}: {e:?}");
                return false;
            }
        }
        if let Err(e) = self
            .specs
            .note_session(spec, task, session, build::REVIEWER, now)
        {
            eprintln!("fw hub: spec {spec}: noting reviewer of {task}: {e:?}");
        }
        self.spec_changed(
            spec,
            "spec.build",
            Some(session),
            json!({ "spec": spec, "task": task }),
        );
        true
    }

    pub(super) fn spec_start_declined(&self, removed: &PendingStart) {
        self.draft_review_declined(removed);
        for (role, what) in [(build::BUILDER, "builder"), (build::REVIEWER, "reviewer")] {
            let key = format!("{role}:{}", removed.id);
            if let Ok(Some((spec, task))) = self.specs.task_of_start(&key) {
                self.stop_task_at(
                    &spec,
                    &task.task_id,
                    &[TaskState::Starting, TaskState::Review, TaskState::Pending],
                    (Some(&key), None),
                    &format!("you declined the {what}'s start"),
                );
            }
        }
    }

    fn stop_task(&self, spec: &str, task: &str, from: &[TaskState], reason: &str) -> bool {
        self.stop_task_at(spec, task, from, (None, None), reason)
    }

    fn stop_task_at(
        &self,
        spec: &str,
        task: &str,
        from: &[TaskState],
        (start, session): (Option<&str>, Option<&str>),
        reason: &str,
    ) -> bool {
        let moved = matches!(
            self.specs
                .stop_task(spec, task, from, (start, session), reason, now_ms()),
            Ok(true)
        );
        if moved {
            self.spec_changed(
                spec,
                "spec.build",
                None,
                json!({ "spec": spec, "task": task, "stopped": reason }),
            );
        }
        moved
    }

    pub(super) fn start_under_spec(
        self: &Arc<Self>,
        spec: &Spec,
        role: SpecRole,
        mut pending: PendingStart,
    ) -> Result<Opened, HubError> {
        let from = spec
            .session_id
            .as_deref()
            .and_then(|s| self.store().session(s).ok().cloned())
            .filter(crate::state::SessionRecord::runs_agent);
        let what = if role == SpecRole::Review {
            "reviewer"
        } else {
            "builder"
        };
        let Some(from) = from else {
            let limits = self.tunables().agent_starts;
            if self.tunables().agent_starts.policy == StartPolicy::Off {
                return Err(refused(format!(
                    "starting sessions is off (hub.toml agent_starts.policy): the {what} was \
                     not started"
                )));
            }
            if limits.policy == StartPolicy::Ask {
                return Err(refused(format!(
                    "the spec's session is gone, so no one can be asked to allow the {what}: \
                     set hub.toml agent_starts.policy to allowed, then Retry"
                )));
            }
            self.quota_gate(SessionKind::Claude, None)?;
            let hub = self
                .store()
                .sessions()
                .iter()
                .filter(|s| running_agent(s) && s.opened_by.is_some())
                .count();
            if hub >= limits.max_hub {
                return Err(refused(format!(
                    "limit agent_starts.max_hub ({}) reached: {hub} agent-started sessions run \
                     on this hub",
                    limits.max_hub
                )));
            }
            pending.kind = SessionKind::Claude;
            pending.launch = self.role_launch(pending.kind, role);
            let request = self.request_of(None, &pending)?;
            let view = self.create_session(request)?;
            self.spec_linked(&pending, &view);
            return Ok(Opened::Started(Box::new(view)));
        };
        let policy = self.start_policy(&from);
        if policy == StartPolicy::Off {
            return Err(refused(format!(
                "starting sessions is off for {} (its start-sessions setting, or hub.toml \
                 agent_starts.policy): the {what} was not started",
                from.name
            )));
        }
        let account = self.start_account(&from, None)?;
        self.quota_gate(from.kind, account.as_deref())?;
        pending.kind = from.kind;
        pending.account = account;
        pending.build_budget = from.no_build_budget.then_some(false);
        pending.launch = self.role_launch(from.kind, role);
        self.decide_start(&from, policy, pending)
    }

    pub(crate) fn agent_build_report(
        self: &Arc<Self>,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("").trim();
        let status = text("status");
        let summary = text("summary");
        if status != "done" && status != "blocked" {
            return Err(StateError::Invalid("status is done or blocked".into()).into());
        }
        if summary.is_empty() {
            return Err(StateError::Invalid(
                "summary is empty: say what you did, or why the spec cannot be met".into(),
            )
            .into());
        }
        if summary.chars().count() > MAX_REPORT_CHARS {
            return Err(StateError::Invalid(format!(
                "summary is longer than {MAX_REPORT_CHARS} characters"
            ))
            .into());
        }
        let Some((spec_id, task)) = self.specs.task_of_builder(session).map_err(spec_err)? else {
            let reviewer = matches!(self.specs.task_of_reviewer(session), Ok(Some(_)));
            return Err(StateError::Invalid(if reviewer {
                "this session reviews a spec's task: it records its verdict with record_review, \
                 not build_report"
            } else {
                "this session is not the builder the hub started for a spec's task: only that \
                 session reports for it"
            }
            .into())
            .into());
        };
        if task.state != TaskState::Building {
            return Err(StateError::Conflict(format!(
                "task {} is {} already: its builder reports once",
                task.task_id, task.state
            ))
            .into());
        }
        let key = (spec_id.clone(), task.task_id.clone());
        if lock(&self.builds.checking).get(&key).map(String::as_str) == Some(session) {
            return Err(StateError::Conflict(format!(
                "the hub is running task {}'s checks on what you reported: wait for their \
                 result",
                task.task_id
            ))
            .into());
        }
        if status == "blocked" {
            let reason = format!("the builder reports it cannot meet the spec: {summary}");
            if !self.stop_task(&spec_id, &task.task_id, &[TaskState::Building], &reason) {
                return Err(StateError::Conflict(format!(
                    "task {} moved on already",
                    task.task_id
                ))
                .into());
            }
            let _ = self
                .specs
                .report_stop(&spec_id, &task.task_id, session, summary);
            return Ok("Recorded: the build stops here and the operator is told.".into());
        }
        self.submit_done(&spec_id, &task, session, summary)
    }

    fn submit_done(
        self: &Arc<Self>,
        spec_id: &str,
        task: &SpecTask,
        session: &str,
        summary: &str,
    ) -> Result<String, HubError> {
        let (branch, base, head) = match self.branch_of(session) {
            Ok(found) => found,
            Err(why) => {
                self.stop_task(spec_id, &task.task_id, &[TaskState::Building], &why);
                return Err(StateError::Invalid(why).into());
            }
        };
        let came_back = task
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with(SENT_BACK));
        if came_back && task.head.as_deref() == Some(head.as_str()) {
            return Err(StateError::Invalid(format!(
                "task {} came back to you and has no new commit since ({head}): commit your \
                 fixes, then report again",
                task.task_id
            ))
            .into());
        }
        let dir = self
            .store()
            .session(session)
            .ok()
            .and_then(|s| s.worktree.as_ref().map(|w| w.path.clone()));
        if let Some(why) = dir.as_deref().and_then(unclean) {
            return Err(StateError::Invalid(format!(
                "{why}: commit or remove them, then report again (the hub checks and reviews \
                 only what is committed)"
            ))
            .into());
        }
        if let Some(dir) = dir.as_deref() {
            let hit = self.protected_changes(spec_id, dir, &base, &head);
            if !hit.is_empty() {
                return Err(StateError::Invalid(format!(
                    "your branch changes protected path(s) {}: the landing refuses any change \
                     to them (the project's protected_paths), so this branch cannot land as it \
                     is. Take those changes out, commit, and report again. If the task cannot \
                     be done without them, call build_report with status \"blocked\" and name \
                     the paths: the operator decides.",
                    hit.join(", ")
                ))
                .into());
            }
        }
        let key = (spec_id.to_owned(), task.task_id.clone());
        {
            let mut checking = lock(&self.builds.checking);
            if checking.get(&key).map(String::as_str) == Some(session) {
                return Err(StateError::Conflict(format!(
                    "the hub is running task {}'s checks already",
                    task.task_id
                ))
                .into());
            }
            checking.insert(key.clone(), session.to_owned());
        }
        let moved = self.specs.move_task(
            spec_id,
            &task.task_id,
            &[TaskState::Building],
            TaskState::Building,
            Some(CHECKING),
            now_ms(),
        );
        if !matches!(moved, Ok(true)) {
            self.checks_over(&key, session);
            return Err(
                StateError::Conflict(format!("task {} moved on already", task.task_id)).into(),
            );
        }
        match self.specs.set_submission(
            spec_id,
            &task.task_id,
            session,
            (&branch, &base, &head),
            summary,
        ) {
            Ok(true) => {}
            Ok(false) => {
                self.checks_over(&key, session);
                return Err(StateError::Conflict(format!(
                    "task {} moved on already",
                    task.task_id
                ))
                .into());
            }
            Err(e) => {
                self.checks_over(&key, session);
                return Err(spec_err(e));
            }
        }
        self.spec_changed(
            spec_id,
            "spec.build",
            Some(session),
            json!({ "spec": spec_id, "task": task.task_id, "reported": "done" }),
        );
        let commands = command_checks(task);
        let (Some(dir), false) = (dir, commands.is_empty()) else {
            self.to_review(spec_id, &task.task_id, session, &head);
            self.checks_over(&key, session);
            return Ok(
                "Recorded: one reviewer reads your branch; the hub lands it on a pass. End your \
                 turn."
                    .into(),
            );
        };
        self.spawn_checks(key, session, &head, commands, dir);
        Ok(
            "Recorded: the hub runs this task's command checks on your branch now. A failure \
             comes back to you with its output; a pass goes to one reviewer, and the hub lands \
             the branch when the review passes. End your turn."
                .into(),
        )
    }

    fn protected_changes(
        &self,
        spec_id: &str,
        dir: &std::path::Path,
        base: &str,
        head: &str,
    ) -> Vec<String> {
        let Some(work) = self.spec_work() else {
            return Vec::new();
        };
        let Ok(record) = self.specs.get(spec_id) else {
            return Vec::new();
        };
        let range = format!("{base}..{head}");
        let Ok((true, names)) = git::git_answer(
            dir,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "--name-only",
                "--no-renames",
                &range,
            ],
        ) else {
            return Vec::new();
        };
        let paths: Vec<String> = names
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        work.protected_among(&record.spec.folder, &paths)
    }

    fn checks_over(&self, key: &(String, String), session: &str) {
        let mut checking = lock(&self.builds.checking);
        if checking.get(key).map(String::as_str) == Some(session) {
            checking.remove(key);
        }
    }

    fn spawn_checks(
        self: &Arc<Self>,
        key: (String, String),
        session: &str,
        head: &str,
        commands: Vec<build::TaskCheck>,
        dir: std::path::PathBuf,
    ) {
        let hub = Arc::clone(self);
        let run = (key.clone(), session.to_owned(), head.to_owned());
        let spawned = std::thread::Builder::new()
            .name("hub-spec-check".into())
            .spawn(move || {
                let (key, session, head) = run;
                hub.run_task_checks(&key.0, &key.1, &session, &head, &commands, &dir);
                hub.checks_over(&key, &session);
            });
        if let Err(e) = spawned {
            self.checks_over(&key, session);
            eprintln!(
                "fw hub: spec {}: cannot run the checks of {}: {e}",
                key.0, key.1
            );
        }
    }

    fn resume_checks(self: &Arc<Self>, spec: &str, t: &SpecTask) -> bool {
        let (Some(sid), Some(head)) = (t.session_id.as_deref(), t.head.as_deref()) else {
            return false;
        };
        let dir = self
            .store()
            .session(sid)
            .ok()
            .and_then(|s| s.worktree.as_ref().map(|w| w.path.clone()));
        let Some(dir) = dir else {
            return false;
        };
        if !matches!(git::commit_id(&dir, "HEAD"), Ok(now) if now == head) {
            return false;
        }
        let key = (spec.to_owned(), t.task_id.clone());
        {
            let mut checking = lock(&self.builds.checking);
            if checking.contains_key(&key) {
                return true;
            }
            checking.insert(key.clone(), sid.to_owned());
        }
        let still = self.specs.tasks(spec).ok().is_some_and(|all| {
            all.iter().any(|now| {
                now.task_id == t.task_id
                    && now.state == TaskState::Building
                    && now.reason.as_deref() == Some(CHECKING)
                    && now.session_id.as_deref() == Some(sid)
                    && now.head.as_deref() == Some(head)
            })
        });
        if !still {
            self.checks_over(&key, sid);
            return true;
        }
        let commands = command_checks(t);
        if commands.is_empty() {
            self.to_review(spec, &t.task_id, sid, head);
            self.checks_over(&key, sid);
        } else {
            self.spawn_checks(key, sid, head, commands, dir);
        }
        true
    }

    fn run_task_checks(
        self: &Arc<Self>,
        spec_id: &str,
        task_id: &str,
        session: &str,
        head: &str,
        checks: &[build::TaskCheck],
        dir: &std::path::Path,
    ) {
        let work = self.spec_work();
        let out_dir = self.state_dir().join("spec-checks");
        let _ = std::fs::create_dir_all(&out_dir);
        let env = crate::watch::check_env();
        let mut failed: Vec<String> = Vec::new();
        let mut detail = String::new();
        for c in checks {
            if self.stopping() {
                return;
            }
            let how = work
                .as_ref()
                .map_or_else(|| c.how.clone(), |w| w.check_command(&c.how));
            let command = format!("bash -c '{}'", how.replace('\'', "'\\''"));
            let out = out_dir.join(format!("{spec_id}-{task_id}-{}.out", c.id));
            let run = crate::check::run(&command, dir, &env, &out, CHECK_TIMEOUT);
            if run.passed() {
                continue;
            }
            let tail: Vec<char> = run.output.chars().rev().take(CHECK_TAIL_CHARS).collect();
            let tail: String = tail.into_iter().rev().collect();
            failed.push(c.id.clone());
            detail.push_str(&format!(
                "\n- {}: `{}` -> {}\n{}\n",
                c.id,
                c.how,
                run.status(),
                tail.trim()
            ));
        }
        if self.stopping() {
            return;
        }
        let key = (spec_id.to_owned(), task_id.to_owned());
        if failed.is_empty() {
            lock(&self.builds.check_tries).remove(&key);
            self.to_review(spec_id, task_id, session, head);
            return;
        }
        let tries = {
            let mut all = lock(&self.builds.check_tries);
            let n = all.entry(key.clone()).or_insert(0);
            *n += 1;
            *n
        };
        let names = failed.join(", ");
        if tries >= CHECK_ROUNDS {
            lock(&self.builds.check_tries).remove(&key);
            self.stop_task_at(
                spec_id,
                task_id,
                &[TaskState::Building],
                (None, Some(session)),
                &format!(
                    "its command checks still fail after {tries} tries: {names}. Last \
                     output:{detail}"
                ),
            );
            return;
        }
        let moved = self.specs.move_checked(
            spec_id,
            task_id,
            (session, head),
            TaskState::Building,
            Some(&format!(
                "{CHECKS_FAILED}: {names} (try {tries} of {CHECK_ROUNDS})"
            )),
            now_ms(),
        );
        if !matches!(moved, Ok(true)) {
            return;
        }
        self.spec_changed(
            spec_id,
            "spec.build",
            None,
            json!({ "spec": spec_id, "task": task_id, "checks_failed": failed }),
        );
        let prompt = format!(
            "From the flywheel hub: I ran this task's command checks on your branch at {} and \
             these failed (try {tries} of {CHECK_ROUNDS}):\n{detail}\nFix them on this same \
             branch, commit, then call mcp__flywheel__build_report again: the hub runs every \
             check again. If a failure is not from your work (a test that fails only now and \
             then), change nothing and call build_report again: the hub runs the checks again \
             on the same commit. If a check cannot pass as written, call build_report with status \
             \"blocked\" and say why; do not work around it.",
            &head[..8.min(head.len())]
        );
        if let Err(e) = self.send_or_queue(session, &prompt) {
            eprintln!("fw hub: telling {session} its checks failed: {e}");
        }
    }

    fn to_review(self: &Arc<Self>, spec_id: &str, task_id: &str, session: &str, head: &str) {
        let Ok(spec) = self.specs.get(spec_id).map(|r| r.spec) else {
            return;
        };
        let same = matches!(self.branch_of(session), Ok((_, _, now)) if now == head);
        if !same {
            let _ = self.specs.move_checked(
                spec_id,
                task_id,
                (session, head),
                TaskState::Building,
                Some("its branch moved while its checks ran"),
                now_ms(),
            );
            return;
        }
        let moved = self.specs.move_checked(
            spec_id,
            task_id,
            (session, head),
            TaskState::Review,
            None,
            now_ms(),
        );
        if !matches!(moved, Ok(true)) {
            return;
        }
        let task = self
            .specs
            .tasks(spec_id)
            .ok()
            .and_then(|t| t.into_iter().find(|t| t.task_id == task_id));
        let Some(task) = task else {
            return;
        };
        if let Some(review) = self.passed_review(&task) {
            self.decide_review(spec_id, task_id, None, &review);
            return;
        }
        if task.review_id.is_some() {
            let _ = self.specs.set_review(spec_id, task_id, None, None);
        }
        self.open_reviewer(&spec, &task);
        self.spec_changed(
            spec_id,
            "spec.build",
            Some(session),
            json!({ "spec": spec_id, "task": task_id, "checks": "passed" }),
        );
        self.emit(HubEvent::Sessions);
    }

    fn open_reviewer(self: &Arc<Self>, spec: &Spec, task: &SpecTask) {
        let (spec_id, task_id) = (spec.id.as_str(), task.task_id.as_str());
        match self.start_reviewer(spec, task) {
            Ok(Opened::Started(_)) => {}
            Ok(Opened::Waiting { request, .. }) => {
                let waiting = self.specs.move_task(
                    spec_id,
                    task_id,
                    &[TaskState::Review],
                    TaskState::Review,
                    Some(&format!(
                        "waiting for you to allow the reviewer's start (request {})",
                        request.id
                    )),
                    now_ms(),
                );
                if !matches!(waiting, Ok(true))
                    && let Ok(now) = self.specs.tasks(spec_id)
                    && let Some(t) = now.iter().find(|t| t.task_id == task_id)
                {
                    self.drop_start(t);
                }
            }
            Err(HubError::State(StateError::Conflict(_))) => {}
            Err(why) => {
                self.stop_task(
                    spec_id,
                    task_id,
                    &[TaskState::Review],
                    &format!("the reviewer could not start: {why}"),
                );
            }
        }
    }

    fn passed_review(&self, task: &SpecTask) -> Option<Review> {
        let review = self
            .reviews
            .get(task.review_id.as_deref()?)
            .ok()
            .flatten()?;
        (review.passes() && task.head.as_deref() == Some(review.head.as_str())).then_some(review)
    }

    fn branch_of(&self, session: &str) -> Result<(String, String, String), String> {
        let wt = self
            .store()
            .session(session)
            .ok()
            .and_then(|s| s.worktree.clone())
            .ok_or_else(|| "the builder has no worktree: nothing to review".to_owned())?;
        let head = git::commit_id(&wt.path, "HEAD")?;
        let tip = git::commit_id(&wt.path, &format!("refs/heads/{}", wt.branch))?;
        if tip != head {
            return Err(format!(
                "the builder's worktree is not on its branch {}: HEAD {} is not the branch tip {}; \
                 commit on {} and report again",
                wt.branch,
                &head[..8.min(head.len())],
                &tip[..8.min(tip.len())],
                wt.branch
            ));
        }
        let (found, base) = git::git_answer(&wt.path, &["merge-base", &wt.base, &head])?;
        if !found {
            return Err(format!(
                "branch {} shares no history with {}",
                wt.branch, wt.base
            ));
        }
        if base == head {
            return Err(format!(
                "the builder reported done with no commit on {}: nothing to review",
                wt.branch
            ));
        }
        Ok((wt.branch, base, head))
    }

    fn start_reviewer(self: &Arc<Self>, spec: &Spec, task: &SpecTask) -> Result<Opened, HubError> {
        let (Some(base), Some(head)) = (task.base.as_deref(), task.head.as_deref()) else {
            return Err(refused("the task has no branch to review"));
        };
        let (_, folder) = self.spec_workspace(&spec.folder)?;
        let (workspace_id, _) = self.spec_workspace(&spec.folder)?;
        let commits = git::range_commits(&folder, base, head, crate::reviews::MAX_COMMITS)
            .map_err(StateError::Invalid)?
            .len();
        let author = task
            .session_id
            .as_deref()
            .and_then(|s| self.store().session(s).ok().map(|r| r.name.clone()));
        let mut focus = format!(
            "Task {} of spec {} (the approved spec: {}). It must deliver:",
            task.task_id,
            spec.name,
            spec.export_path.as_deref().unwrap_or("not exported")
        );
        for c in &task.checks {
            focus.push_str(&format!("\n- {}: {}", c.id, c.text));
            if !c.how.is_empty() {
                focus.push_str(&format!(" (check, {}: {})", c.kind, c.how));
            }
        }
        focus.push_str(&format!(
            "\nThe builder's report: {}\nRead the spec's Decisions: they are binding. The hub \
             ran every command check above on this head and each passed: rerun one only if you \
             doubt what it proves. NOT_READY if a criterion is not met. Do not \
             run fw land: the hub lands the branch on a pass.",
            task.report.as_deref().unwrap_or("none")
        ));
        let prompt = review_prompt(base, head, commits, author.as_deref(), Some(&focus));
        let short = &head[..8.min(head.len())];
        let name = validate_name(&format!("review-{}", task.task_id))?;
        let pending = PendingStart {
            id: new_id(),
            workspace_id,
            name: Some(self.unique_session_name(&name)),
            kind: SessionKind::Claude,
            prompt: Some(prompt),
            folder: Some(folder),
            worktree: Some(WorktreeRequest {
                task: format!("review-{short}-{}", &new_id()[..4]),
                base: Some(head.to_owned()),
                at: None,
            }),
            in_worktree: None,
            launch: None,
            account: None,
            created_at: Utc::now(),
            labels: Default::default(),
            build_budget: None,
            top_level: false,
            reviewing: Some(head.to_owned()),
            spec: false,
        };
        let _flying = self.start_flying(&pending.id);
        let held = self
            .specs
            .claim_reviewer_start(
                &spec.id,
                &task.task_id,
                &format!("{}:{}", build::REVIEWER, pending.id),
            )
            .map_err(spec_err)?;
        if !held {
            return Err(StateError::Conflict(format!(
                "task {} moved on or has a reviewer starting already",
                task.task_id
            ))
            .into());
        }
        self.start_under_spec(spec, SpecRole::Review, pending)
    }

    pub(super) fn spec_review_recorded(self: &Arc<Self>, caller: &str, review: &Review) {
        let Ok(Some((spec_id, task))) = self.specs.task_of_reviewer(caller) else {
            return;
        };
        if task.state != TaskState::Review || task.head.as_deref() != Some(review.head.as_str()) {
            return;
        }
        let held = self.specs.set_review(
            &spec_id,
            &task.task_id,
            Some(review.head.as_str()),
            Some(&review.id),
        );
        if !matches!(held, Ok(true)) {
            return;
        }
        self.decide_review(&spec_id, &task.task_id, Some(caller), review);
    }

    fn decide_review(
        self: &Arc<Self>,
        spec_id: &str,
        task_id: &str,
        by: Option<&str>,
        review: &Review,
    ) {
        if review.passes() {
            let moved = self.specs.move_task(
                spec_id,
                task_id,
                &[TaskState::Review],
                TaskState::Landing,
                None,
                now_ms(),
            );
            if matches!(moved, Ok(true)) {
                self.spec_changed(
                    spec_id,
                    "spec.build",
                    by,
                    json!({ "spec": spec_id, "task": task_id, "review": review.id,
                            "verdict": review.verdict.as_str() }),
                );
                self.begin_landing(spec_id, task_id);
            }
            return;
        }
        let report = review.report.as_ref().map_or_else(String::new, |r| {
            format!(" Full review: {}.", r.stored.display())
        });
        let note = review
            .note
            .as_deref()
            .map_or_else(String::new, |n| format!(" {n}"));
        if self.send_back_to_builder(spec_id, task_id, by, review, &report, &note) {
            return;
        }
        self.stop_task(
            spec_id,
            task_id,
            &[TaskState::Review],
            &format!(
                "review {} is not READY: {} ({}).{report}{note}",
                review.id,
                review.verdict.as_str(),
                counts(review)
            ),
        );
    }

    fn send_back_to_builder(
        self: &Arc<Self>,
        spec_id: &str,
        task_id: &str,
        by: Option<&str>,
        review: &Review,
        report: &str,
        note: &str,
    ) -> bool {
        if self.stopping() {
            return false;
        }
        let builder = self
            .specs
            .tasks(spec_id)
            .ok()
            .and_then(|t| t.into_iter().find(|t| t.task_id == task_id))
            .and_then(|t| t.session_id)
            .filter(|sid| {
                self.store()
                    .sessions()
                    .iter()
                    .any(|s| s.id == *sid && running_agent(s))
            });
        let Some(builder) = builder else {
            return false;
        };
        let reason = format!(
            "{SENT_BACK}: review {} is not READY: {} ({}).{report}",
            review.id,
            review.verdict.as_str(),
            counts(review)
        );
        let round =
            match self
                .specs
                .send_back(spec_id, task_id, &builder, REVIEW_ROUNDS, &reason, now_ms())
            {
                Ok(Some(round)) => round,
                _ => return false,
            };
        self.spec_changed(
            spec_id,
            "spec.build",
            by,
            json!({ "spec": spec_id, "task": task_id, "review": review.id,
                    "verdict": review.verdict.as_str(), "sent_back": round }),
        );
        let prompt = format!(
            "From the flywheel hub: the read-only reviewer of your branch says {} ({}), review \
             round {round} of {REVIEW_ROUNDS}.{report}{note} Read the whole review and fix every \
             finding on this same branch in one pass (where a finding is wrong, say why in your \
             summary). Run your scoped checks, commit, then call mcp__flywheel__build_report \
             again: a fresh reviewer reads the new head. Do not start over.",
            review.verdict.as_str(),
            counts(review)
        );
        if let Err(e) = self.send_or_queue(&builder, &prompt) {
            eprintln!(
                "fw hub: sending review {} back to {builder}: {e}",
                review.id
            );
        }
        true
    }

    fn begin_landing(self: &Arc<Self>, spec: &str, task: &str) {
        if self.stopping() {
            return;
        }
        let key = (spec.to_owned(), task.to_owned());
        if !lock(&self.builds.landing).insert(key.clone()) {
            return;
        }
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("hub-spec-land".into())
            .spawn(move || {
                hub.land_task(&key.0, &key.1);
                lock(&hub.builds.landing).remove(&key);
            });
        if let Err(e) = spawned {
            lock(&self.builds.landing).remove(&(spec.to_owned(), task.to_owned()));
            self.stop_task(
                spec,
                task,
                &[TaskState::Landing],
                &format!("cannot start the landing: {e}"),
            );
        }
    }

    fn land_task(self: &Arc<Self>, spec_id: &str, task_id: &str) {
        let stop = |why: String| {
            self.stop_task(spec_id, task_id, &[TaskState::Landing], &why);
        };
        let Some(work) = self.spec_work() else {
            return stop("this hub cannot land: it runs without flywheel".into());
        };
        let _one = lock(&LAND_ONE);
        if self.stopping() {
            return;
        }
        let Ok(record) = self.specs.get(spec_id) else {
            return;
        };
        let task = self
            .specs
            .tasks(spec_id)
            .ok()
            .and_then(|t| t.into_iter().find(|t| t.task_id == task_id));
        let Some(task) = task.filter(|t| t.state == TaskState::Landing) else {
            return;
        };
        let entered = task.updated_at;
        let Some((branch, head)) = task.branch.zip(task.head) else {
            return stop("the task has no branch to land".into());
        };
        let folder = &record.spec.folder;
        if landed_already(folder, &head) {
            return self.task_landed(spec_id, task_id, &branch);
        }
        match git::commit_id(folder, &format!("refs/heads/{branch}")) {
            Ok(tip) if tip == head => {}
            Ok(tip) => {
                return stop(format!(
                    "branch {branch} moved since the review: its tip {} is not the reviewed \
                     head {}; nothing was landed",
                    &tip[..8.min(tip.len())],
                    &head[..8.min(head.len())]
                ));
            }
            Err(e) => return stop(format!("cannot read branch {branch} before landing: {e}")),
        }
        let argv = work.land_command(&record.spec.folder, &branch, task_id);
        let Some((program, rest)) = argv.split_first() else {
            return stop("no land command".into());
        };
        let out = std::process::Command::new(program)
            .args(rest)
            .current_dir(&record.spec.folder)
            .stdin(std::process::Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => self.task_landed(spec_id, task_id, &branch),
            Ok(_) if landed_already(folder, &head) => self.task_landed(spec_id, task_id, &branch),
            Ok(o) => {
                let mut said = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                let stdout = String::from_utf8_lossy(&o.stdout).trim().to_owned();
                if !stdout.is_empty() {
                    said = format!("{stdout}\n{said}").trim().to_owned();
                }
                if said.contains("the task claim for")
                    && said.contains("is held by")
                    && now_ms() - entered < CLAIM_WAIT_MS
                {
                    return;
                }
                let tail: Vec<char> = said.chars().rev().take(LAND_TAIL_CHARS).collect();
                let tail: String = tail.into_iter().rev().collect();
                stop(format!(
                    "fw land {branch} failed ({}): {tail}",
                    o.status
                        .code()
                        .map_or_else(|| "killed".to_owned(), |c| format!("exit {c}"))
                ));
            }
            Err(e) => stop(format!("cannot run {program}: {e}")),
        }
    }

    fn task_landed(self: &Arc<Self>, spec_id: &str, task_id: &str, branch: &str) {
        let moved = self.specs.move_task(
            spec_id,
            task_id,
            &[TaskState::Landing],
            TaskState::Landed,
            None,
            now_ms(),
        );
        if !matches!(moved, Ok(true)) {
            return;
        }
        self.spec_changed(
            spec_id,
            "spec.build",
            None,
            json!({ "spec": spec_id, "task": task_id, "landed": branch }),
        );
        self.spec_finish(spec_id);
        if let Err(e) = self.spec_build_next(spec_id) {
            eprintln!("fw hub: spec {spec_id}: starting its next builder: {e}");
        }
    }

    fn spec_finish(&self, id: &str) {
        let (Ok(record), Ok(tasks)) = (self.specs.get(id), self.specs.tasks(id)) else {
            return;
        };
        if record.spec.landed_at.is_some()
            || tasks.is_empty()
            || tasks.iter().any(|t| t.state != TaskState::Landed)
        {
            return;
        }
        let now = now_ms();
        let sessions = self.specs.build_sessions(id).unwrap_or_default();
        let cost: f64 = sessions
            .iter()
            .filter_map(|(sid, ..)| self.telemetry().snapshot(sid))
            .filter_map(|snap| snap.usage.and_then(|u| u.cost_usd))
            .sum();
        let minutes = (now - record.spec.approved_at.unwrap_or(now) + 30_000) / 60_000;
        let kept = self.specs.landed(
            id,
            now,
            i64::try_from(sessions.len()).unwrap_or(i64::MAX),
            minutes.max(0),
            cost.max(0.0),
        );
        match kept {
            Ok(()) => self.spec_changed(
                id,
                "spec.built",
                None,
                json!({ "spec": id, "sessions": sessions.len(), "minutes": minutes,
                        "cost_usd": cost }),
            ),
            Err(e) => eprintln!("fw hub: spec {id}: recording what it took: {e:?}"),
        }
    }

    pub(super) fn built_view(&self, record: &specs::SpecRecord) -> Value {
        let manual: Vec<Value> = record
            .draft
            .as_ref()
            .map(|d| {
                d.body
                    .criteria
                    .iter()
                    .filter_map(|c| {
                        let check = c.check.as_ref().filter(|k| k.kind == "manual")?;
                        Some(json!({ "id": c.id, "text": c.text, "how": check.how }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "landed_at": record.spec.landed_at,
            "sessions": record.spec.actual_sessions,
            "minutes": record.spec.actual_minutes,
            "cost_usd": record.spec.actual_cost_usd,
            "manual": manual,
        })
    }

    pub fn spec_retry(self: &Arc<Self>, id: &str) -> Result<Value, HubError> {
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state != specs::SpecState::Approved {
            return Err(StateError::Invalid(format!(
                "spec {} is not approved: it has no build to retry",
                record.spec.name
            ))
            .into());
        }
        let tasks = self.specs.tasks(id).map_err(spec_err)?;
        let stopped: Vec<&SpecTask> = tasks
            .iter()
            .filter(|t| t.state == TaskState::Stopped)
            .collect();
        if stopped.is_empty() {
            return Err(StateError::Conflict(format!(
                "spec {} has no stopped task: nothing to retry (retried already, or still running)",
                record.spec.name
            ))
            .into());
        }
        let mut retried = 0;
        for task in stopped {
            let _one = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            let resume = task.branch.as_deref().is_some_and(|b| {
                git::commit_id(&record.spec.folder, &format!("refs/heads/{b}")).is_ok()
            });
            let moved = self.specs.move_task(
                id,
                &task.task_id,
                &[TaskState::Stopped],
                TaskState::Pending,
                task.reason.as_deref().filter(|_| resume),
                now_ms(),
            );
            if !matches!(moved, Ok(true)) {
                continue;
            }
            let cleared = if resume {
                let keep = self.passed_review(task).is_some();
                self.specs
                    .resume_task(id, &task.task_id, keep)
                    .map_err(spec_err)?
            } else {
                self.specs.reset_task(id, &task.task_id).map_err(spec_err)?
            };
            if !cleared {
                continue;
            }
            retried += 1;
            drop(_one);
            self.spec_changed(
                id,
                "spec.build",
                None,
                json!({ "spec": id, "task": task.task_id, "retried": true }),
            );
        }
        if retried == 0 {
            return Err(StateError::Conflict(format!(
                "spec {}'s stopped tasks moved on already (retried, or the build was withdrawn)",
                record.spec.name
            ))
            .into());
        }
        self.spec_build_next(id)?;
        self.spec_view(id)
    }

    pub fn spec_withdraw(self: &Arc<Self>, id: &str) -> Result<Value, HubError> {
        let _one = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state == specs::SpecState::Withdrawn {
            return Err(StateError::Conflict(format!(
                "spec {} is withdrawn already",
                record.spec.name
            ))
            .into());
        }
        if record.spec.state != specs::SpecState::Approved {
            let reviews = self
                .specs
                .withdraw_unapproved(id, now_ms())
                .map_err(spec_err)?
                .map_err(StateError::Conflict)?;
            for r in &reviews {
                if let Some(start) = r.start_id.as_deref() {
                    self.drop_start_key(start);
                }
                if let Some(sid) = r.session_id.as_deref() {
                    self.stop_session(sid);
                }
            }
            self.spec_changed(
                id,
                "spec.build",
                None,
                json!({ "spec": id, "withdrawn": true }),
            );
            self.emit(HubEvent::Sessions);
            return self.spec_view(id);
        }
        let tasks = self
            .specs
            .withdraw(id, now_ms())
            .map_err(spec_err)?
            .map_err(StateError::Conflict)?;
        for t in &tasks {
            if t.state == TaskState::Building || t.state == TaskState::Review {
                for sid in t.session_id.iter().chain(&t.reviewer_id) {
                    self.stop_session(sid);
                }
            }
            self.drop_start(t);
            let _ = std::fs::remove_file(&t.path);
        }
        self.spec_changed(
            id,
            "spec.build",
            None,
            json!({ "spec": id, "withdrawn": true }),
        );
        self.emit(HubEvent::Sessions);
        self.spec_view(id)
    }

    pub fn spec_reopen(self: &Arc<Self>, id: &str) -> Result<Value, HubError> {
        let _one = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state != specs::SpecState::Approved {
            return Err(StateError::Invalid(format!(
                "spec {} is {}: only an approved spec is reopened",
                record.spec.name,
                record.spec.state.as_str()
            ))
            .into());
        }
        let flying = self.specs.tasks(id).map_err(spec_err)?.iter().any(|t| {
            t.start_id
                .as_deref()
                .is_some_and(|s| self.start_flying_now(s))
        });
        if flying {
            return Err(StateError::Conflict(format!(
                "a builder of spec {} is starting: it cannot be reopened (try again in a moment)",
                record.spec.name
            ))
            .into());
        }
        let (spec, tasks) = self
            .specs
            .reopen(id, now_ms())
            .map_err(spec_err)?
            .map_err(StateError::Conflict)?;
        for t in &tasks {
            self.drop_start(t);
            let _ = std::fs::remove_file(&t.path);
        }
        if let Some(export) = spec.export_path.as_deref() {
            let _ = std::fs::remove_file(export);
        }
        let sent = self.to_spec_session(
            spec.session_id.as_deref(),
            &specs::reopen_prompt(&spec.name, record.draft.as_ref().map(|d| d.version)),
        );
        self.spec_changed(
            id,
            "spec.reopened",
            spec.session_id.as_deref(),
            json!({ "spec": id }),
        );
        self.emit(HubEvent::Sessions);
        let mut out = self.spec_view(id)?;
        out["delivery"] = sent;
        Ok(out)
    }

    fn drop_start(&self, task: &SpecTask) {
        if let Some(start) = task.start_id.as_deref() {
            self.drop_start_key(start);
        }
    }

    pub(super) fn drop_start_key(&self, start: &str) {
        let held = self.store().sessions().iter().find_map(|s| {
            s.start_requests
                .iter()
                .find(|r| start.ends_with(&r.id))
                .map(|r| (s.id.clone(), r.id.clone()))
        });
        if let Some((holder, request)) = held {
            let _ = self.store().remove_start_request(&holder, &request);
            self.emit(HubEvent::Sessions);
        }
    }

    pub(super) fn build_holds(&self) -> Vec<Hold> {
        let Ok(records) = self.specs.list() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for record in records
            .iter()
            .filter(|r| r.spec.state == specs::SpecState::Approved)
        {
            let Ok(tasks) = self.specs.tasks(&record.spec.id) else {
                continue;
            };
            let Some(task) = tasks.iter().find(|t| t.state == TaskState::Stopped) else {
                continue;
            };
            let session = record.spec.session_id.clone();
            let session_name = session
                .as_deref()
                .and_then(|s| self.store().session(s).ok().map(|r| r.name.clone()));
            out.push(Hold {
                id: format!("spec-build:{}", record.spec.id),
                kind: HoldKind::Spec,
                cause: record.spec.name.clone(),
                session,
                session_name,
                folder: Some(record.spec.folder.clone()),
                question: format!(
                    "build stopped at {}: {}",
                    task.task_id,
                    task.reason.as_deref().unwrap_or("no reason kept")
                ),
                recommendation: Some("retry".into()),
                answers: vec!["retry".into(), "withdraw".into()],
                since: task.updated_at,
            });
        }
        out
    }

    pub(super) fn answer_build_hold(
        self: &Arc<Self>,
        id: &str,
        answer: &str,
    ) -> Result<String, HubError> {
        let spec = id.strip_prefix("spec-build:").unwrap_or(id);
        match answer.trim().to_ascii_lowercase().as_str() {
            "retry" => self
                .spec_retry(spec)
                .map(|_| "retrying: a builder picks the stopped work up".to_owned()),
            "withdraw" => self.spec_withdraw(spec).map(|_| "withdrawn".to_owned()),
            other => {
                Err(StateError::Invalid(format!("{other:?}: answer retry or withdraw")).into())
            }
        }
    }

    pub fn set_spec_store_hook(&self, hook: Option<specs::StoreHook>) {
        self.specs.set_hook(hook);
    }

    pub fn spec_builds_resume(self: &Arc<Self>) {
        self.spec_build_tick_at(now_ms());
    }

    pub(crate) fn spec_build_tick(self: &Arc<Self>) {
        if self.specs.hooked() {
            return;
        }
        let now = now_ms();
        let last = self.builds.last_tick.load(Ordering::Relaxed);
        if now - last < TICK_EVERY_MS
            || self
                .builds
                .last_tick
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        self.spec_build_tick_at(now);
    }

    pub(super) fn stopping(&self) -> bool {
        self.queue_runtime().is_stopped()
    }

    pub(super) fn session_gone(&self, sid: &str) -> Option<String> {
        match self.store().session(sid) {
            Err(_) => Some(format!("session {sid} no longer exists")),
            Ok(r) if matches!(r.state, SessionState::Exited { .. }) => {
                Some(format!("session {} ended", r.name))
            }
            Ok(_) => None,
        }
    }

    pub(super) fn quiet_for(&self, sid: &str, since: i64, now: i64) -> i64 {
        let seen = self.telemetry().snapshot(sid).map_or(0, |s| s.last_ts);
        now - since.max(seen).max(self.builds.opened)
    }

    fn rest_without_report(self: &Arc<Self>, spec: &str, t: &SpecTask, sid: &str, now: i64) {
        let Some(status) = self.agent_status(sid) else {
            return;
        };
        let since = status.since.timestamp_millis();
        if !matches!(status.state, State::Done | State::Idle) || now - since < NUDGE_AFTER_MS {
            return;
        }
        if !lock(&self.builds.nudged).insert(format!("{sid}:{since}")) {
            return;
        }
        if self.committed_unreported(t, sid) {
            let summary = t.report.as_deref().filter(|r| !r.trim().is_empty());
            if let Err(e) = self.submit_done(spec, t, sid, summary.unwrap_or(UNREPORTED)) {
                eprintln!(
                    "fw hub: spec {spec}: taking {}'s branch as done: {e:?}",
                    t.task_id
                );
                let free = t.reason.as_deref().is_none_or(|r| r.starts_with(REFUSED));
                if matches!(e, HubError::State(StateError::Invalid(_))) && free {
                    let _ = self.specs.move_task(
                        spec,
                        &t.task_id,
                        &[TaskState::Building],
                        TaskState::Building,
                        Some(&format!("{REFUSED}: {e}")),
                        now_ms(),
                    );
                    let prompt = format!(
                        "From the flywheel hub: your turn ended with your work committed, so I \
                         took task {} as done, but it cannot go on: {e}",
                        t.task_id
                    );
                    if let Err(e) = self.send_or_queue(sid, &prompt) {
                        eprintln!("fw hub: telling {sid} its branch was refused: {e}");
                    }
                }
            }
            return;
        }
        let prompt = "From the flywheel hub: your turn ended, but the build of your task only \
                      moves on when your work is committed on a clean worktree, or you call \
                      mcp__flywheel__build_report {status, summary}. If the work is done, \
                      commit it and call build_report with status \"done\"; if you cannot go \
                      on, with status \"blocked\" and why. Otherwise carry on with the task.";
        if let Err(e) = self.send_or_queue(sid, prompt) {
            eprintln!("fw hub: telling {sid} to report: {e}");
        }
    }

    fn committed_unreported(&self, t: &SpecTask, sid: &str) -> bool {
        let Ok((_, _, head)) = self.branch_of(sid) else {
            return false;
        };
        let clean = self
            .store()
            .session(sid)
            .ok()
            .and_then(|s| s.worktree.as_ref().map(|w| w.path.clone()))
            .is_some_and(|path| unclean(&path).is_none());
        t.head.as_deref() != Some(head.as_str()) && clean
    }

    pub fn spec_build_tick_at(self: &Arc<Self>, now: i64) {
        if self.stopping() {
            return;
        }
        self.draft_reviews_tick(now);
        let ids = self.specs.live_builds().unwrap_or_default();
        for id in ids {
            if self.stopping() {
                return;
            }
            let Ok(tasks) = self.specs.tasks(&id) else {
                continue;
            };
            for t in &tasks {
                self.look_at(&id, t, now);
            }
            if let Err(e) = self.spec_build_next(&id) {
                eprintln!("fw hub: spec {id}: starting its next builder: {e}");
            }
        }
        self.spec_cleanup_tick();
    }

    pub(super) fn spec_build_guard(&self, id: &str) -> Option<std::sync::MutexGuard<'_, ()>> {
        let is_build = [build::BUILDER, build::REVIEWER].iter().any(|role| {
            matches!(
                self.specs.task_of_start(&format!("{role}:{id}")),
                Ok(Some(_))
            )
        });
        (is_build || self.is_draft_review_start(id))
            .then(|| BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn start_flying_now(&self, start: &str) -> bool {
        lock(&self.builds.flying)
            .iter()
            .any(|id| start.ends_with(id.as_str()))
    }

    pub(crate) fn start_flying(&self, id: &str) -> Flying<'_> {
        lock(&self.builds.flying).insert(id.to_owned());
        Flying {
            runtime: &self.builds,
            id: id.to_owned(),
        }
    }

    pub(super) fn start_held(&self, start: &str) -> bool {
        if lock(&self.builds.flying)
            .iter()
            .any(|id| start.ends_with(id.as_str()))
        {
            return true;
        }
        self.store()
            .sessions()
            .iter()
            .any(|s| s.start_requests.iter().any(|r| start.ends_with(&r.id)))
    }

    fn look_at(self: &Arc<Self>, spec: &str, t: &SpecTask, now: i64) {
        if self.stopping() {
            return;
        }
        let quiet = format!("quiet for {} minutes without reporting", QUIET_MS / 60_000);
        match t.state {
            TaskState::Building => {
                let Some(sid) = t.session_id.as_deref() else {
                    return;
                };
                let key = (spec.to_owned(), t.task_id.clone());
                if lock(&self.builds.checking).get(&key).map(String::as_str) == Some(sid) {
                    return;
                }
                if t.reason.as_deref() == Some(CHECKING) && self.resume_checks(spec, t) {
                    return;
                }
                if let Some(gone) = self.session_gone(sid) {
                    self.stop_task_at(
                        spec,
                        &t.task_id,
                        &[TaskState::Building],
                        (None, Some(sid)),
                        &match t.reason.as_deref() {
                            Some(CHECKING) => format!(
                                "the builder's {gone}, so the checks of its reported head cannot \
                                 run again: Retry starts a builder on its branch"
                            ),
                            _ => format!("the builder's {gone} before it reported"),
                        },
                    );
                } else if self.quiet_for(sid, t.updated_at, now) >= QUIET_MS {
                    self.stop_task_at(
                        spec,
                        &t.task_id,
                        &[TaskState::Building],
                        (None, Some(sid)),
                        &match t.reason.as_deref().filter(|r| r.starts_with(REFUSED)) {
                            Some(refused) => format!("the builder was {quiet} after {refused}"),
                            None => format!("the builder was {quiet}"),
                        },
                    );
                } else {
                    self.rest_without_report(spec, t, sid, now);
                }
            }
            TaskState::Starting => {
                let held = t.start_id.as_deref().is_some_and(|s| self.start_held(s));
                if !held {
                    self.stop_task_at(
                        spec,
                        &t.task_id,
                        &[TaskState::Starting],
                        (t.start_id.as_deref(), None),
                        "the builder's start request is gone (the session that held it was \
                         removed): Retry starts it again",
                    );
                }
            }
            TaskState::Review if t.review_id.is_some() => {
                let review = t
                    .review_id
                    .as_deref()
                    .and_then(|r| self.reviews.get(r).ok().flatten());
                match review {
                    Some(r) if t.head.as_deref() == Some(r.head.as_str()) => {
                        self.decide_review(spec, &t.task_id, None, &r);
                    }
                    _ => {
                        self.stop_task(
                            spec,
                            &t.task_id,
                            &[TaskState::Review],
                            "the recorded review cannot be read: Retry starts the task again",
                        );
                    }
                }
            }
            TaskState::Review => match (t.reviewer_id.as_deref(), t.start_id.as_deref()) {
                (Some(sid), _) if t.review_id.is_none() => {
                    if let Some(gone) = self.session_gone(sid) {
                        self.stop_task_at(
                            spec,
                            &t.task_id,
                            &[TaskState::Review],
                            (None, Some(sid)),
                            &format!("the reviewer's {gone} before it recorded a verdict"),
                        );
                    } else if self.quiet_for(sid, t.updated_at, now) >= QUIET_MS {
                        self.stop_task_at(
                            spec,
                            &t.task_id,
                            &[TaskState::Review],
                            (None, Some(sid)),
                            &format!("the reviewer was {quiet}"),
                        );
                    }
                }
                (None, start)
                    if now - t.updated_at > START_GRACE_MS
                        && start.is_none_or(|s| !self.start_held(s)) =>
                {
                    let ours = self
                        .specs
                        .drop_lost_reviewer_start(spec, &t.task_id, start)
                        .is_ok_and(|taken| taken);
                    if ours && let Ok(record) = self.specs.get(spec) {
                        self.open_reviewer(&record.spec, t);
                        self.emit(HubEvent::Sessions);
                    }
                }
                _ => {}
            },
            TaskState::Landing => self.begin_landing(spec, &t.task_id),
            _ => {}
        }
    }
}
