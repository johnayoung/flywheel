//! Session lifecycle: listing, creating (agents and companion shells),
//! spawning their PTYs, naming, killing, and removing sessions.

use super::{
    BADGE_AFTER_RUN, CompanionPaste, ConversationView, CreateSession, DEFAULT_COLS, DEFAULT_ROWS,
    Hub, HubError, HubEvent, KILL_GRACE, KindAvailability, LiveView, READY_TIMEOUT, RESUME_LATEST,
    Readiness, SessionView, badge_key, forget, process_cwd, wait_ready,
};
use crate::agent::{self, SessionKind, which};
use crate::conversations;
use crate::git;
use crate::pty::{ExitInfo, PtySession, SpawnSpec};
use crate::report;
use crate::state::{SessionRecord, SessionState, StateError, new_id, validate_name};
use crate::status::{Signal, StatusSource};
use crate::util::Canonical;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

impl Hub {
    /// Every session, optionally filtered to one workspace, oldest first.
    pub fn sessions(&self, workspace_id: Option<&str>) -> Vec<SessionView> {
        let records: Vec<SessionRecord> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| workspace_id.is_none_or(|w| s.workspace_id == w))
            .cloned()
            .collect();
        records.into_iter().map(|r| self.view(r)).collect()
    }

    pub fn session(&self, id: &str) -> Result<SessionView, HubError> {
        let record = self.store().session(id)?.clone();
        Ok(self.view(record))
    }

    pub(super) fn view(&self, record: SessionRecord) -> SessionView {
        // Subscribers that are not viewers: the agent screen monitor, a
        // recorder, and read-only share-link viewers.
        let monitors = usize::from(self.monitored().contains_key(&record.id))
            + usize::from(self.recordings().is_recording(&record.id));
        let link_viewers = self.shares().session_viewers(&record.id);
        let recording = self.recordings().active_file(&record.id);
        let live = self.live_session(&record.id).map(|s| {
            let (cols, rows) = s.size();
            let pid = s.pid().filter(|_| s.exit_info().is_none());
            LiveView {
                pid,
                cols,
                rows,
                clients: s.subscriber_count().saturating_sub(monitors + link_viewers),
                link_viewers,
                scrollback_lines: s.scrollback_lines(),
                cwd: pid.and_then(process_cwd),
                epoch: format!("{:x}", s.epoch()),
            }
        });
        let agent = record
            .runs_agent()
            .then(|| self.agent_status(&record.id))
            .flatten();
        let git = self.git.get(&badge_key(&record));
        let usage = self
            .commands
            .usage(&record, chrono::Local::now().date_naive());
        let unchecked = record
            .launch
            .as_ref()
            .is_some_and(agent::AgentLaunch::bypasses_permissions);
        let queue = self.queue_brief(&record.id);
        let worker = crate::flywheel::worker_run(&record, live.as_ref().and_then(|l| l.pid));
        let pr = self.pr_watch().brief(&record, git.as_ref());
        let start_policy = record.runs_agent().then(|| self.start_policy(&record));
        let leases = Some(self.leases_of(&record.id))
            .filter(|v| !v.leases.is_empty() || !v.waiters.is_empty());
        let parent = super::endings::effective_parent(&record, self.store().sessions());
        let lapsed = self
            .store()
            .watches()
            .iter()
            .filter(|w| w.owner == record.id)
            .filter_map(|w| {
                let last = w.check.as_ref()?.last.as_ref()?;
                last.expired
                    .as_ref()
                    .map(|_| format!("cred:{}:{}", w.id, last.at.timestamp_millis()))
            })
            .collect();
        SessionView {
            record,
            parent,
            live,
            agent,
            git,
            usage,
            unchecked,
            recording,
            queue,
            worker,
            pr,
            start_policy,
            leases,
            lapsed,
        }
    }

    /// The PTY (running, or exited with its scrollback) for a session this
    /// server spawned.
    pub fn live_session(&self, id: &str) -> Option<Arc<PtySession>> {
        self.live().get(id).cloned()
    }

    /// Spawn a session in one of a workspace's folders.
    pub fn create_session(
        self: &Arc<Self>,
        mut request: CreateSession,
    ) -> Result<SessionView, HubError> {
        if let Some(origin) = request.origin.as_deref().map(str::trim) {
            if !request.workspace_id.is_empty() || request.repo.is_some() {
                return Err(StateError::Invalid(
                    "name the folder by workspace or by origin, not both".into(),
                )
                .into());
            }
            let (workspace_id, folder) = self.folder_by_origin(origin)?;
            request.workspace_id = workspace_id;
            request.repo = Some(folder);
        }
        let workspace = self.workspace(&request.workspace_id)?;
        let cwd = match (&request.shared_worktree, &request.repo) {
            (Some(shared), _) if request.worktree.is_none() => shared.path.clone(),
            (Some(_), _) => {
                return Err(StateError::Invalid(
                    "a session in an existing worktree cuts no new one".into(),
                )
                .into());
            }
            (None, None) => workspace.first_folder().to_path_buf(),
            (None, Some(repo)) => self.workspace_folder(&workspace, repo)?,
        };
        if !cwd.is_dir() {
            return Err(StateError::Invalid(format!(
                "folder {} of workspace {} no longer exists (moved or deleted?); restore it or edit the workspace",
                cwd.display(),
                workspace.name
            ))
            .into());
        }
        if request.worktree.is_some() && !crate::state::is_git_root(&cwd) {
            return Err(StateError::Invalid(git::not_a_repo_root(&cwd)).into());
        }
        let account = match request.account.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(_) if request.kind != SessionKind::Claude => {
                return Err(StateError::Invalid(
                    "an account is for claude sessions (a Claude Code token)".into(),
                )
                .into());
            }
            Some(name) => {
                crate::accounts::validate_name(name)
                    .map_err(|e| StateError::Invalid(e.to_string()))?;
                if !crate::accounts::exists(&self.options.state_dir, name) {
                    return Err(StateError::Invalid(format!(
                        "no Claude account {name:?} (`fw hub account ls` lists them)"
                    ))
                    .into());
                }
                Some(name.to_owned())
            }
        };
        let resumed = match request.resume.as_deref() {
            Some(resume) => Some(self.resume_target(
                request.kind,
                &cwd,
                resume,
                request.prompt.is_some(),
                request.worktree.is_some(),
            )?),
            None => None,
        };
        let command = match (request.kind, request.command) {
            (SessionKind::Shell, Some(argv)) if argv.is_empty() || argv[0].trim().is_empty() => {
                return Err(StateError::Invalid("command must not be empty".into()).into());
            }
            (SessionKind::Shell, Some(argv)) => argv,
            (SessionKind::Shell, None) => self.options.default_shell.clone(),
            (kind, Some(_)) => {
                return Err(StateError::Invalid(format!(
                    "a {} session runs its CLI; it takes no command",
                    kind.as_str()
                ))
                .into());
            }
            (kind, None) => vec![self.agent_program(kind)?.to_string_lossy().into_owned()],
        };
        let name = request.name.as_deref().map(validate_name).transpose()?;
        let mut first_labels = crate::labels::Labels::new();
        let given: crate::labels::Change = request
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        crate::labels::apply(&mut first_labels, &given, None, false)?;
        if let Some(parent) = &request.parent {
            if request.opened_by.is_some() {
                return Err(StateError::Invalid(
                    "a session has one parent: opened_by here or a parent on another hub".into(),
                )
                .into());
            }
            if parent.hub_id.len() != 32 || !parent.hub_id.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(StateError::Invalid("parent.hub_id: a hub id (32 hex)".into()).into());
            }
            let seeded: crate::labels::Change = [
                (
                    crate::labels::PARENT.to_owned(),
                    Some(parent.session.clone()),
                ),
                (
                    crate::labels::PARENT_HUB.to_owned(),
                    Some(parent.hub_id.clone()),
                ),
            ]
            .into();
            crate::labels::apply(&mut first_labels, &seeded, None, true)?;
        }
        let opened_by = match request.opened_by.as_deref().map(str::trim) {
            None | Some("") => None,
            // An opener on another hub (`fw hub new --url` from inside a
            // session) is not a link here.
            Some(id) => self
                .store()
                .session(id)
                .ok()
                .filter(|opener| opener.runs_agent())
                .map(|opener| opener.id.clone()),
        };
        // A builder's sandbox passes to whatever it opens.
        let spec_builder = request.spec_builder.clone().or_else(|| {
            opened_by
                .as_deref()
                .and_then(|o| self.store().session(o).ok()?.spec_builder.clone())
        });
        let tunables = self.tunables();
        let options = tunables
            .agent_defaults
            .fill(request.kind, &request.launch)
            .validated(request.kind)
            .map_err(StateError::Invalid)?;
        let prompt =
            agent::validate_prompt(request.prompt.as_deref()).map_err(StateError::Invalid)?;
        if prompt.is_some() && !request.kind.is_agent() {
            return Err(StateError::Invalid(
                "an initial prompt is for agent sessions; send text to a shell with fw hub send"
                    .into(),
            )
            .into());
        }
        // Everything else checked: only now cut the worktree (git work).
        // A start from another machine cuts from what that machine pushed.
        if request.parent.is_some() && request.worktree.is_some() {
            git::fetch_origin(&cwd).map_err(|e| {
                StateError::Invalid(format!("git fetch origin in {}: {e}", cwd.display()))
            })?;
        }
        let worktree = match &request.worktree {
            Some(new) => {
                let mut plan = git::plan(
                    &cwd,
                    &new.task,
                    &tunables.worktree_branch_prefix,
                    new.base.as_deref(),
                )
                .map_err(StateError::Invalid)?;
                plan.start = new.at.clone();
                Some(git::create(&cwd, &plan).map_err(HubError::Internal)?)
            }
            None => None,
        };
        // A builder's child's new worktree runs the hub's commands in the
        // builder's sandbox from the moment it exists.
        if let (Some(spec), Some(cut)) = (&spec_builder, &worktree) {
            crate::confine::set(&cut.path, self.builder_git_sandbox(spec));
        }
        let name = match (name, &worktree) {
            (Some(name), _) => name,
            (None, Some(_)) => self.unique_session_name(
                &request
                    .worktree
                    .as_ref()
                    .map(|w| w.task.trim().to_owned())
                    .unwrap_or_default(),
            ),
            (None, None) => self.default_session_name(&workspace.id, &command),
        };
        let record = SessionRecord {
            id: new_id(),
            workspace_id: workspace.id.clone(),
            name,
            kind: request.kind,
            cwd: worktree.as_ref().map_or(cwd, |w| w.path.clone()),
            command,
            // Claude takes its conversation id from the hub, so its
            // transcript and `--resume` are known from the start; a resumed
            // conversation keeps its own.
            agent_session_id: resumed.clone().or_else(|| {
                (request.kind == SessionKind::Claude)
                    .then(|| uuid::Uuid::new_v4().hyphenated().to_string())
            }),
            created_at: Utc::now(),
            state: SessionState::Running,
            fallback_command: None,
            // A new worktree, else the one it shares (as a handoff
            // successor shares its predecessor's).
            worktree: worktree.clone().or_else(|| request.shared_worktree.clone()),
            companion_of: None,
            launch: (!options.is_empty()).then_some(options),
            reviewer: None,
            review_of: None,
            reviewing: request.reviewing.clone(),
            account,
            continues: None,
            opened_by: opened_by.clone(),
            handoffs: Vec::new(),
            rulings: Vec::new(),
            work_state: None,
            answer: None,
            start_sessions: None,
            start_requests: Vec::new(),
            starts_made: 0,
            remote_children: Vec::new(),
            owner: request
                .top_level
                .then(|| super::endings::OPERATOR_OWNER.to_owned()),
            ending: None,
            ended: None,
            end_requests: Vec::new(),
            stale: None,
            never_relaunch: false,
            no_build_budget: request.build_budget == Some(false),
            spec_builder,
            labels: first_labels,
        };
        if record
            .launch
            .as_ref()
            .is_some_and(agent::AgentLaunch::bypasses_permissions)
        {
            // Said where the operator's hub logs go, not only in a browser.
            eprintln!(
                "fw hub: session {} ({}) starts {} with its permission checks off",
                record.name,
                record.id,
                record.kind.as_str()
            );
        }
        let launched = self.launch(
            record,
            request.cols,
            request.rows,
            resumed.is_some(),
            prompt.as_deref(),
        );
        if launched.is_err()
            && let Some(worktree) = &worktree
        {
            // Nothing runs in it and nothing was done there: undo the cut.
            let _ = git::remove(worktree, true);
        }
        launched
    }

    /// The first folder, across workspaces in order, whose `origin` is the
    /// same repository as `origin` (see [`git::repository_key`]).
    pub(crate) fn folder_by_origin(&self, origin: &str) -> Result<(String, PathBuf), HubError> {
        let wanted = git::repository_key(origin);
        for workspace in self.workspaces() {
            for folder in &workspace.folders {
                if git::origin_url(&folder.path).is_some_and(|u| git::repository_key(&u) == wanted)
                {
                    return Ok((workspace.id.clone(), folder.path.clone()));
                }
            }
        }
        Err(StateError::Invalid(format!(
            "no folder on this hub has origin {origin}: add a clone of it to a workspace"
        ))
        .into())
    }

    /// `repo` as one of `workspace`'s folders (canonical), else refused.
    pub(crate) fn workspace_folder(
        &self,
        workspace: &crate::state::Workspace,
        repo: &std::path::Path,
    ) -> Result<PathBuf, HubError> {
        if workspace.has_folder(repo) {
            return Ok(repo.to_path_buf());
        }
        let canonical = repo
            .canonical()
            .map_err(|e| StateError::Invalid(format!("folder {}: {e}", repo.display())))?;
        // A spec builder's repo of its own counts as its workspace's: its
        // children (a reviewer) cut their worktrees from it.
        let builder_repo = || {
            self.store().sessions().iter().any(|s| {
                s.workspace_id == workspace.id
                    && s.spec_builder.is_some()
                    && s.worktree
                        .as_ref()
                        .is_some_and(|w| w.is_clone() && w.path == canonical)
            })
        };
        if !workspace.has_folder(&canonical) && !builder_repo() {
            return Err(StateError::Invalid(format!(
                "folder {} is not part of workspace {}",
                canonical.display(),
                workspace.name
            ))
            .into());
        }
        Ok(canonical)
    }

    /// Spawn and record a new session.
    pub(crate) fn launch(
        self: &Arc<Self>,
        mut record: SessionRecord,
        cols: Option<u16>,
        rows: Option<u16>,
        resume: bool,
        prompt: Option<&str>,
    ) -> Result<SessionView, HubError> {
        let id = record.id.clone();
        super::labels::seed(&mut record);
        // Insert the live entry and the record under the store lock so the
        // exit callback (which also takes it) cannot observe a session that
        // is live but unrecorded.
        let mut store = self.store();
        let session = match self.spawn_pty(&record, cols, rows, resume, prompt) {
            Ok(session) => session,
            Err(e) => {
                self.board().untrack(&id);
                return Err(e);
            }
        };
        if let Err(e) = store.insert_session(record.clone()) {
            drop(store);
            self.board().untrack(&id);
            session.kill(Duration::ZERO);
            session.release();
            return Err(e.into());
        }
        self.live().insert(id, session);
        drop(store);
        let set: crate::labels::Change = record
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        let before = set.keys().map(|k| (k.clone(), None)).collect();
        self.record_labels(&record.id, set, before);
        self.refresh_parents();
        self.git.nudge(badge_key(&record));
        self.emit(HubEvent::Sessions);
        if let Some(session) = self.event_session(&record.id) {
            self.emit_lifecycle("session.created", serde_json::json!({ "session": session }));
        }
        Ok(self.view(record))
    }

    /// The conversation a new `kind` session in `cwd` resumes: `resume`'s
    /// id, or the folder's newest ([`RESUME_LATEST`]). Refused for a shell,
    /// with a first prompt or a new worktree, for a conversation the agent
    /// CLI has not filed under `cwd`, and for one a running session holds.
    fn resume_target(
        &self,
        kind: SessionKind,
        cwd: &std::path::Path,
        resume: &str,
        prompt: bool,
        worktree: bool,
    ) -> Result<String, HubError> {
        let refuse = |why: String| -> HubError { StateError::Invalid(why).into() };
        if !kind.is_agent() {
            return Err(refuse(
                "resume is for claude and codex sessions; a shell has no conversation".into(),
            ));
        }
        if prompt {
            return Err(refuse(
                "a resumed conversation takes no first prompt: send it once it is up".into(),
            ));
        }
        if worktree {
            return Err(refuse(
                "a resumed conversation runs in the folder it was filed under, not a new worktree"
                    .into(),
            ));
        }
        let claude_dir = self.options.claude_config_dir.as_deref();
        let codex_home = self.options.codex_home.as_deref();
        let id = if resume == RESUME_LATEST {
            conversations::latest(kind, claude_dir, codex_home, cwd)
                .map(|c| c.id)
                .ok_or_else(|| {
                    refuse(format!(
                        "no {} conversation in {} to continue",
                        kind.as_str(),
                        cwd.display()
                    ))
                })?
        } else {
            let id = resume.trim();
            let filed = agent::is_conversation_id(id)
                && match kind {
                    SessionKind::Claude => claude_dir.is_some_and(|dir| {
                        dir.join("projects")
                            .join(agent::claude_project_dir_name(cwd))
                            .join(format!("{id}.jsonl"))
                            .is_file()
                    }),
                    SessionKind::Codex => {
                        codex_home.is_some_and(|home| agent::codex_rollout(home, id).is_some())
                    }
                    SessionKind::Shell => false,
                };
            if !filed {
                return Err(refuse(format!(
                    "{id:?} is not a {} conversation of {} (`fw hub conversations` lists them)",
                    kind.as_str(),
                    cwd.display()
                )));
            }
            id.to_owned()
        };
        if let Some(holder) = self.conversation_holder(&id) {
            return Err(StateError::Conflict(format!(
                "conversation {id} is open in session {}: attach to it, or stop it first",
                holder.label()
            ))
            .into());
        }
        Ok(id)
    }

    /// The running session whose agent is in conversation `id`.
    fn conversation_holder(&self, id: &str) -> Option<SessionRecord> {
        self.store()
            .sessions()
            .iter()
            .find(|s| {
                s.agent_session_id.as_deref() == Some(id)
                    && s.state.is_running()
                    && s.fallback_command.is_none()
            })
            .cloned()
    }

    /// `kind` conversations of one of `workspace_id`'s folders (default:
    /// its first), newest first, each with the running session holding it.
    /// Blocking (reads the agents' files).
    pub fn conversations(
        &self,
        workspace_id: &str,
        folder: Option<&std::path::Path>,
        kind: SessionKind,
        limit: usize,
    ) -> Result<Vec<ConversationView>, HubError> {
        let workspace = self.workspace(workspace_id)?;
        let folder = match folder {
            None => workspace.first_folder().to_path_buf(),
            Some(folder) if workspace.has_folder(folder) => folder.to_path_buf(),
            Some(folder) => {
                return Err(StateError::Invalid(format!(
                    "folder {} is not part of workspace {}",
                    folder.display(),
                    workspace.name
                ))
                .into());
            }
        };
        let list = match kind {
            SessionKind::Claude => self
                .options
                .claude_config_dir
                .as_deref()
                .map(|dir| conversations::claude(dir, &folder, limit)),
            SessionKind::Codex => self
                .options
                .codex_home
                .as_deref()
                .map(|home| conversations::codex(home, &folder, limit)),
            SessionKind::Shell => {
                return Err(StateError::Invalid(
                    "conversations are claude's or codex's; a shell has none".into(),
                )
                .into());
            }
        };
        Ok(list
            .unwrap_or_default()
            .into_iter()
            .map(|conversation| {
                let open_in =
                    self.conversation_holder(&conversation.id)
                        .map(|s| super::SessionRef {
                            id: s.id,
                            name: s.name,
                        });
                ConversationView {
                    conversation,
                    open_in,
                }
            })
            .collect())
    }

    /// Re-read `record`'s git badge shortly (a command just ran there).
    pub(crate) fn nudge_badge_soon(&self, record: &SessionRecord) {
        self.git
            .nudge_after(badge_key(record), &[BADGE_AFTER_RUN, BADGE_AFTER_RUN * 4]);
    }

    /// An agent session's companion shell (same directory, worktree
    /// included), started on demand: the running one, else its ended one
    /// relaunched in place, else a new shell placed right after the
    /// agent. Returns it and whether it was (re)started now.
    pub fn companion(
        self: &Arc<Self>,
        agent_id: &str,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<(SessionView, bool), HubError> {
        let _one = self
            .companion_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (agent, companions) = {
            let store = self.store();
            let agent = store.session(agent_id)?.clone();
            let companions: Vec<SessionRecord> = store
                .sessions()
                .iter()
                .filter(|s| s.companion_of.as_deref() == Some(agent.id.as_str()))
                .cloned()
                .collect();
            (agent, companions)
        };
        if !agent.kind.is_agent() {
            return Err(StateError::Invalid(format!(
                "session {:?} is a {} session; only agent sessions have companion shells",
                agent.name,
                agent.kind.as_str()
            ))
            .into());
        }
        let alive = |s: &SessionRecord| {
            s.state.is_running()
                && self
                    .live_session(&s.id)
                    .is_some_and(|l| l.exit_info().is_none())
        };
        if let Some(running) = companions.iter().find(|s| alive(s)) {
            return Ok((self.view(running.clone()), false));
        }
        if let Some(ended) = companions.iter().find(|s| !s.state.is_running()) {
            return Ok((self.restart_session(&ended.id, cols, rows)?, true));
        }
        let workspace = self.workspace(&agent.workspace_id)?;
        if !workspace.has_folder(agent.folder()) {
            return Err(StateError::Invalid(format!(
                "folder {} is no longer part of workspace {}",
                agent.folder().display(),
                workspace.name
            ))
            .into());
        }
        if !agent.cwd.is_dir() {
            return Err(StateError::Invalid(format!(
                "{}'s directory {} no longer exists",
                agent.name,
                agent.cwd.display()
            ))
            .into());
        }
        let record = SessionRecord {
            id: new_id(),
            workspace_id: agent.workspace_id.clone(),
            name: self.unique_session_name(&format!("{} shell", agent.name)),
            kind: SessionKind::Shell,
            cwd: agent.cwd.clone(),
            command: self.options.default_shell.clone(),
            agent_session_id: None,
            created_at: Utc::now(),
            state: SessionState::Running,
            fallback_command: None,
            worktree: agent.worktree.clone(),
            companion_of: Some(agent.id.clone()),
            launch: None,
            reviewer: None,
            review_of: None,
            reviewing: None,
            account: None,
            continues: None,
            opened_by: None,
            handoffs: Vec::new(),
            rulings: Vec::new(),
            work_state: None,
            answer: None,
            start_sessions: None,
            start_requests: Vec::new(),
            starts_made: 0,
            remote_children: Vec::new(),
            owner: None,
            ending: None,
            ended: None,
            end_requests: Vec::new(),
            stale: None,
            never_relaunch: false,
            no_build_budget: agent.no_build_budget,
            spec_builder: agent.spec_builder.clone(),
            labels: Default::default(),
        };
        Ok((self.launch(record, cols, rows, false, None)?, true))
    }

    /// Paste `text` into an agent session's companion shell, starting it
    /// first when none runs and waiting (at most [`READY_TIMEOUT`]) for its
    /// prompt; Enter only with `run` (as [`Hub::paste`]).
    pub fn send_to_companion(
        self: &Arc<Self>,
        agent_id: &str,
        text: &str,
        run: bool,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<CompanionPaste, HubError> {
        // Refuse a bad paste before starting anything for it.
        crate::transcript::check_paste(text)?;
        let (view, created) = self.companion(agent_id, cols, rows)?;
        let id = view.record.id.clone();
        let ready = if created {
            let session = self.live_session(&id).ok_or_else(|| {
                StateError::Conflict(format!("{:?} did not start", view.record.name))
            })?;
            wait_ready(&session, READY_TIMEOUT)?
        } else {
            Readiness::Running
        };
        let paste = self.paste(&id, text, run)?;
        Ok(CompanionPaste {
            session: self.session(&id)?,
            created,
            ready,
            paste,
        })
    }

    /// Spawn the PTY for `record` (its argv, cwd, and id); its exit is
    /// recorded against the id. An agent session also gets its launch
    /// arguments, a fresh report secret, and a fresh `unknown` status --
    /// unless it runs its `fallback_command` (restored as a plain shell),
    /// which launches as a shell. Claude Code resumes its conversation
    /// whenever a transcript exists; Codex only with `resume` (a restore
    /// whose plan said so), as `codex resume <id>`.
    pub(super) fn spawn_pty(
        self: &Arc<Self>,
        record: &SessionRecord,
        cols: Option<u16>,
        rows: Option<u16>,
        resume: bool,
        prompt: Option<&str>,
    ) -> Result<Arc<PtySession>, HubError> {
        // Never fall back to wherever the PTY layer would start it (the
        // hub's own directory or $HOME) while the record says otherwise.
        if !record.cwd.is_dir() {
            return Err(StateError::Invalid(format!(
                "its working directory {} no longer exists",
                record.cwd.display()
            ))
            .into());
        }
        // A builder's folders run the hub's commands in its sandbox from
        // before anything runs there.
        self.confine_builder(record);
        let weak: Weak<Self> = Arc::downgrade(self);
        let exit_id = record.id.clone();
        let (kind, mut argv) = match &record.fallback_command {
            Some(fallback) => (SessionKind::Shell, fallback.clone()),
            None => (record.kind, record.command.clone()),
        };
        let mut env = vec![
            (report::SESSION_ENV.to_owned(), record.id.clone()),
            ("FLYWHEEL_HUB_WORKSPACE".into(), record.workspace_id.clone()),
        ];
        let mut generation = None;
        let mut env_remove: Vec<String> = agent::INHERITED_AGENT_ENV
            .iter()
            .copied()
            .chain([report::SOCKET_ENV, report::SECRET_ENV])
            .map(str::to_owned)
            .collect();
        if let Some(account) = record
            .account
            .as_deref()
            .filter(|_| kind == SessionKind::Claude)
        {
            // Read at every spawn: a replaced token applies on relaunch.
            let token = crate::accounts::token(&self.options.state_dir, account)
                .map_err(|e| StateError::Invalid(e.to_string()))?;
            env.push((crate::accounts::TOKEN_ENV.to_owned(), token));
            env_remove.extend(
                crate::accounts::OUTRANKING_ENV
                    .iter()
                    .map(|v| (*v).to_owned()),
            );
        }
        if kind.is_agent() {
            let key = self
                .board()
                .track(&record.id, &record.workspace_id)
                .map_err(HubError::Internal)?;
            generation = Some(key.generation);
            // Its reviews, notes, drafts, and scratch output go here,
            // outside every repo, instead of into the tree.
            // One that cannot be made does not keep the session from
            // starting: it runs without one.
            let artifacts =
                match crate::reports::ensure_artifacts_dir(&self.options.state_dir, &record.id) {
                    Ok(dir) => {
                        env.push((
                            crate::reports::ARTIFACTS_ENV.to_owned(),
                            dir.to_string_lossy().into_owned(),
                        ));
                        Some(dir)
                    }
                    Err(e) => {
                        eprintln!("fw hub: session {}: no artifacts dir: {e}", record.id);
                        None
                    }
                };
            let report = self.options.report_command.as_deref();
            let hub_url = self.agent_url();
            let options = record.launch.clone().unwrap_or_default();
            // The first prompt goes to a new conversation only.
            let mut resuming = resume;
            match kind {
                SessionKind::Claude => {
                    if let Some(conversation) = &record.agent_session_id {
                        let exists = self.claude_transcript_exists(record, conversation);
                        resuming |= exists;
                        let theirs = agent::claude_user_settings(
                            self.options.claude_config_dir.as_deref(),
                            &record.cwd,
                        );
                        // The CLI this spawn runs: a running session on an
                        // older one says nothing about it.
                        let version = argv
                            .first()
                            .and_then(|program| self.claude_version_of(program));
                        let takes = |since| version.is_some_and(|v| v >= since);
                        let http_hooks = hub_url.is_some()
                            && !theirs.restricts_http_hooks
                            && takes(agent::CLAUDE_HTTP_HOOKS_SINCE);
                        let wiring = agent::ClaudeWiring {
                            report,
                            hub_url: hub_url.as_deref(),
                            http_hooks,
                            status_line: theirs.status_line.as_ref(),
                            autocompact: takes(agent::CLAUDE_AUTOCOMPACT_SINCE)
                                .then_some(agent::CLAUDE_AUTOCOMPACT_WINDOW),
                            artifacts: artifacts.as_deref(),
                        };
                        argv.extend(agent::claude_args(conversation, exists, &wiring));
                    }
                    argv.extend(options.args(kind));
                }
                SessionKind::Codex => {
                    let theirs = agent::codex_user_instructions(self.options.codex_home.as_deref());
                    argv.extend(agent::codex_args(
                        report,
                        hub_url.as_deref(),
                        theirs.as_deref(),
                    ));
                    if let Some(dir) = &artifacts {
                        argv.extend(agent::codex_writable_root_args(
                            self.options.codex_home.as_deref(),
                            dir,
                        ));
                    }
                    argv.extend(options.args(kind));
                    if let Some(thread) = record.agent_session_id.as_deref().filter(|_| resume) {
                        argv.extend(agent::codex_resume_args(thread));
                    }
                }
                SessionKind::Shell => {}
            }
            if let Some(prompt) = prompt.filter(|_| !resuming) {
                argv.extend(agent::prompt_args(kind, prompt));
            }
            env.push((
                report::SOCKET_ENV.to_owned(),
                self.report_socket().to_string_lossy().into_owned(),
            ));
            env.push((
                report::SECRET_ENV.to_owned(),
                key.secret.expose().to_owned(),
            ));
        }
        if let Some(spec) = &record.spec_builder {
            // Never unsandboxed: no bwrap now means no spawn.
            let sandbox = self.builder_sandbox(record, spec)?;
            argv.splice(0..0, sandbox);
            env_remove.push(crate::endpoint::TOKEN_ENV.to_owned());
        }
        // The build budget's pool and test threads, unless the hub's own
        // environment or the spawn already sets them.
        let budget = self.budget_env(record, &env);
        env.extend(budget);
        let session = PtySession::spawn(
            SpawnSpec {
                argv,
                cwd: record.cwd.clone(),
                env,
                // Another hub's report channel (a hub run inside a hub
                // session) and an enclosing agent's markers stay out; so
                // does what would outrank an account's token.
                env_remove,
                cols: cols.filter(|&c| c > 0).unwrap_or(DEFAULT_COLS),
                rows: rows.filter(|&r| r > 0).unwrap_or(DEFAULT_ROWS),
                scrollback_lines: self.tunables().scrollback_lines,
            },
            move |exit| {
                if let Some(hub) = weak.upgrade() {
                    hub.on_session_exit(&exit_id, generation, exit);
                }
            },
        )?;
        if let Some(generation) = generation {
            self.monitor_agent(kind, &record.id, generation, &session);
        }
        Ok(session)
    }

    /// Whether the agent CLI has `record`'s conversation on disk to resume:
    /// Claude Code's transcript, Codex's rollout.
    pub(super) fn conversation_exists(&self, record: &SessionRecord) -> bool {
        let Some(conversation) = record.agent_session_id.as_deref() else {
            return false;
        };
        match record.kind {
            SessionKind::Claude => self.claude_transcript_exists(record, conversation),
            SessionKind::Codex => self
                .options
                .codex_home
                .as_deref()
                .and_then(|home| agent::codex_rollout(home, conversation))
                .is_some(),
            SessionKind::Shell => false,
        }
    }

    /// Whether Claude Code already has a transcript for `conversation` (a
    /// relaunch then resumes it; reusing `--session-id` would be refused).
    fn claude_transcript_exists(&self, record: &SessionRecord, conversation: &str) -> bool {
        self.options
            .claude_config_dir
            .as_deref()
            .and_then(|dir| agent::claude_transcript(dir, &record.cwd, conversation))
            .is_some()
    }

    /// Resolve an agent kind's CLI, or explain that it is not installed.
    pub(crate) fn agent_program(&self, kind: SessionKind) -> Result<PathBuf, HubError> {
        let program = self.options.agents.program(kind).unwrap_or_default();
        agent::which_agent(program).ok_or_else(|| {
            StateError::Invalid(format!(
                "{} is not installed: no {program:?} on the hub's PATH",
                kind.as_str()
            ))
            .into()
        })
    }

    /// Which session kinds this host can launch.
    pub fn kinds(&self) -> Vec<KindAvailability> {
        SessionKind::ALL
            .into_iter()
            .map(|kind| {
                let program = match kind {
                    SessionKind::Shell => self
                        .options
                        .default_shell
                        .first()
                        .and_then(|shell| which(shell)),
                    agent => self.agent_program(agent).ok(),
                };
                KindAvailability {
                    kind,
                    available: program.is_some(),
                    program,
                }
            })
            .collect()
    }

    /// Rename a session.
    pub fn rename_session(&self, id: &str, name: &str) -> Result<SessionView, HubError> {
        let record = self.store().rename_session(id, name)?;
        self.emit(HubEvent::Sessions);
        Ok(self.view(record))
    }

    /// `base` when no session has that name, else `base 2`, `base 3`, ...
    pub(crate) fn unique_session_name(&self, base: &str) -> String {
        let store = self.store();
        let taken = |name: &str| store.sessions().iter().any(|s| s.name == name);
        let base: String = base
            .chars()
            .take(crate::state::MAX_NAME_CHARS - 4)
            .collect();
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|name| !taken(name))
            .unwrap_or(base)
    }

    pub(super) fn default_session_name(&self, workspace_id: &str, command: &[String]) -> String {
        let program = command
            .first()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "shell".into());
        // Unique across the hub, so the default name addresses it (`fw hub
        // send <name>`).
        let store = self.store();
        let sessions = store.sessions();
        // Numbered per program: the first Claude session is `claude 1`
        // even after two shells.
        let prefix = format!("{program} ");
        let count = sessions
            .iter()
            .filter(|s| s.workspace_id == workspace_id && s.name.starts_with(&prefix))
            .count();
        (count + 1..)
            .map(|n| format!("{program} {n}"))
            .find(|name| !sessions.iter().any(|s| s.name == *name))
            .unwrap_or_else(|| program.clone())
    }

    /// Record an exit. The exited PTY stays in the live map -- its
    /// scrollback remains attachable -- until the session is removed.
    pub(super) fn on_session_exit(&self, id: &str, generation: Option<u64>, exit: ExitInfo) {
        let exit_json = serde_json::json!({ "code": exit.code, "signal": exit.signal });
        // Its watches end with it, unless the hub hung it up (a stop, a
        // relaunch after an upgrade): it comes back as itself.
        let stopping = self.activity().is_stopping();
        let noted = self.take_ending(id);
        let (relaunching, by) = self.store().session(id).map_or((false, None), |r| {
            let by = r
                .ending
                .as_ref()
                .map(|e| e.by.tag())
                .or_else(|| r.ended.as_ref().map(|e| e.by.tag()));
            (r.stale.as_ref().is_some_and(|s| s.hung_up_at.is_some()), by)
        });
        let by = noted.or(by);
        let _ = self.store().mark_exited(id, exit);
        if !stopping && !relaunching {
            // Its children pass to its successor (or up its chain) now that
            // it is gone: their `fw.parent` says so before any watch on
            // them is handed on.
            self.refresh_parents();
            self.drop_watches_of(id);
            self.drop_leases_of(id);
        }
        let reason = if stopping {
            "hub stop"
        } else if relaunching {
            "relaunch"
        } else {
            crate::watch::EXITED
        };
        self.record_exit(id, reason, by);
        if let Some(generation) = generation {
            let source = StatusSource::Hub {
                reason: "the agent's process exited".into(),
            };
            self.apply_signal(id, generation, Signal::Ended, None, source);
        }
        self.emit(HubEvent::Sessions);
        if let Some(session) = self.event_session(id) {
            let mut payload = serde_json::json!({ "session": session, "exit": exit_json });
            if self.activity().is_stopping() {
                // Hung up by `fw hub stop`, not ended of its own.
                payload["hub_stopping"] = serde_json::Value::Bool(true);
            }
            if self
                .store()
                .session(id)
                .is_ok_and(|r| r.stale.as_ref().is_some_and(|s| s.hung_up_at.is_some()))
            {
                // Hung up to be relaunched after an upgrade.
                payload["relaunching"] = serde_json::Value::Bool(true);
            }
            self.emit_lifecycle("session.exited", payload);
        }
    }

    /// Hang up a session's processes (SIGHUP, SIGKILL after
    /// [`KILL_GRACE`]): the leader if it runs, plus anything it left behind
    /// in its session. The record stays (as exited) until
    /// [`Hub::remove_session`]. A conflict when there is nothing to kill.
    pub fn kill_session(&self, id: &str) -> Result<(), HubError> {
        let label = self.store().session(id)?.label();
        let Some(session) = self.live_session(id) else {
            return Err(StateError::Conflict(format!(
                "session {label} has no process on this server"
            ))
            .into());
        };
        if session.exit_info().is_some() && session.session_processes().is_empty() {
            return Err(StateError::Conflict(format!("session {label} has already exited")).into());
        }
        session.kill(KILL_GRACE);
        Ok(())
    }

    /// Kill (if running) and forget a session.
    pub fn remove_session(&self, id: &str) -> Result<(), HubError> {
        let described = self.event_session(id);
        let ending = self.store().session(id).ok().cloned();
        let mut store = self.store();
        let queued = store
            .queue(id)
            .map_or(0, crate::queue::SessionQueue::pending_count);
        let next = store
            .queue(id)
            .and_then(|q| q.head().map(|i| crate::queue::event_item(i, None)));
        let relaid = store.remove_session(id)?;
        let live = self.live().remove(id);
        drop(store);
        // Its artifacts dir ages from now (see `crate::artifacts::prune`).
        crate::artifacts::mark_removed(&self.options.state_dir, id);
        self.drop_watches_of(id);
        self.drop_leases_of(id);
        self.board().untrack(id);
        self.queue_runtime().forget(id);
        if let Some(record) = ending {
            self.ending_removed(&record);
        }
        self.refresh_parents();
        if let Some(session) = live {
            forget(&session);
        }
        // Its usage moves to the archive now, so no rollup misses it.
        self.commands.forget(&[id.to_owned()]);
        self.emit(HubEvent::Sessions);
        if let Some((workspace_id, rev)) = relaid {
            self.emit(HubEvent::Layout { workspace_id, rev });
        }
        // Its share links end with it: a link to nothing would still count
        // against the live-link cap and answer for a session that is gone.
        match self.shares().revoke_all(Some(id)) {
            Ok(revoked) => {
                for info in revoked {
                    self.emit_lifecycle(
                        "share.revoked",
                        serde_json::json!({ "session": described.clone(), "share": info.event() }),
                    );
                }
            }
            Err(e) => eprintln!("fw hub: removing session {id}: its share links stay: {e}"),
        }
        if let Some(session) = described {
            if queued > 0 {
                // Its queue goes with it: whoever queued must hear of it.
                self.emit_lifecycle(
                    "queue.stalled",
                    serde_json::json!({
                        "session": session.clone(),
                        "reason": "the session was removed",
                        "item": next,
                        "pending": queued,
                    }),
                );
            }
            self.emit_lifecycle("session.removed", serde_json::json!({ "session": session }));
        }
        Ok(())
    }
}
