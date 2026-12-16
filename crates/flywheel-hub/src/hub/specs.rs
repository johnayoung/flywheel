use super::starts::{Opened, running_agent};
use super::{CreateSession, Hub, HubError, HubEvent, SessionView};
use crate::agent::{AgentLaunch, SessionKind};
use crate::config::SpecRole;
use crate::fanout::GraderSpec;
use crate::fanout::promote::{TaskDraft, TaskFilePlan, TaskWritten};
use crate::flywheel::{FlywheelProvider, LandingRules};
use crate::holds::{Hold, HoldKind};
use crate::specs::build::{self, PlannedTask, SpecTask, TaskState};
use crate::specs::{self, Answer, Poster, Spec, SpecError, SpecRecord};
use crate::state::{
    PendingStart, SessionRecord, StartPolicy, StateError, WorktreeRequest, new_id, validate_name,
};
use crate::telemetry::now_ms;
use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub trait SpecWork: Send + Sync {
    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String>;
    fn plan_task(&self, folder: &Path, draft: &TaskDraft) -> Result<TaskFilePlan, String>;
    fn write_task(
        &self,
        folder: &Path,
        draft: &TaskDraft,
        contents: &str,
    ) -> Result<TaskWritten, String>;
    fn land_command(&self, folder: &Path, branch: &str, task: &str) -> Vec<String>;
    fn check_command(&self, how: &str) -> String {
        how.to_owned()
    }
    fn landing_rules(&self, _folder: &Path) -> LandingRules {
        LandingRules::default()
    }
    fn protected_among(&self, _folder: &Path, _paths: &[String]) -> Vec<String> {
        Vec::new()
    }
}

pub struct ViaProvider<'a>(pub &'a dyn FlywheelProvider);

impl SpecWork for ViaProvider<'_> {
    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String> {
        self.0.export_spec(folder, slug, markdown)
    }
    fn plan_task(&self, folder: &Path, draft: &TaskDraft) -> Result<TaskFilePlan, String> {
        self.0.plan_task(folder, draft)
    }
    fn write_task(
        &self,
        folder: &Path,
        draft: &TaskDraft,
        contents: &str,
    ) -> Result<TaskWritten, String> {
        self.0.write_task(folder, draft, contents)
    }
    fn land_command(&self, folder: &Path, branch: &str, task: &str) -> Vec<String> {
        self.0.land_command(folder, branch, task)
    }
    fn landing_rules(&self, folder: &Path) -> LandingRules {
        self.0.landing_rules(folder)
    }
    fn protected_among(&self, folder: &Path, paths: &[String]) -> Vec<String> {
        self.0.protected_among(folder, paths)
    }
}

pub struct OwnedProvider(pub Arc<dyn FlywheelProvider>);

impl SpecWork for OwnedProvider {
    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String> {
        ViaProvider(self.0.as_ref()).export_spec(folder, slug, markdown)
    }
    fn plan_task(&self, folder: &Path, draft: &TaskDraft) -> Result<TaskFilePlan, String> {
        self.0.plan_task(folder, draft)
    }
    fn write_task(
        &self,
        folder: &Path,
        draft: &TaskDraft,
        contents: &str,
    ) -> Result<TaskWritten, String> {
        self.0.write_task(folder, draft, contents)
    }
    fn land_command(&self, folder: &Path, branch: &str, task: &str) -> Vec<String> {
        self.0.land_command(folder, branch, task)
    }
    fn landing_rules(&self, folder: &Path) -> LandingRules {
        self.0.landing_rules(folder)
    }
    fn protected_among(&self, folder: &Path, paths: &[String]) -> Vec<String> {
        self.0.protected_among(folder, paths)
    }
}

const COMMAND_CHECK_RULE: &str = "a command check is one shell command line whose exit status is \
     the result; put any explanation in the criterion text, not in the check; a check that \
     needs several steps is a script or test the work adds, called by one command; a check \
     keeps its output (what it prints on failure is all its builder is told) and is not the \
     project's whole test suite, which the landing runs anyway";

enum CheckFailure {
    Checks(Vec<String>),
    Task { id: String, why: String },
}

pub const SPEC_TASK_LABEL: &str = "fw.spec_task";
pub const SPEC_SESSION_LABEL: &str = "fw.spec_session";

pub(super) static BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn task_draft(spec: &Spec, task: &PlannedTask, export: &Path) -> TaskDraft {
    let mut tags = vec![
        format!("spec-{}", spec.name),
        format!(
            "milestone:{}",
            crate::fanout::promote::slug(&task.milestone, 40)
        ),
    ];
    tags.extend(task.criteria().into_iter().map(|c| format!("delivers:{c}")));
    TaskDraft {
        task_id: task.id.clone(),
        phase: Some(spec.name.clone()),
        goal: task.goal.clone(),
        notes: task.notes.clone(),
        relevant: Vec::new(),
        constraints: vec![
            "Build only this task: the spec's other tasks are built separately.".into(),
            "Follow the Decisions table of the approved spec; its decisions are binding.".into(),
            "If a criterion cannot be met as written, stop and say so; do not work around it."
                .into(),
        ],
        references: vec![format!(
            "{} -- the approved spec (its criteria, decisions, and milestones)",
            export.display()
        )],
        non_goals: Vec::new(),
        edge_cases: Vec::new(),
        tags,
        graders: task
            .checks
            .iter()
            .filter(|c| c.kind == "command")
            .map(|c| GraderSpec {
                run: c.how.clone(),
                name: Some(c.id.clone()),
                held_out: false,
            })
            .collect(),
        protect: Vec::new(),
        prerequisites: task.prerequisites.clone(),
    }
}

pub(super) fn spec_err(e: SpecError) -> HubError {
    match e {
        SpecError::NotFound(m) => StateError::NotFound(m).into(),
        SpecError::Invalid(m) => StateError::Invalid(m).into(),
        SpecError::Store(m) => HubError::Internal(m),
    }
}

fn delivered(result: Result<crate::queue::Delivery, HubError>) -> Value {
    match result {
        Ok(crate::queue::Delivery::Pasted { .. }) => json!({ "delivered": "sent" }),
        Ok(crate::queue::Delivery::Queued { .. }) => json!({ "delivered": "queued" }),
        Err(e) => json!({ "delivered": false, "error": e.to_string() }),
    }
}

const SPEC_SESSION_NAME: &str = "spec";

fn is_start_name(name: &str) -> bool {
    name.strip_prefix(SPEC_SESSION_NAME).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix(' ')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn spec_session_name(slug: &str) -> String {
    format!("spec-{slug}")
}

impl Hub {
    pub(super) fn spec_changed(&self, id: &str, event: &str, session: Option<&str>, data: Value) {
        self.log_hub_event(event, session, data);
        self.emit(HubEvent::Spec { id: id.to_owned() });
    }

    pub(crate) fn agent_spec_ask(&self, session: &str, args: &Value) -> Result<String, HubError> {
        let ask = specs::parse_ask(args).map_err(StateError::Invalid)?;
        let folder = self.store().session(session)?.folder().to_path_buf();
        let asked = self
            .specs
            .ask(session, &folder, &ask, now_ms())
            .map_err(spec_err)?;
        let named_by_start = self
            .store()
            .session(session)
            .is_ok_and(|s| is_start_name(&s.name));
        if asked.created && named_by_start {
            let name = self.unique_session_name(&spec_session_name(&asked.spec.name));
            if let Err(e) = self.rename_session(session, &name) {
                eprintln!("fw hub: spec {}: naming its session: {e}", asked.spec.name);
            }
        }
        self.spec_changed(
            &asked.spec.id,
            "spec.asked",
            Some(session),
            json!({ "spec": asked.spec.id, "batch": asked.batch, "questions": ask.questions.len(),
                    "updated": asked.updated }),
        );
        Ok(format!(
            "{}\n{}",
            json!({ "spec": asked.spec.id, "batch": asked.batch }),
            specs::ASK_RECORDED
        ))
    }

    pub fn spec_poster(&self, agent: Option<(&str, &str)>) -> Poster {
        agent
            .filter(|(session, secret)| self.agent_authenticated(session, secret))
            .and_then(|(session, _)| {
                let store = self.store();
                let record = store.session(session).ok()?;
                Some(Poster::Session {
                    id: session.to_owned(),
                    name: record.name.clone(),
                })
            })
            .unwrap_or(Poster::You)
    }

    pub(crate) fn agent_spec_start(
        self: &Arc<Self>,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let request = args
            .get("request")
            .and_then(Value::as_str)
            .ok_or_else(|| StateError::Invalid("request is missing".into()))?;
        let request = Self::checked_request(request)?;
        let from = self.store().session(session)?.clone();
        if !from.runs_agent() {
            return Err(StateError::Invalid(format!(
                "{} is not an agent session: only an agent starts sessions",
                from.name
            ))
            .into());
        }
        let policy = self.start_policy(&from);
        if policy == StartPolicy::Off {
            return Err(StateError::Invalid(format!(
                "starting sessions is off for {} (its start-sessions setting, or hub.toml \
                 agent_starts.policy); ask the operator to start the spec, or hand off",
                from.name
            ))
            .into());
        }
        let account = self.start_account(&from, None)?;
        self.quota_gate(from.kind, account.as_deref())?;
        let folder = args
            .get("folder")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map_or_else(|| from.folder().to_path_buf(), |f| from.folder().join(f));
        let (workspace_id, folder) = self.spec_workspace(&folder)?;
        let pending = PendingStart {
            id: new_id(),
            workspace_id,
            name: Some(SPEC_SESSION_NAME.to_owned()),
            kind: from.kind,
            prompt: Some(specs::start_prompt(request)),
            folder: Some(folder),
            worktree: None,
            in_worktree: None,
            launch: None,
            account,
            created_at: Utc::now(),
            labels: Default::default(),
            build_budget: from.no_build_budget.then_some(false),
            top_level: true,
            reviewing: None,
            spec: true,
        };
        let pending = PendingStart {
            launch: self.role_launch(pending.kind, SpecRole::Spec),
            ..pending
        };
        Ok(match self.decide_start(&from, policy, pending)? {
            Opened::Started(view) => format!(
                "{}\nSpec session started; the operator answers its questions in the Specs view.",
                json!({ "session": view.record.id })
            ),
            Opened::Waiting { request, .. } => format!(
                "Waiting for the operator (request {}). You will get a message when the spec \
                 session starts or is declined. Keep working.",
                request.id
            ),
        })
    }

    pub(super) fn spec_posted(
        &self,
        from: &SessionRecord,
        pending: &PendingStart,
        view: &SessionView,
    ) {
        self.spec_linked(pending, view);
        if !pending.spec {
            return;
        }
        let poster = Poster::Session {
            id: from.id.clone(),
            name: from.name.clone(),
        };
        let id = &view.record.id;
        if let Err(e) = self.specs.post(id, &poster) {
            eprintln!("fw hub: spec session {id}: recording its poster: {e:?}");
        }
        self.log_hub_event(
            "spec.started",
            Some(id),
            json!({ "folder": pending.folder }),
        );
    }

    pub fn agent_spec_draft(
        self: &Arc<Self>,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let draft = specs::parse_draft(args.get("draft").unwrap_or(&Value::Null))
            .map_err(StateError::Invalid)?;
        if let Some(work) = self.spec_work() {
            self.draft_checks_load(session, &draft, work.as_ref())?;
        }
        let (spec, version) = self
            .specs
            .draft(session, &draft, now_ms())
            .map_err(spec_err)?;
        self.spec_changed(
            &spec.id,
            "spec.drafted",
            Some(session),
            json!({ "spec": spec.id, "version": version }),
        );
        if spec.state == specs::SpecState::Ready {
            self.draft_reviews_begin(&spec.id);
        }
        Ok(format!(
            "{}\nDraft v{version} recorded; the operator reads it in the Specs view.",
            json!({ "spec": spec.id, "version": version })
        ))
    }

    fn draft_checks_load(
        &self,
        session: &str,
        draft: &specs::Draft,
        work: &dyn SpecWork,
    ) -> Result<(), HubError> {
        let Some(spec) = self
            .specs
            .bound(session)
            .map_err(spec_err)?
            .filter(|spec| !spec.state.is_locked())
        else {
            return Ok(());
        };
        let planned = build::plan(&spec.name, draft);
        match Self::check_failures(work, &spec, &planned) {
            Err(CheckFailure::Checks(lines)) => Err(StateError::Invalid(format!(
                "draft refused, nothing was recorded (the last draft stands): {}; \
                 {COMMAND_CHECK_RULE}. The hub refuses a check that does not parse as shell or \
                 that runs the project's landing gate; prose that happens to parse is not caught \
                 here, and the draft reviewer reports it. Fix these and call spec_draft again.",
                lines.join("; ")
            ))
            .into()),
            _ => Ok(()),
        }
    }

    pub fn specs_list(&self) -> Result<Vec<Value>, HubError> {
        let records = self.specs.list().map_err(spec_err)?;
        Ok(records.iter().map(specs::summary).collect())
    }

    pub fn spec_view(&self, id: &str) -> Result<Value, HubError> {
        let record = self.specs.get(id).map_err(spec_err)?;
        Ok(self.view_of(&record))
    }

    pub(super) fn session_ref(&self, sid: &str) -> Value {
        let (name, live, launched) = {
            let store = self.store();
            match store.session(sid) {
                Ok(r) => (
                    r.name.clone(),
                    running_agent(r),
                    r.launch.as_ref().and_then(|l| l.model.clone()),
                ),
                Err(_) => (sid.to_owned(), false, None),
            }
        };
        let reported = self.telemetry().snapshot(sid).and_then(|s| s.model);
        json!({ "id": sid, "name": name, "live": live,
                "model": reported.clone().or(launched), "model_reported": reported.is_some() })
    }

    fn view_of(&self, record: &SpecRecord) -> Value {
        let session = record
            .spec
            .session_id
            .as_deref()
            .map(|sid| self.session_ref(sid));
        let tasks: Vec<Value> = self
            .specs
            .tasks(&record.spec.id)
            .unwrap_or_default()
            .iter()
            .filter(|_| record.spec.state.is_locked())
            .map(|t| {
                let mut v = serde_json::to_value(t).unwrap_or(Value::Null);
                v["session"] = t
                    .session_id
                    .as_deref()
                    .map_or(Value::Null, |sid| self.session_ref(sid));
                v["reviewer"] = t
                    .reviewer_id
                    .as_deref()
                    .map_or(Value::Null, |sid| self.session_ref(sid));
                v["review"] = t
                    .review_id
                    .as_deref()
                    .and_then(|r| self.reviews.get(r).ok().flatten())
                    .map_or(Value::Null, |r| {
                        let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
                        v["passes"] = r.passes().into();
                        v
                    });
                v
            })
            .collect();
        let built = record
            .spec
            .landed_at
            .is_some()
            .then(|| self.built_view(record));
        let build = record
            .draft
            .as_ref()
            .filter(|_| !record.spec.state.is_locked())
            .map(|d| json!({ "tasks": build::plan(&record.spec.name, &d.body).len() }));
        let history = record
            .spec
            .size
            .as_deref()
            .and_then(|size| self.specs.history(size).ok());
        let reopenable = record.spec.state == specs::SpecState::Approved
            && self
                .specs
                .tasks(&record.spec.id)
                .unwrap_or_default()
                .iter()
                .all(|t| build::REOPENABLE.contains(&t.state))
            && !self
                .specs
                .build_sessions(&record.spec.id)
                .unwrap_or_default()
                .iter()
                .any(|(_, _, role)| role == build::BUILDER);
        let leftovers = self.specs.leftovers(&record.spec.id).unwrap_or_default();
        json!({
            "spec": record.spec,
            "reopenable": reopenable,
            "history": history,
            "batches": record.batches,
            "questions": record.questions,
            "draft": record.draft,
            "session": session,
            "tasks": tasks,
            "draft_reviews": self
                .draft_reviews_view(&record.spec.id, record.draft.as_ref().map(|d| d.version)),
            "build": build,
            "built": built,
            "leftovers": leftovers,
            "kept": crate::specs::cleanup::kept(&leftovers),
        })
    }

    pub fn spec_answer(
        &self,
        id: &str,
        qid: &str,
        choice: Option<usize>,
        own: Option<String>,
    ) -> Result<Value, HubError> {
        let own = own.map(|o| o.trim().to_owned()).filter(|o| !o.is_empty());
        let answer = Answer {
            choice: if own.is_some() { None } else { choice },
            own,
            source: "you".into(),
        };
        self.specs
            .answer(id, qid, &answer, now_ms())
            .map_err(spec_err)?;
        self.spec_changed(id, "spec.answered", None, json!({ "spec": id, "qid": qid }));
        self.spec_view(id)
    }

    pub fn spec_discuss(&self, id: &str, qid: &str, text: &str) -> Result<Value, HubError> {
        let (spec, question) = self
            .specs
            .discuss(id, qid, text, now_ms())
            .map_err(spec_err)?;
        let prompt = specs::discussion_prompt(&question, text);
        let sent = self.to_spec_session(spec.session_id.as_deref(), &prompt);
        self.spec_changed(
            id,
            "spec.discussed",
            spec.session_id.as_deref(),
            json!({ "spec": id, "qid": qid }),
        );
        let mut out = self.spec_view(id)?;
        out["delivery"] = sent;
        Ok(out)
    }

    pub fn spec_submit(&self, id: &str) -> Result<Value, HubError> {
        let (spec, batch, questions) = self.specs.submit(id, now_ms()).map_err(spec_err)?;
        let prompt = specs::answers_prompt(&spec.name, batch, &questions);
        let sent = self.to_spec_session(spec.session_id.as_deref(), &prompt);
        self.spec_changed(
            id,
            "spec.submitted",
            spec.session_id.as_deref(),
            json!({ "spec": id, "batch": batch, "answers": questions.len() }),
        );
        let mut out = self.spec_view(id)?;
        out["delivery"] = sent;
        Ok(out)
    }

    pub(super) fn to_spec_session(&self, session: Option<&str>, prompt: &str) -> Value {
        match session {
            Some(session) => delivered(self.send_or_queue(session, prompt)),
            None => json!({ "delivered": false, "error": "the spec has no session" }),
        }
    }

    pub fn spec_approve_check(&self, id: &str, confirm: Option<usize>) -> Result<usize, HubError> {
        let (record, draft) = self.specs.approvable(id).map_err(spec_err)?;
        let count = build::plan(&record.spec.name, &draft.body).len();
        if confirm != Some(count) {
            return Err(StateError::Invalid(format!(
                "approving spec {} starts a build and writes {count} task{}: confirm it with {{\"confirm\": {count}}}; nothing was approved",
                record.spec.name,
                if count == 1 { "" } else { "s" }
            ))
            .into());
        }
        Ok(count)
    }

    pub fn spec_approve(
        self: &Arc<Self>,
        id: &str,
        confirm: Option<usize>,
        work: &dyn SpecWork,
    ) -> Result<Value, HubError> {
        static APPROVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = APPROVING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.spec_approve_check(id, confirm)?;
        let (record, draft) = self.specs.approvable(id).map_err(spec_err)?;
        let planned = build::plan(&record.spec.name, &draft.body);
        Self::checks_load(work, &record.spec, &planned)?;
        let now = now_ms();
        let markdown = specs::render_markdown(&record.spec, &draft, now);
        let path = work
            .export_spec(&record.spec.folder, &record.spec.name, &markdown)
            .map_err(|e| StateError::Invalid(format!("exporting the spec: {e}")))?;
        let mut written: Vec<(PlannedTask, String)> = Vec::new();
        let undo = |written: &[(PlannedTask, String)]| {
            for (_, file) in written {
                let _ = std::fs::remove_file(file);
            }
            let _ = std::fs::remove_file(&path);
        };
        for task in &planned {
            let task_draft = task_draft(&record.spec, task, &path);
            let wrote = work
                .plan_task(&record.spec.folder, &task_draft)
                .and_then(|plan| work.write_task(&record.spec.folder, &task_draft, &plan.contents));
            match wrote {
                Ok(w) => written.push((task.clone(), w.path.to_string_lossy().into_owned())),
                Err(e) => {
                    undo(&written);
                    return Err(
                        StateError::Invalid(format!("writing task {}: {e}", task.id)).into(),
                    );
                }
            }
        }
        let sha = match std::fs::read(&path) {
            Ok(bytes) => Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            Err(e) => {
                undo(&written);
                return Err(HubError::Internal(format!("{}: {e}", path.display())));
            }
        };
        let kept = self
            .specs
            .set_tasks(id, &written, now)
            .and_then(|()| self.specs.approved(id, draft.version, &path, &sha, now));
        let spec = match kept {
            Ok(spec) => spec,
            Err(e) => {
                let _ = self.specs.clear_tasks(id);
                undo(&written);
                return Err(spec_err(e));
            }
        };
        self.spec_changed(
            id,
            "spec.approved",
            spec.session_id.as_deref(),
            json!({ "spec": id, "path": path, "sha256": sha, "version": draft.version,
                    "tasks": written.len() }),
        );
        if let Err(e) = self.spec_build_next(id) {
            eprintln!("fw hub: spec {}: starting its builder: {e}", spec.name);
        }
        let _ = self.to_spec_session(
            spec.session_id.as_deref(),
            &specs::approved_prompt(&spec.name, draft.version),
        );
        self.spec_view(id)
    }

    fn checks_load(
        work: &dyn SpecWork,
        spec: &Spec,
        planned: &[PlannedTask],
    ) -> Result<(), HubError> {
        match Self::check_failures(work, spec, planned) {
            Ok(()) => Ok(()),
            Err(CheckFailure::Checks(lines)) => Err(StateError::Invalid(format!(
                "{}; nothing was approved ({COMMAND_CHECK_RULE}). Ask the spec's session for a \
                 new draft that changes those checks, then Approve that draft",
                lines.join("; ")
            ))
            .into()),
            Err(CheckFailure::Task { id, why }) => Err(StateError::Invalid(format!(
                "task {id} cannot be written: {why}; nothing was approved"
            ))
            .into()),
        }
    }

    fn check_failures(
        work: &dyn SpecWork,
        spec: &Spec,
        planned: &[PlannedTask],
    ) -> Result<(), CheckFailure> {
        let export = Path::new("the approved spec");
        let mut lines = Vec::new();
        let mut task_failure = None;
        let gate = work
            .landing_rules(&spec.folder)
            .gate
            .map(|g| g.trim().to_owned())
            .filter(|g| !g.is_empty());
        if let Some(gate) = gate.as_deref() {
            for check in planned.iter().flat_map(|t| t.checks.iter()) {
                if check.kind == "command" && build::runs_gate(&check.how, gate) {
                    lines.push(format!(
                        "criterion {}: its command check {:?} runs the project's landing gate \
                         ({gate}) as a whole: every landing runs that gate already, and as a \
                         check it fails on any failure the gate has, related or not; replace it \
                         with a narrower command that proves only this criterion (one test, one \
                         script, a grep of a file)",
                        check.id, check.how
                    ));
                }
            }
        }
        for task in planned {
            let mut bare = task.clone();
            bare.prerequisites = Vec::new();
            let Err(whole) = work.plan_task(&spec.folder, &task_draft(spec, &bare, export)) else {
                continue;
            };
            let before = lines.len();
            for check in task.checks.iter().filter(|c| c.kind == "command") {
                let probe = |how: &str| {
                    let mut alone = task.clone();
                    let mut only = check.clone();
                    only.how = how.to_owned();
                    alone.checks = vec![only];
                    alone.prerequisites = Vec::new();
                    work.plan_task(&spec.folder, &task_draft(spec, &alone, export))
                };
                if let Err(e) = probe(&check.how)
                    && probe("true").is_ok()
                {
                    lines.push(format!(
                        "criterion {}: its command check {:?} would not load as a task grader: {e}",
                        check.id, check.how
                    ));
                }
            }
            if lines.len() == before && task_failure.is_none() {
                task_failure = Some(CheckFailure::Task {
                    id: task.id.clone(),
                    why: whole,
                });
            }
        }
        if !lines.is_empty() {
            return Err(CheckFailure::Checks(lines));
        }
        task_failure.map_or(Ok(()), Err)
    }

    pub fn spec_build_next(self: &Arc<Self>, id: &str) -> Result<(), HubError> {
        let _one = BUILD_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.stopping() {
            return Ok(());
        }
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state != specs::SpecState::Approved {
            return Ok(());
        }
        let tasks = self.specs.tasks(id).map_err(spec_err)?;
        if tasks.iter().any(|t| t.state == TaskState::Stopped) {
            return Ok(());
        }
        let mut active = tasks.iter().filter(|t| t.state.is_active()).count();
        let ready: Vec<&SpecTask> = tasks
            .iter()
            .filter(|t| {
                t.state == TaskState::Pending
                    && t.prerequisites.iter().all(|p| {
                        tasks
                            .iter()
                            .any(|o| o.task_id == *p && o.state == TaskState::Landed)
                    })
            })
            .collect();
        let mut stopped = false;
        for task in ready {
            if stopped || active >= super::spec_build::MAX_ACTIVE_TASKS || self.stopping() {
                break;
            }
            active += 1;
            match self.start_builder(&record.spec, task) {
                Ok(Opened::Started(view)) => {
                    self.link_builder(id, &task.task_id, &view.record.id);
                }
                Ok(Opened::Waiting { request, .. }) => {
                    self.specs
                        .move_task(
                            id,
                            &task.task_id,
                            &[TaskState::Pending],
                            TaskState::Starting,
                            Some(&format!(
                                "waiting for you to allow the builder's start (request {})",
                                request.id
                            )),
                            now_ms(),
                        )
                        .map_err(spec_err)?;
                }
                Err(why) => {
                    let _ = self
                        .specs
                        .set_start(id, &task.task_id, TaskState::Pending, None);
                    let why = match task.reason.as_deref() {
                        Some(before) => format!("{why}. It stopped before that: {before}"),
                        None => why.to_string(),
                    };
                    self.specs
                        .stop_task(
                            id,
                            &task.task_id,
                            &[TaskState::Pending],
                            (None, None),
                            &why,
                            now_ms(),
                        )
                        .map_err(spec_err)?;
                    stopped = true;
                }
            }
            self.spec_changed(
                id,
                "spec.build",
                None,
                json!({ "spec": id, "task": task.task_id }),
            );
        }
        self.emit(HubEvent::Sessions);
        Ok(())
    }

    fn start_builder(self: &Arc<Self>, spec: &Spec, task: &SpecTask) -> Result<Opened, HubError> {
        let export = spec.export_path.as_deref().unwrap_or_default();
        let (workspace_id, folder) = self.spec_workspace(&spec.folder)?;
        let attempt = 1 + self
            .specs
            .build_sessions(&spec.id)
            .map_err(spec_err)?
            .iter()
            .filter(|(_, t, role)| *t == task.task_id && role == build::BUILDER)
            .count();
        let worktree = if attempt == 1 {
            task.task_id.clone()
        } else {
            format!("{}-r{attempt}", task.task_id)
        };
        let from = task
            .branch
            .clone()
            .filter(|b| crate::git::commit_id(&folder, &format!("refs/heads/{b}")).is_ok());
        let name = validate_name(&format!("build-{}", task.task_id))?;
        let pending = PendingStart {
            id: new_id(),
            workspace_id,
            name: Some(self.unique_session_name(&name)),
            kind: SessionKind::Claude,
            prompt: Some(build::brief(spec, task, export, from.as_deref())),
            folder: Some(folder),
            worktree: Some(WorktreeRequest {
                task: worktree,
                base: None,
                at: from.as_ref().map(|b| format!("refs/heads/{b}")),
            }),
            in_worktree: None,
            launch: None,
            account: None,
            created_at: Utc::now(),
            labels: Default::default(),
            build_budget: None,
            top_level: true,
            reviewing: None,
            spec: false,
        };
        let _flying = self.start_flying(&pending.id);
        let held = self
            .specs
            .set_start(
                &spec.id,
                &task.task_id,
                TaskState::Pending,
                Some(&format!("{}:{}", build::BUILDER, pending.id)),
            )
            .map_err(spec_err)?;
        if !held {
            return Err(StateError::Conflict(format!(
                "task {} moved on before its builder started",
                task.task_id
            ))
            .into());
        }
        self.start_under_spec(spec, SpecRole::Build, pending)
    }

    pub(crate) fn role_launch(&self, kind: SessionKind, role: SpecRole) -> Option<AgentLaunch> {
        (kind == SessionKind::Claude).then(|| AgentLaunch {
            model: Some(self.tunables().spec_models.of(role).to_owned()),
            ..AgentLaunch::default()
        })
    }

    pub(super) fn spec_workspace(&self, folder: &Path) -> Result<(String, PathBuf), HubError> {
        let workspaces = self.workspaces();
        let canonical = folder.canonicalize().ok();
        for w in &workspaces {
            if w.has_folder(folder) {
                return Ok((w.id.clone(), folder.to_path_buf()));
            }
            if let Some(c) = canonical.as_deref().filter(|c| w.has_folder(c)) {
                return Ok((w.id.clone(), c.to_path_buf()));
            }
        }
        Err(StateError::Invalid(format!(
            "folder {} is in no workspace: add it to one first",
            folder.display()
        ))
        .into())
    }

    fn spec_session(
        self: &Arc<Self>,
        folder: &Path,
        kind: SessionKind,
        name: String,
        prompt: String,
    ) -> Result<String, HubError> {
        if !kind.is_agent() {
            return Err(StateError::Invalid(format!(
                "a spec session runs an agent: kind {} is not one",
                kind.as_str()
            ))
            .into());
        }
        let (workspace_id, folder) = self.spec_workspace(folder)?;
        let view = self.create_session(CreateSession {
            workspace_id,
            repo: Some(folder),
            name: Some(name),
            kind,
            prompt: Some(prompt),
            launch: self.role_launch(kind, SpecRole::Spec).unwrap_or_default(),
            ..CreateSession::default()
        })?;
        Ok(view.record.id)
    }

    fn checked_request(request: &str) -> Result<&str, HubError> {
        let request = request.trim();
        if request.is_empty() {
            return Err(StateError::Invalid("request is empty".into()).into());
        }
        if request.chars().count() > specs::MAX_REQUEST_CHARS {
            return Err(StateError::Invalid(format!(
                "request is longer than {} characters",
                specs::MAX_REQUEST_CHARS
            ))
            .into());
        }
        Ok(request)
    }

    pub fn spec_start(
        self: &Arc<Self>,
        request: &str,
        folder: &Path,
        kind: Option<SessionKind>,
        poster: &Poster,
    ) -> Result<Value, HubError> {
        let request = Self::checked_request(request)?;
        let session = self.spec_session(
            folder,
            kind.unwrap_or(SessionKind::Claude),
            SPEC_SESSION_NAME.to_owned(),
            specs::start_prompt(request),
        )?;
        self.specs.post(&session, poster).map_err(spec_err)?;
        self.log_hub_event("spec.started", Some(&session), json!({ "folder": folder }));
        self.emit(HubEvent::Sessions);
        Ok(json!({ "session": session }))
    }

    pub(crate) fn agent_spec_resume(
        self: &Arc<Self>,
        session: &str,
        args: &Value,
    ) -> Result<String, HubError> {
        let wanted = args
            .get("spec")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| StateError::Invalid("spec is missing".into()))?;
        let from = self.store().session(session)?.clone();
        if !from.runs_agent() {
            return Err(StateError::Invalid(format!(
                "{} is not an agent session: only an agent starts sessions",
                from.name
            ))
            .into());
        }
        if self.start_policy(&from) == StartPolicy::Off {
            return Err(StateError::Invalid(format!(
                "starting sessions is off for {}: ask the operator to resume the spec",
                from.name
            ))
            .into());
        }
        self.quota_gate(from.kind, from.account.as_deref())?;
        self.check_start_limits(session)?;
        let record = self
            .specs
            .list()
            .map_err(spec_err)?
            .into_iter()
            .find(|r| r.spec.id == wanted || r.spec.name == wanted)
            .ok_or_else(|| StateError::NotFound(format!("spec {wanted}")))?;
        if record.spec.session_id.as_deref() == Some(session) {
            return Err(StateError::Conflict(format!(
                "you are the author of spec {}: keep drafting it",
                record.spec.name
            ))
            .into());
        }
        let view = self.spec_resume(&record.spec.id)?;
        let name = view["session"]["name"].as_str().unwrap_or_default();
        Ok(format!(
            "{}\nSpec {} resumed in session {name}; it revises the draft with the review's \
             findings. Watch session={name} state=done.",
            json!({ "session": view["session"]["id"], "name": name }),
            record.spec.name
        ))
    }

    pub fn spec_resume(self: &Arc<Self>, id: &str) -> Result<Value, HubError> {
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state.is_locked() {
            return Err(StateError::Invalid(format!(
                "spec {} is {}: nothing to resume",
                record.spec.name,
                record.spec.state.as_str()
            ))
            .into());
        }
        let old = record
            .spec
            .session_id
            .as_deref()
            .and_then(|s| self.store().session(s).ok().cloned());
        if let Some(old) = old.as_ref().filter(|o| running_agent(o)) {
            return Err(StateError::Conflict(format!(
                "spec {} still has its session {} running",
                record.spec.name, old.name
            ))
            .into());
        }
        let kind = old
            .as_ref()
            .map(|o| o.kind)
            .filter(|k| k.is_agent())
            .unwrap_or(SessionKind::Claude);
        let session = self.spec_session(
            &record.spec.folder,
            kind,
            self.unique_session_name(&spec_session_name(&record.spec.name)),
            self.resume_prompt_with_review(&record),
        )?;
        if let Err(e) = self
            .specs
            .rebind(id, record.spec.session_id.as_deref(), &session)
        {
            self.stop_session(&session);
            return Err(match e {
                SpecError::Invalid(m) => StateError::Conflict(m).into(),
                other => spec_err(other),
            });
        }
        self.spec_changed(
            id,
            "spec.resumed",
            Some(&session),
            json!({ "spec": id, "session": session }),
        );
        self.emit(HubEvent::Sessions);
        self.spec_view(id)
    }

    pub(super) fn spec_holds(&self) -> Vec<Hold> {
        let Ok(records) = self.specs.list() else {
            return Vec::new();
        };
        records
            .iter()
            .filter(|record| !record.spec.state.is_locked())
            .filter_map(|record| {
                let open = record.open_batch()?;
                let unanswered = record.open_unanswered();
                if unanswered == 0 {
                    return None;
                }
                let session = record.spec.session_id.clone();
                let session_name = session
                    .as_deref()
                    .and_then(|s| self.store().session(s).ok().map(|r| r.name.clone()));
                Some(Hold {
                    id: format!("spec:{}", record.spec.id),
                    kind: HoldKind::Spec,
                    cause: record.spec.name.clone(),
                    session,
                    session_name,
                    folder: Some(record.spec.folder.clone()),
                    question: format!("{unanswered} spec questions open"),
                    recommendation: None,
                    answers: Vec::new(),
                    since: open.opened_at,
                })
            })
            .collect()
    }
}
