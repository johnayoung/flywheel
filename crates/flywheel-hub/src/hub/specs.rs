use super::starts::{Opened, running_agent};
use super::{CreateSession, Hub, HubError, HubEvent, RemoveOptions, SessionView};
use crate::agent::{AgentLaunch, SessionKind};
use crate::config::ModelRole;
use crate::flywheel::FlywheelProvider;
use crate::holds::{Hold, HoldKind};
use crate::specs::{self, Answer, Poster, SpecError, SpecRecord, SpecState};
use crate::state::{PendingStart, SessionRecord, StartPolicy, StateError, new_id, validate_name};
use crate::telemetry::now_ms;
use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub trait SpecWork: Send + Sync {
    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String>;
}

pub struct ViaProvider<'a>(pub &'a dyn FlywheelProvider);

impl SpecWork for ViaProvider<'_> {
    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String> {
        self.0.export_spec(folder, slug, markdown)
    }
}

static SPEC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spec_lock() -> std::sync::MutexGuard<'static, ()> {
    SPEC_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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

fn is_spec_author(record: &SessionRecord) -> bool {
    record.labels.get(crate::labels::SPEC).map(String::as_str) == Some(crate::labels::SPEC_AUTHOR)
}

fn spec_session_name(slug: &str) -> String {
    format!("spec-{slug}")
}

fn prompt_file_prefix(owner: &str) -> String {
    format!("spec-prompt-{owner}-")
}

fn gone_ok(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn entries(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(found) => found.collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

impl Hub {
    pub(super) fn spec_changed(&self, id: &str, event: &str, session: Option<&str>, data: Value) {
        self.log_hub_event(event, session, data);
        self.emit(HubEvent::Spec { id: id.to_owned() });
    }

    fn name_spec_session(&self, session: &str, slug: &str) {
        let named_by_start = self
            .store()
            .session(session)
            .is_ok_and(|s| is_start_name(&s.name));
        if !named_by_start {
            return;
        }
        let name = self.unique_session_name(&spec_session_name(slug));
        if let Err(e) = self.rename_session(session, &name) {
            eprintln!("fw hub: spec {slug}: naming its session: {e}");
        }
    }

    pub(crate) fn agent_spec_ask(&self, session: &str, args: &Value) -> Result<String, HubError> {
        let ask = specs::parse_ask(args).map_err(StateError::Invalid)?;
        let _one = spec_lock();
        let folder = self.store().session(session)?.folder().to_path_buf();
        let asked = self
            .specs
            .ask(session, &folder, &ask, now_ms())
            .map_err(spec_err)?;
        if asked.created {
            self.name_spec_session(session, &asked.spec.name);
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
        let account = from.account.clone();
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
            launch: self.role_launch(pending.kind, ModelRole::Spec),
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

    pub fn agent_spec_draft(&self, session: &str, args: &Value) -> Result<String, HubError> {
        let draft = specs::parse_draft(args.get("draft").unwrap_or(&Value::Null))
            .map_err(StateError::Invalid)?;
        let opening = specs::parse_opening(args).map_err(StateError::Invalid)?;
        let _one = spec_lock();
        let folder = self.store().session(session)?.folder().to_path_buf();
        let specs::Drafted {
            spec,
            version,
            created,
        } = self
            .specs
            .draft(session, &folder, &opening, &draft, now_ms())
            .map_err(spec_err)?;
        if created {
            self.name_spec_session(session, &spec.name);
        }
        self.spec_changed(
            &spec.id,
            "spec.drafted",
            Some(session),
            json!({ "spec": spec.id, "version": version }),
        );
        Ok(format!(
            "{}\nDraft v{version} recorded; the operator reads it in the Specs view. End your turn.",
            json!({ "spec": spec.id, "version": version })
        ))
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

    pub(super) fn build_handed_on(&self, from: &str, to: &str) {
        let moved = match self.specs.follow_build(from, to) {
            Ok(moved) => moved,
            Err(e) => {
                eprintln!("fw hub: specs built by {from} do not follow its successor {to}: {e}");
                return;
            }
        };
        for id in moved {
            self.spec_changed(
                &id,
                "spec.build",
                Some(to),
                json!({ "spec": id, "session": to, "continues": from }),
            );
        }
    }

    fn build_running(&self, record: &SpecRecord) -> bool {
        record
            .spec
            .build_session_id
            .as_deref()
            .is_some_and(|sid| self.store().session(sid).is_ok_and(running_agent))
    }

    fn view_of(&self, record: &SpecRecord) -> Value {
        let session = record
            .spec
            .session_id
            .as_deref()
            .map(|sid| self.session_ref(sid));
        let build = record
            .spec
            .build_session_id
            .as_deref()
            .map(|sid| self.session_ref(sid));
        let open = record.spec.state == SpecState::Approved
            && !record.spec.legacy
            && !self.build_running(record);
        json!({
            "spec": record.spec,
            "reopenable": open,
            "buildable": open,
            "batches": record.batches,
            "questions": record.questions,
            "draft": record.draft,
            "session": session,
            "build": build,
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
        let _one = spec_lock();
        let (spec, question) = self
            .specs
            .discuss(id, qid, text, now_ms())
            .map_err(spec_err)?;
        let prompt = specs::discussion_prompt(&question, text);
        let sent = self.to_spec_session(id, spec.session_id.as_deref(), &prompt);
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
        let _one = spec_lock();
        let (spec, batch, questions) = self.specs.submit(id, now_ms()).map_err(spec_err)?;
        let prompt = specs::answers_prompt(&spec.name, batch, &questions);
        let sent = self.to_spec_session(id, spec.session_id.as_deref(), &prompt);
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

    pub(super) fn spec_prompt_within(
        &self,
        owner: &str,
        session: &str,
        prompt: &str,
        max: usize,
    ) -> Result<String, HubError> {
        if prompt.len() <= max {
            return Ok(prompt.to_owned());
        }
        let failed =
            |e: std::io::Error| HubError::Internal(format!("writing a long spec prompt: {e}"));
        let dir =
            crate::reports::ensure_artifacts_dir(self.state_dir(), session).map_err(failed)?;
        let path = dir.join(format!("{}{}.md", prompt_file_prefix(owner), new_id()));
        crate::auth::write_private(&path, prompt.as_bytes()).map_err(failed)?;
        Ok(specs::file_prompt(&path))
    }

    fn delete_prompt_files(&self, owners: &[String]) -> std::io::Result<()> {
        let prefixes: Vec<String> = owners.iter().map(|o| prompt_file_prefix(o)).collect();
        let root = self.state_dir().join(crate::reports::ARTIFACTS_DIR);
        for dir in entries(&root)? {
            if !dir.file_type()?.is_dir() {
                continue;
            }
            for file in entries(&dir.path())? {
                let name = file.file_name();
                let name = name.to_string_lossy();
                if prefixes.iter().any(|p| name.starts_with(p.as_str())) {
                    gone_ok(std::fs::remove_file(file.path()))?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn to_spec_session(&self, spec: &str, session: Option<&str>, prompt: &str) -> Value {
        match session {
            Some(session) => delivered(
                self.spec_prompt_within(spec, session, prompt, crate::queue::MAX_TEXT_BYTES)
                    .and_then(|prompt| self.send_or_queue(session, &prompt)),
            ),
            None => json!({ "delivered": false, "error": "the spec has no session" }),
        }
    }

    pub fn spec_approvable(&self, id: &str) -> Result<(), HubError> {
        self.specs.approvable(id).map(drop).map_err(spec_err)
    }

    pub fn spec_approve(
        self: &Arc<Self>,
        id: &str,
        work: &dyn SpecWork,
        builder: Option<SessionKind>,
    ) -> Result<Value, HubError> {
        let _one = spec_lock();
        Self::check_builder(builder)?;
        let (record, draft) = self.specs.approvable(id).map_err(spec_err)?;
        let now = now_ms();
        let markdown = specs::render_markdown(&record.spec, &draft, now);
        let path = work
            .export_spec(&record.spec.folder, &record.spec.name, &markdown)
            .map_err(|e| StateError::Invalid(format!("exporting the spec: {e}")))?;
        let sha = match std::fs::read(&path) {
            Ok(bytes) => Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(HubError::Internal(format!("{}: {e}", path.display())));
            }
        };
        let spec = match self.specs.approved(id, draft.version, &path, &sha, now) {
            Ok(spec) => spec,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(spec_err(e));
            }
        };
        self.spec_changed(
            id,
            "spec.approved",
            spec.session_id.as_deref(),
            json!({ "spec": id, "path": path, "sha256": sha, "version": draft.version }),
        );
        let _ = self.to_spec_session(
            id,
            spec.session_id.as_deref(),
            &specs::approved_prompt(&spec.name, draft.version),
        );
        let mut out = match self.start_build(id, builder) {
            Ok(view) => view,
            Err(e) => {
                let mut view = self.spec_view(id)?;
                view["build_error"] = e.to_string().into();
                view
            }
        };
        out["export"] = path.to_string_lossy().into_owned().into();
        Ok(out)
    }

    fn check_builder(builder: Option<SessionKind>) -> Result<(), HubError> {
        match builder {
            Some(kind) if !kind.is_agent() => Err(StateError::Invalid(format!(
                "a spec is built by {}",
                crate::agent::agents_or()
            ))
            .into()),
            _ => Ok(()),
        }
    }

    pub fn spec_build(
        self: &Arc<Self>,
        id: &str,
        builder: Option<SessionKind>,
    ) -> Result<Value, HubError> {
        let _one = spec_lock();
        Self::check_builder(builder)?;
        self.start_build(id, builder)
    }

    fn start_build(
        self: &Arc<Self>,
        id: &str,
        builder: Option<SessionKind>,
    ) -> Result<Value, HubError> {
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state != SpecState::Approved {
            return Err(StateError::Invalid(format!(
                "spec {} is {}: only an approved spec is built",
                record.spec.name,
                record.spec.state.as_str()
            ))
            .into());
        }
        if record.spec.legacy {
            return Err(StateError::Conflict(format!(
                "spec {} was approved and built before build sessions: start a new spec to build \
                 it again",
                record.spec.name
            ))
            .into());
        }
        if self.build_running(&record) {
            return Err(StateError::Conflict(format!(
                "spec {} has its build session running already",
                record.spec.name
            ))
            .into());
        }
        let export = record.spec.export_path.clone().ok_or_else(|| {
            StateError::Invalid(format!("spec {} has no exported file", record.spec.name))
        })?;
        let author = record
            .spec
            .session_id
            .as_deref()
            .and_then(|s| self.store().session(s).ok().cloned());
        let kind = builder
            .or_else(|| author.as_ref().map(|a| a.kind))
            .filter(|k| k.is_agent())
            .unwrap_or(SessionKind::DEFAULT_AGENT);
        let account = self.login_of_author(&record.spec.name, author.as_ref(), kind)?;
        let (workspace_id, folder) = self.spec_workspace(&record.spec.folder)?;
        let name = validate_name(&format!("build-{}", record.spec.name))?;
        let view = self.create_session(CreateSession {
            workspace_id,
            repo: Some(folder),
            name: Some(self.unique_session_name(&name)),
            kind,
            prompt: Some(specs::build_prompt(&record.spec.name, &export)),
            launch: self.role_launch(kind, ModelRole::Build).unwrap_or_default(),
            account,
            top_level: true,
            ..CreateSession::default()
        })?;
        let session = view.record.id.clone();
        if let Err(e) = self.specs.set_build(id, &session) {
            self.stop_session(&session);
            return Err(spec_err(e));
        }
        self.spec_changed(
            id,
            "spec.build",
            Some(&session),
            json!({ "spec": id, "session": session }),
        );
        self.emit(HubEvent::Sessions);
        self.spec_view(id)
    }

    pub fn spec_scrap(&self, id: &str) -> Result<Value, HubError> {
        let _one = spec_lock();
        let spec = match self.specs.get(id) {
            Ok(record) => Some(record.spec),
            Err(SpecError::NotFound(missing)) => {
                let asked = self.specs.bound(id).map_err(spec_err)?;
                if asked.is_none() && !self.store().session(id).is_ok_and(is_spec_author) {
                    return Err(StateError::NotFound(missing).into());
                }
                asked
            }
            Err(e) => return Err(spec_err(e)),
        };
        if let Some(spec) = spec.as_ref().filter(|s| s.state.is_locked()) {
            return Err(StateError::Conflict(format!(
                "spec {} is approved: only a spec that is not approved is scrapped",
                spec.name
            ))
            .into());
        }
        let session = spec
            .as_ref()
            .map_or(Some(id), |s| s.session_id.as_deref())
            .map(str::to_owned);
        let mut owners = session
            .as_deref()
            .map_or_else(Vec::new, |s| self.authors(s));
        for author in &owners {
            match self.remove_session_with(author, RemoveOptions::default()) {
                Ok(_) | Err(HubError::State(StateError::NotFound(_))) => {}
                Err(e) => return Err(e),
            }
            self.specs.unpost(author).map_err(spec_err)?;
        }
        owners.extend(spec.as_ref().map(|s| s.id.clone()));
        self.delete_prompt_files(&owners)
            .map_err(|e| HubError::Internal(format!("deleting the spec's prompt files: {e}")))?;
        if let Some(spec) = &spec {
            self.specs.scrap(&spec.id).map_err(spec_err)?;
            if let Some(kept) = session
                .as_deref()
                .filter(|s| self.store().session(s).is_ok_and(running_agent))
            {
                let _ =
                    self.to_spec_session(&spec.id, Some(kept), &specs::scrapped_prompt(&spec.name));
            }
        }
        let scrapped = spec.as_ref().map_or(id, |s| s.id.as_str());
        self.spec_changed(
            scrapped,
            "spec.scrapped",
            session.as_deref(),
            json!({ "spec": scrapped }),
        );
        Ok(json!({
            "scrapped": scrapped,
            "request": spec.as_ref().map(|s| &s.request),
            "folder": spec.as_ref().map(|s| &s.folder),
        }))
    }

    fn authors(&self, first: &str) -> Vec<String> {
        let store = self.store();
        let mut line = vec![first.to_owned()];
        let mut at = 0;
        while let Some(from) = line.get(at).cloned() {
            for next in store.sessions() {
                if next.continues.as_deref() == Some(from.as_str()) && !line.contains(&next.id) {
                    line.push(next.id.clone());
                }
            }
            at += 1;
        }
        line.retain(|id| store.session(id).is_ok_and(is_spec_author));
        line
    }

    pub fn spec_reopen(&self, id: &str) -> Result<Value, HubError> {
        let _one = spec_lock();
        let record = self.specs.get(id).map_err(spec_err)?;
        if record.spec.state == SpecState::Approved && record.spec.legacy {
            return Err(StateError::Conflict(format!(
                "spec {} was approved and built before build sessions: it is not reopened",
                record.spec.name
            ))
            .into());
        }
        if record.spec.state == SpecState::Approved && self.build_running(&record) {
            return Err(StateError::Conflict(format!(
                "spec {}'s build session is running: end it first, then reopen the spec",
                record.spec.name
            ))
            .into());
        }
        let spec = self
            .specs
            .reopen(id, record.spec.build_session_id.as_deref())
            .map_err(spec_err)?;
        if let Some(export) = record.spec.export_path.as_deref() {
            let _ = std::fs::remove_file(export);
        }
        let sent = self.to_spec_session(
            id,
            spec.session_id.as_deref(),
            &specs::reopen_prompt(&spec.name, record.draft.as_ref().map(|d| d.version)),
        );
        self.spec_changed(
            id,
            "spec.reopened",
            spec.session_id.as_deref(),
            json!({ "spec": id }),
        );
        let mut out = self.spec_view(id)?;
        out["delivery"] = sent;
        Ok(out)
    }

    fn stop_session(&self, session: &str) {
        let _ = self.kill_session(session);
    }

    pub(crate) fn role_launch(&self, kind: SessionKind, role: ModelRole) -> Option<AgentLaunch> {
        let tunables = self.tunables();
        tunables.role_model(kind, role).map(|model| AgentLaunch {
            model: Some(model.to_owned()),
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

    fn login_of_author(
        &self,
        spec: &str,
        author: Option<&SessionRecord>,
        kind: SessionKind,
    ) -> Result<Option<String>, HubError> {
        let Some(login) = author
            .filter(|a| a.kind == kind)
            .and_then(|a| a.account.as_deref())
        else {
            return Ok(None);
        };
        self.check_account(kind, login).map_err(|e| {
            StateError::Invalid(format!(
                "spec {spec} stays on its author's account, and no other login is used in its \
                 place: {e}"
            ))
        })?;
        Ok(Some(login.to_owned()))
    }

    fn spec_session(
        self: &Arc<Self>,
        folder: &Path,
        kind: SessionKind,
        account: Option<String>,
        name: String,
        prompt: String,
        resumes: Option<&str>,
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
            launch: self.role_launch(kind, ModelRole::Spec).unwrap_or_default(),
            account,
            spec: true,
            resumes_spec: resumes.map(str::to_owned),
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
            kind.unwrap_or(SessionKind::DEFAULT_AGENT),
            None,
            SPEC_SESSION_NAME.to_owned(),
            specs::start_prompt(request),
            None,
        )?;
        self.specs.post(&session, poster).map_err(spec_err)?;
        self.log_hub_event("spec.started", Some(&session), json!({ "folder": folder }));
        self.emit(HubEvent::Sessions);
        Ok(json!({ "session": session }))
    }

    pub fn spec_resume(self: &Arc<Self>, id: &str) -> Result<Value, HubError> {
        let _one = spec_lock();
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
            .unwrap_or(SessionKind::DEFAULT_AGENT);
        let session = self.spec_session(
            &record.spec.folder,
            kind,
            self.login_of_author(&record.spec.name, old.as_ref(), kind)?,
            self.unique_session_name(&spec_session_name(&record.spec.name)),
            specs::resume_prompt(&record),
            Some(id),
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
