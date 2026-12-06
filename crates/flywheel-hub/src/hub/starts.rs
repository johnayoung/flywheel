//! Agents starting agents: the `start_session` tool ([`Hub::agent_start`])
//! and `fw hub new` run inside an agent session ([`Hub::open_session`]).
//!
//! Whether a session's agent may start sessions is its own setting
//! (`start_sessions`), else the hub's `agent_starts.policy`: `allowed`
//! starts at once, `ask` keeps the start on the asking session's record
//! until the operator starts or declines it (never cleared otherwise),
//! `off` refuses. Every start is held to the `[agent_starts]` limits,
//! checked again when a waiting one is started. A started session is
//! linked to its starter (`opened_by`), and its first prompt says who
//! started it and where its results go.
//!
//! These rules bind the tool and the CLI, not an agent with a shell: it
//! can read the hub's token and call the API itself.

use super::{CreateSession, Hub, HubError, HubEvent, NewWorktree, SessionRef, SessionView};
use crate::agent::{self, AgentLaunch};
use crate::config::AgentStarts;
use crate::git::WorktreeRef;
use crate::state::{
    PendingStart, SessionRecord, SessionState, StartPolicy, StateError, WorktreeRequest, new_id,
    validate_name,
};
use crate::telemetry::ItemStatus;
use crate::util::Canonical;
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

/// What an agent asks the `start_session` tool for.
#[derive(Debug, Clone, Default)]
pub struct AgentStart {
    pub name: String,
    /// The new session's whole first prompt.
    pub prompt: String,
    /// One of the workspace's folders; default: the agent's own directory.
    pub folder: Option<PathBuf>,
    /// Run it in a new sibling worktree.
    pub worktree: Option<WorktreeRequest>,
    /// Default: the agent's own.
    pub model: Option<String>,
    /// One of this hub's accounts for its kind; default: the agent's own.
    pub account: Option<String>,
    /// Start it as the operator's (a top-level session), not the agent's.
    pub top_level: bool,
    /// Start it as a requested reviewer of this head.
    pub reviewing: Option<String>,
}

/// What became of a request to open a session.
#[derive(Debug)]
pub enum Opened {
    Started(Box<SessionView>),
    /// Kept for the operator on the record of `from` (the asking session).
    Waiting {
        from: SessionRef,
        request: Box<PendingStart>,
    },
}

pub(super) fn refused(why: impl Into<String>) -> HubError {
    StateError::Invalid(why.into()).into()
}

pub(super) fn running_agent(record: &SessionRecord) -> bool {
    record.runs_agent() && record.state == SessionState::Running
}

/// `record`'s place in its opened-by chain: 0 for a session nobody
/// started, 1 for one its starter's operator opened, and so on.
fn depth_of(record: &SessionRecord, sessions: &[SessionRecord]) -> usize {
    let mut depth = 0;
    let mut seen = HashSet::from([record.id.as_str()]);
    let mut at = record.opened_by.as_deref();
    while let Some(id) = at {
        if !seen.insert(id) {
            break;
        }
        depth += 1;
        at = sessions
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.opened_by.as_deref());
    }
    depth
}

/// Why `caller` may not start one more session now, naming the limit.
///
/// `away`: its children running on other machines; `pending`: its starts
/// there still in flight (each counts as running and as started).
fn over_limit(
    caller: &SessionRecord,
    sessions: &[SessionRecord],
    limits: &AgentStarts,
    away: usize,
    pending: usize,
) -> Option<String> {
    // A child of a lead on another hub starts nothing: that hub cannot
    // see its starts, so no depth limit would hold across machines.
    if caller.labels.contains_key(crate::labels::PARENT_HUB) {
        return Some(format!(
            "{} was started from another machine: it starts no sessions (agent_starts.max_depth \
             holds across machines); ask its lead",
            caller.name
        ));
    }
    let mine = sessions
        .iter()
        .filter(|s| running_agent(s) && s.opened_by.as_deref() == Some(caller.id.as_str()))
        .count()
        + away
        + pending;
    if mine >= limits.max_running {
        return Some(format!(
            "limit agent_starts.max_running ({}) reached: {} already runs {mine} sessions it \
             started (on this machine and others); one must end first",
            limits.max_running, caller.name
        ));
    }
    let made = caller.starts_made as usize + pending;
    if made >= limits.max_total {
        return Some(format!(
            "limit agent_starts.max_total ({}) reached: {} has started {made} sessions",
            limits.max_total, caller.name
        ));
    }
    let depth = depth_of(caller, sessions) + 1;
    if depth > limits.max_depth {
        return Some(format!(
            "limit agent_starts.max_depth ({}) reached: the new session would be {depth} \
             starts deep",
            limits.max_depth
        ));
    }
    let hub = sessions
        .iter()
        .filter(|s| {
            running_agent(s)
                && (s.opened_by.is_some() || s.labels.contains_key(crate::labels::PARENT_HUB))
        })
        .count();
    if hub >= limits.max_hub {
        return Some(format!(
            "limit agent_starts.max_hub ({}) reached: {hub} agent-started sessions run on this hub",
            limits.max_hub
        ));
    }
    None
}

pub(super) fn trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn plan_mark(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Done => "[x]",
        ItemStatus::Active => "[>]",
        ItemStatus::Cancelled => "[-]",
        ItemStatus::Pending => "[ ]",
    }
}

/// `ms` milliseconds as `3h 12m`, `12m`, or `40s`.
pub(super) fn span(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        s if s >= 3600 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

impl Hub {
    /// Whether session `record`'s agent may start sessions: its own
    /// setting, else the hub's.
    pub fn start_policy(&self, record: &SessionRecord) -> StartPolicy {
        record
            .start_sessions
            .unwrap_or_else(|| self.tunables().agent_starts.policy)
    }

    /// Set whether session `id`'s agent may start sessions (`None`: the
    /// hub's default).
    pub fn set_start_policy(
        &self,
        id: &str,
        policy: Option<StartPolicy>,
    ) -> Result<SessionView, HubError> {
        {
            let store = self.store();
            if !store.session(id)?.runs_agent() {
                return Err(refused(
                    "only an agent session starts sessions: a shell has no such setting",
                ));
            }
        }
        let record = self.store().set_start_policy(id, policy)?;
        self.emit(HubEvent::Sessions);
        Ok(self.view(record))
    }

    /// Why agent session `id` may not start one more session now.
    pub(super) fn check_start_limits(&self, id: &str) -> Result<SessionRecord, HubError> {
        let limits = self.tunables().agent_starts;
        let caller = self.store().session(id)?.clone();
        let away = self.remote_running(&caller);
        let pending = self.remote_in_flight(id);
        let store = self.store();
        match over_limit(&caller, store.sessions(), &limits, away, pending) {
            Some(why) => Err(refused(why)),
            None => Ok(caller),
        }
    }

    /// Start `request` for agent session `caller`, within the limits:
    /// linked to it, its prompt under a line saying who started it, and
    /// counted against its total.
    pub(super) fn start_for(
        self: &Arc<Self>,
        caller: &str,
        mut request: CreateSession,
    ) -> Result<SessionView, HubError> {
        let _gate = self
            .start_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let caller = self.check_start_limits(caller)?;
        if let Some(prompt) = request.prompt.take().filter(|p| !p.trim().is_empty()) {
            request.prompt = Some(started_prompt(&caller, &prompt, request.top_level));
        }
        request.opened_by = Some(caller.id.clone());
        let top_level = request.top_level;
        let view = self.create_session(request)?;
        if top_level {
            // Its `fw.parent`, seeded from its opener, goes: it is a root.
            self.refresh_parents();
        }
        // The caller may be gone meanwhile: nothing left to count on.
        let _ = self.store().count_start(&caller.id);
        // Its report is its closing message: a watch carries it back.
        self.ensure_children_watch(&caller.id);
        Ok(view)
    }

    /// Agent session `caller` starts a new agent session (the
    /// `start_session` tool): its own kind, account, and launch options
    /// (but `model`), in its directory unless `start` names a folder.
    /// Started at once, kept for the operator, or refused, as its policy
    /// says.
    pub fn agent_start(
        self: &Arc<Self>,
        caller: &str,
        start: AgentStart,
    ) -> Result<Opened, HubError> {
        let from = self.store().session(caller)?.clone();
        if !from.runs_agent() {
            return Err(refused(format!(
                "{} is not an agent session: only an agent starts sessions",
                from.name
            )));
        }
        let policy = self.start_policy(&from);
        if policy == StartPolicy::Off {
            return Err(refused(format!(
                "starting sessions is off for {} (its start-sessions setting, or hub.toml \
                 agent_starts.policy); ask the operator to start it, or hand off",
                from.name
            )));
        }
        let account = self.start_account(&from, start.account.as_deref())?;
        // Its account's quota: refused when a window is all but used.
        self.quota_gate(from.kind, account.as_deref())?;
        let name = trimmed(Some(&start.name))
            .ok_or_else(|| refused("give the new session a short name"))?;
        let name = validate_name(&name)?;
        let prompt = agent::validate_prompt(Some(&start.prompt))
            .map_err(StateError::Invalid)?
            .ok_or_else(|| refused("give the new session's whole first prompt"))?;
        // A child does one job and stops; its starter closes it.
        let prompt = if start.top_level {
            prompt
        } else {
            format!(
                "From the flywheel hub: you were started by {lead} for one job. Do it, report it \
                 by ending your turn, and stop; {lead} ends this session after. Do not take on \
                 further work.\n\n{prompt}",
                lead = from.name
            )
        };
        let workspace = self.workspace(&from.workspace_id)?;
        // A folder that is a worktree the hub tracks (adopted, or another
        // session's) runs the session in it; else it is a workspace folder.
        let in_worktree = start
            .folder
            .as_deref()
            .and_then(|f| self.tracked_worktree(&workspace, f));
        let folder = match &in_worktree {
            Some(_) => None,
            None => start
                .folder
                .as_deref()
                .map(|f| self.workspace_folder(&workspace, f))
                .transpose()?,
        };
        if in_worktree.is_some() && start.worktree.is_some() {
            return Err(refused(
                "folder is an existing worktree: it cuts no new one (drop worktree)",
            ));
        }
        let worktree = match start.worktree {
            Some(w) => Some(WorktreeRequest {
                task: trimmed(Some(&w.task))
                    .ok_or_else(|| refused("a worktree needs a task name"))?,
                base: trimmed(w.base.as_deref()),
            }),
            None => None,
        };
        let mut launch: AgentLaunch = from.launch.clone().unwrap_or_default();
        if let Some(model) = trimmed(start.model.as_deref()) {
            launch.model = Some(model);
        }
        let pending = PendingStart {
            id: new_id(),
            workspace_id: from.workspace_id.clone(),
            name: Some(self.unique_session_name(&name)),
            kind: from.kind,
            prompt: Some(prompt),
            folder,
            worktree,
            in_worktree,
            launch: (!launch.is_empty()).then_some(launch),
            account,
            created_at: Utc::now(),
            labels: Default::default(),
            build_budget: from.no_build_budget.then_some(false),
            top_level: start.top_level,
            reviewing: start.reviewing,
            spec: false,
        };
        // Resolved now, so a bad folder is refused now.
        self.start_request(&from, &pending)?;
        self.decide_start(&from, policy, pending)
    }

    /// `fw hub new` (the API) opening a session: a local agent session
    /// opening an agent session is held to its start policy and the
    /// limits; anything else opens at once.
    pub fn open_session(self: &Arc<Self>, request: CreateSession) -> Result<Opened, HubError> {
        let opener = trimmed(request.opened_by.as_deref())
            .and_then(|id| self.store().session(&id).ok().cloned())
            .filter(SessionRecord::runs_agent);
        let Some(opener) = opener.filter(|_| request.kind.is_agent()) else {
            return self
                .create_session(request)
                .map(|view| Opened::Started(Box::new(view)));
        };
        let policy = self.start_policy(&opener);
        if policy == StartPolicy::Off {
            return Err(refused(format!(
                "starting sessions is off for {} (its start-sessions setting, or hub.toml \
                 agent_starts.policy): fw hub new from inside it is refused",
                opener.name
            )));
        }
        if policy == StartPolicy::Allowed {
            return self
                .start_for(&opener.id, request)
                .map(|view| Opened::Started(Box::new(view)));
        }
        if request.resume.is_some() {
            return Err(refused(
                "a resumed conversation cannot wait on the operator's approval",
            ));
        }
        let workspace = self.workspace(&request.workspace_id)?;
        let folder = match &request.repo {
            Some(repo) => self.workspace_folder(&workspace, repo)?,
            None => workspace.first_folder().to_path_buf(),
        };
        // Refused now, not when the operator approves it.
        let given: crate::labels::Change = request
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        crate::labels::apply(&mut crate::labels::Labels::new(), &given, None, false)?;
        let pending = PendingStart {
            id: new_id(),
            workspace_id: workspace.id.clone(),
            name: request.name.as_deref().map(validate_name).transpose()?,
            kind: request.kind,
            prompt: agent::validate_prompt(request.prompt.as_deref())
                .map_err(StateError::Invalid)?,
            folder: Some(folder),
            worktree: request.worktree.map(|w| WorktreeRequest {
                task: w.task,
                base: w.base,
            }),
            launch: (!request.launch.is_empty()).then_some(request.launch),
            account: trimmed(request.account.as_deref()),
            created_at: Utc::now(),
            labels: request.labels,
            build_budget: request.build_budget,
            in_worktree: None,
            top_level: false,
            reviewing: None,
            spec: false,
        };
        self.decide_start(&opener, policy, pending)
    }

    /// Start `pending` now (`allowed`) or keep it for the operator (`ask`).
    pub(super) fn decide_start(
        self: &Arc<Self>,
        from: &SessionRecord,
        policy: StartPolicy,
        pending: PendingStart,
    ) -> Result<Opened, HubError> {
        match policy {
            StartPolicy::Allowed => {
                let request = self.start_request(from, &pending)?;
                let view = self.start_for(&from.id, request)?;
                self.spec_posted(from, &pending, &view);
                Ok(Opened::Started(Box::new(view)))
            }
            StartPolicy::Ask => {
                // A start that could not run now is refused now, not after
                // the operator says yes.
                self.check_start_limits(&from.id)?;
                self.store().add_start_request(&from.id, pending.clone())?;
                self.emit(HubEvent::Sessions);
                Ok(Opened::Waiting {
                    from: SessionRef {
                        id: from.id.clone(),
                        name: from.name.clone(),
                    },
                    request: Box::new(pending),
                })
            }
            StartPolicy::Off => Err(refused(format!(
                "starting sessions is off for {}",
                from.name
            ))),
        }
    }

    /// The worktree the hub tracks at `folder` (not itself a workspace
    /// folder): one adopted into this workspace's repos, or a session's
    /// own in this workspace.
    pub(super) fn tracked_worktree(
        &self,
        workspace: &crate::state::Workspace,
        folder: &std::path::Path,
    ) -> Option<WorktreeRef> {
        if workspace.has_folder(folder) {
            return None;
        }
        let path = folder.canonical().ok()?;
        let in_workspace = |w: &WorktreeRef| {
            workspace.has_folder(&w.repo)
                || w.repo.canonical().is_ok_and(|r| workspace.has_folder(&r))
        };
        let store = self.store();
        let adopted = store
            .changes()
            .iter()
            .map(|c| &c.worktree)
            .find(|w| w.path == path && in_workspace(w))
            .cloned();
        adopted.or_else(|| {
            store
                .sessions()
                .iter()
                .filter(|s| s.workspace_id == workspace.id)
                .filter_map(|s| s.worktree.as_ref())
                .find(|w| w.path == path)
                .cloned()
        })
    }

    /// A pending start whose folder is a tracked worktree runs in it.
    pub(super) fn resolve_in_worktree(&self, pending: &mut PendingStart) -> Result<(), HubError> {
        let Some(folder) = pending.folder.clone() else {
            return Ok(());
        };
        let workspace = self.workspace(&pending.workspace_id)?;
        if let Some(found) = self.tracked_worktree(&workspace, &folder) {
            pending.folder = None;
            pending.worktree = None;
            pending.in_worktree = Some(found);
        }
        Ok(())
    }

    /// The session request `pending` (asked by `from`) opens: its folder,
    /// else `from`'s own directory (a new worktree is cut from `from`'s
    /// repo; without one it shares `from`'s worktree).
    pub(super) fn start_request(
        &self,
        from: &SessionRecord,
        pending: &PendingStart,
    ) -> Result<CreateSession, HubError> {
        self.request_of(Some(from), pending)
    }

    /// [`Self::start_request`] for a start with no asking session (a
    /// spec's build once its session is gone): the pending start names its
    /// folder.
    pub(super) fn request_of(
        &self,
        from: Option<&SessionRecord>,
        pending: &PendingStart,
    ) -> Result<CreateSession, HubError> {
        let own = from.and_then(|f| f.worktree.as_ref());
        let (repo, shared): (Option<PathBuf>, Option<WorktreeRef>) =
            match (&pending.folder, &pending.worktree, own) {
                _ if pending.in_worktree.is_some() => (None, pending.in_worktree.clone()),
                (Some(folder), _, _) => (Some(folder.clone()), None),
                (None, Some(_), Some(own)) => (Some(own.repo.clone()), None),
                (None, None, Some(own)) => (None, Some(own.clone())),
                (None, _, None) => (from.map(|f| f.cwd.clone()), None),
            };
        if let Some(repo) = &repo {
            let workspace = self.workspace(&pending.workspace_id)?;
            self.workspace_folder(&workspace, repo)?;
        }
        Ok(CreateSession {
            workspace_id: pending.workspace_id.clone(),
            repo,
            name: pending.name.as_deref().map(|n| self.unique_session_name(n)),
            kind: pending.kind,
            worktree: pending.worktree.as_ref().map(|w| NewWorktree {
                task: w.task.clone(),
                base: w.base.clone(),
                at: None,
            }),
            prompt: pending.prompt.clone(),
            launch: pending.launch.clone().unwrap_or_default(),
            account: pending.account.clone(),
            shared_worktree: shared,
            labels: pending.labels.clone(),
            build_budget: pending.build_budget,
            top_level: pending.top_level,
            reviewing: pending.reviewing.clone(),
            ..CreateSession::default()
        })
    }

    /// The operator starts session `id`'s pending start `start`, with
    /// `prompt` and `name` in place of the asked ones when given; the
    /// asking agent is told. Limits are checked again.
    pub fn approve_start(
        self: &Arc<Self>,
        id: &str,
        start: &str,
        prompt: Option<&str>,
        name: Option<&str>,
    ) -> Result<SessionView, HubError> {
        let from = self.store().session(id)?.clone();
        let mut pending = from
            .start_requests
            .iter()
            .find(|s| s.id == start)
            .cloned()
            .ok_or_else(|| {
                StateError::NotFound(format!("{} has no pending start {start}", from.name))
            })?;
        if let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) {
            pending.prompt = agent::validate_prompt(Some(prompt)).map_err(StateError::Invalid)?;
        }
        if let Some(name) = trimmed(name) {
            pending.name = Some(validate_name(&name)?);
        }
        // A build's start holds the build lock from here to its link, as a
        // start the hub makes itself does: Withdraw and Reopen meet it
        // whole, before it took the request or after it linked.
        let _build = self.spec_build_guard(&pending.id);
        // Taken before the launch, so two clicks start one session; put
        // back if it does not start.
        // Counted in flight until its session is linked to what it was for.
        let _flying = self.start_flying(&pending.id);
        let taken = self.store().remove_start_request(id, start)?;
        let started = self
            .start_request(&from, &pending)
            .and_then(|request| self.start_for(id, request));
        let view = match started {
            Ok(view) => view,
            Err(failed) => {
                let _ = self.store().add_start_request(id, taken);
                self.emit(HubEvent::Sessions);
                return Err(failed);
            }
        };
        self.spec_posted(&from, &pending, &view);
        // Linked: what follows touches no build state.
        drop(_flying);
        drop(_build);
        self.emit(HubEvent::Sessions);
        let edited = prompt.is_some_and(|p| !p.trim().is_empty()) || trimmed(name).is_some();
        self.record_decision(super::holds::approval_decision(
            super::holds::start_hold(&from, &taken),
            if edited {
                "approved (edited)"
            } else {
                "approved"
            },
        ));
        self.tell_starter(
            &from,
            &format!(
                "From the flywheel hub: the operator started {} (id {}) from your start request \
                 {start}. It shows in list_sessions; message it with message_session, check on it \
                 with session_status.",
                view.record.name, view.record.id
            ),
        );
        Ok(view)
    }

    /// The operator declines session `id`'s pending start `start`; the
    /// asking agent is told.
    pub fn decline_start(&self, id: &str, start: &str) -> Result<(), HubError> {
        // A build's or a draft review's start holds the build lock while it
        // is declined, as while it is approved: the periodic tick never
        // reads a request taken and its review not yet ended.
        let _build = self.spec_build_guard(start);
        let removed = self.store().remove_start_request(id, start)?;
        self.emit(HubEvent::Sessions);
        // A build's start the operator declined stops its task.
        self.spec_start_declined(&removed);
        drop(_build);
        // Read, then let go of the store: telling it takes it again.
        let from = self.store().session(id).cloned();
        if let Ok(from) = from {
            self.record_decision(super::holds::approval_decision(
                super::holds::start_hold(&from, &removed),
                "declined",
            ));
            let named = removed
                .name
                .as_deref()
                .map_or_else(String::new, |n| format!(" ({n})"));
            self.tell_starter(
                &from,
                &format!(
                    "From the flywheel hub: the operator declined your start request {start}{named}; \
                     that session was not started."
                ),
            );
        }
        Ok(())
    }

    /// Type `text` into the agent that asked for a start, now or once its
    /// turn is done. A starter that no longer runs is not told.
    pub(super) fn tell_starter(&self, from: &SessionRecord, text: &str) {
        if !running_agent(from) {
            return;
        }
        if let Err(e) = self.send_or_queue(&from.id, text) {
            eprintln!("fw hub: could not tell {} about its start: {e}", from.name);
        }
    }

    /// What the sessions under `id` (its children, theirs, and so on;
    /// ended ones still on the hub too) cost, and how many there are.
    pub(crate) fn cost_under(&self, id: &str) -> (f64, usize) {
        let sessions = self.store().sessions().to_vec();
        let mut under = Vec::new();
        let mut frontier = vec![id.to_owned()];
        while let Some(parent) = frontier.pop() {
            for s in &sessions {
                if s.id != id
                    && !under.contains(&s.id)
                    && super::endings::effective_parent(s, &sessions).as_deref()
                        == Some(parent.as_str())
                {
                    under.push(s.id.clone());
                    frontier.push(s.id.clone());
                }
            }
        }
        let cost = under
            .iter()
            .filter_map(|sid| self.telemetry().snapshot(sid))
            .filter_map(|snap| snap.usage.and_then(|u| u.cost_usd))
            .sum();
        (cost, under.len())
    }

    /// Session `to` (name or id) as agent session `asker` sees it: its
    /// state, plan, open ask, last note, who started it, runtime, and cost.
    /// The watches `session` has armed, in one line: what wakes it, and
    /// so whether a long job it started is watched.
    fn watches_line(&self, session: &str, now: i64) -> String {
        let armed: Vec<String> = self
            .store()
            .watches()
            .iter()
            .filter(|w| w.owner == session)
            .map(|w| match (&w.check, &w.time) {
                (Some(check), time) => {
                    let last = check.last.as_ref().map_or_else(String::new, |run| {
                        format!(
                            ", last {} {} ago",
                            run.status(),
                            span(now - run.at.timestamp_millis())
                        )
                    });
                    let command: String = check.command.chars().take(80).collect();
                    format!(
                        "{} check `{command}` {}{last}",
                        w.short(),
                        time.as_ref().map_or_else(String::new, |t| t.words())
                    )
                }
                (None, Some(time)) => format!("{} {}", w.short(), time.words()),
                (None, None) => format!("{} on `{}`", w.short(), w.filter),
            })
            .collect();
        if armed.is_empty() {
            "watches: none armed (nothing wakes it but a message or the operator)".to_owned()
        } else {
            format!("watches: {}", armed.join("; "))
        }
    }

    pub fn agent_session_status(&self, asker: &str, to: &str) -> Result<String, HubError> {
        let (target, starter) = {
            let store = self.store();
            store.session(asker)?;
            let target = crate::script::find_by(
                store.sessions(),
                |s| (s.id.as_str(), s.name.as_str()),
                to,
                "session",
            )
            .map_err(StateError::Invalid)?
            .cloned()
            .ok_or_else(|| {
                StateError::Invalid(format!(
                    "no session matches {:?} (list_sessions names them)",
                    to.trim()
                ))
            })?;
            let named = |id: &str| {
                store.session(id).map_or_else(
                    |_| format!("a removed session (id {id})"),
                    |s| {
                        if s.id == asker {
                            format!("you ({}, id {})", s.name, s.id)
                        } else {
                            format!("{} (id {})", s.name, s.id)
                        }
                    },
                )
            };
            let parent = super::endings::effective_parent(&target, store.sessions());
            let starter = super::links::lineage_words(
                target.opened_by.as_deref().map(named),
                parent.as_deref().map(named),
            );
            (target, starter)
        };
        let snap = self.telemetry().snapshot(&target.id);
        let mut lines = vec![format!(
            "{} (id {}) [{}] in {}{}",
            target.name,
            target.id,
            target.kind.as_str(),
            target.cwd.display(),
            target
                .worktree
                .as_ref()
                .map_or_else(String::new, |w| format!(", branch {}", w.branch))
        )];
        let now = crate::telemetry::now_ms();
        let state = if target.state != SessionState::Running {
            "exited".to_owned()
        } else {
            match &snap {
                None => "idle (no turn yet)".to_owned(),
                Some(s) => {
                    let mut state = format!("{} for {}", s.status, span(now - s.since));
                    if let Some(tool) = &s.blocked_tool {
                        state.push_str(&format!(", waiting on the operator to allow {tool}"));
                    }
                    state
                }
            }
        };
        lines.push(format!("state: {state}"));
        if let Some(stale) = target.stale.as_ref().filter(|_| target.state.is_running()) {
            lines.push(format!(
                "{} (its process predates the hub upgrade from flywheel {})",
                super::stale_note(stale),
                stale.from
            ));
        }
        // What the agent reports it runs, else what it was launched with.
        let reported = snap.as_ref().and_then(|s| s.model.clone());
        let launched = target.launch.as_ref().and_then(|l| l.model.clone());
        lines.push(format!(
            "model: {}",
            match (reported, launched) {
                (Some(model), _) => model,
                (None, Some(model)) => format!("{model} (as launched; not reported yet)"),
                (None, None) => "its CLI's default (not reported yet)".to_owned(),
            }
        ));
        lines.push(starter.unwrap_or_else(|| "started by the operator".to_owned()));
        // Where its work stands and what it has not read yet: what a lead
        // rules on (a worker mid-rebase, or still to read the last ruling).
        if let Ok((true, tip)) = crate::git::git_answer(
            &target.cwd,
            &["log", "-1", "--format=%h (%cr) %s", "--no-show-signature"],
        ) && !tip.is_empty()
        {
            let branch = match crate::git::git_answer(
                &target.cwd,
                &["symbolic-ref", "-q", "--short", "HEAD"],
            ) {
                Ok((true, branch)) if !branch.is_empty() => branch,
                _ => "detached HEAD".to_owned(),
            };
            let tip: String = tip.chars().take(160).collect();
            lines.push(format!("tip: {branch} at {tip}"));
        }
        let waiting: Vec<(Option<String>, i64)> = self
            .store()
            .queue(&target.id)
            .map(|q| {
                q.waiting()
                    .map(|i| (i.from.clone(), i.added_at.timestamp_millis()))
                    .collect()
            })
            .unwrap_or_default();
        let unread: Vec<(String, i64)> = waiting
            .into_iter()
            .map(|(from, at)| {
                let from =
                    from.map_or_else(|| "the operator".to_owned(), |id| self.session_name(&id));
                (from, at)
            })
            .collect();
        if let Some(oldest) = unread.iter().map(|(_, at)| *at).min() {
            let mut from: Vec<&str> = unread.iter().map(|(f, _)| f.as_str()).collect();
            from.sort_unstable();
            from.dedup();
            lines.push(format!(
                "unread: {} queued message{} (oldest {} ago; from {}), read when its turn ends",
                unread.len(),
                if unread.len() == 1 { "" } else { "s" },
                span(now - oldest),
                from.join(", ")
            ));
        }
        lines.push(self.watches_line(&target.id, now));
        lines.push(format!(
            "runtime: {}",
            // An ended session ran until it ended.
            span(
                match &target.state {
                    SessionState::Exited { at, .. } => at.timestamp_millis(),
                    _ => now,
                } - target.created_at.timestamp_millis()
            )
        ));
        if let Some(cost) = snap
            .as_ref()
            .and_then(|s| s.usage.as_ref())
            .and_then(|u| u.cost_usd)
        {
            let (under, count) = self.cost_under(&target.id);
            if count > 0 {
                lines.push(format!(
                    "cost: ${cost:.2}; ${:.2} with the {} under it",
                    cost + under,
                    super::endings::plural(count, "session")
                ));
            } else {
                lines.push(format!("cost: ${cost:.2}"));
            }
        }
        if target.runs_agent() {
            let windows = self.account_quota(target.kind, target.account.as_deref());
            if !windows.is_empty() {
                lines.push(format!(
                    "quota ({}): {}",
                    target.account.as_deref().unwrap_or("default login"),
                    windows
                        .iter()
                        .map(|w| format!("{} {:.0}%", w.window, w.used_pct))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if !target.rulings.is_empty() {
            lines.push(format!(
                "operator rulings it holds: {}",
                target.rulings.len()
            ));
            lines.extend(crate::rulings::lines(&target.rulings));
        }
        if let Some(s) = &snap {
            if let Some(plan) = &s.plan {
                let mut line = format!("plan: {} of {} done", plan.done, plan.total);
                if let Some(current) = &plan.current {
                    line.push_str(&format!("; now: {current}"));
                }
                lines.push(line);
            }
            if let Some(title) = &s.turn_title {
                lines.push(format!("turn: {title}"));
            }
            if let Some(ask) = &s.ask {
                let kind = match ask.kind {
                    crate::telemetry::event::AskKind::Answer => "a reply",
                    crate::telemetry::event::AskKind::Decide => "a decision",
                    crate::telemetry::event::AskKind::Run => "a command run",
                    crate::telemetry::event::AskKind::Handoff => "a handoff",
                };
                lines.push(format!("asks the operator for {kind}: {}", ask.text));
            }
            if let Some(error) = &s.last_error {
                lines.push(format!("last error: {error}"));
            }
        }
        if let Some(state) = &target.work_state {
            lines.push(format!(
                "saved state: {} chars, saved {} by {}",
                state.text.chars().count(),
                crate::workstate::ago(state.at, chrono::Utc::now()),
                state.by
            ));
        }
        if let Some(plan) = self
            .telemetry()
            .detail(None, &target.id)
            .and_then(|d| d.plans.into_iter().find(|p| p.owner.is_none()))
        {
            if let Some(note) = &plan.note {
                lines.push(format!("last note: {note}"));
            }
            for item in &plan.items {
                lines.push(format!("  {} {}", plan_mark(item.status), item.title));
            }
        }
        Ok(lines.join("\n"))
    }
}

/// A start on another machine, checked on this hub: the session request
/// to send there (`POST /api/sessions`), and its name.
#[derive(Debug)]
pub struct RemoteStart {
    pub name: String,
    pub body: serde_json::Value,
    /// Its slot against the lead's limits while the start is in flight.
    pub reservation: RemoteReservation,
}

/// A start on another machine in flight, counted against its lead's
/// limits until dropped.
#[derive(Debug)]
pub struct RemoteReservation {
    pending: Arc<Mutex<HashMap<String, usize>>>,
    caller: String,
}

impl RemoteReservation {
    fn take(pending: &Arc<Mutex<HashMap<String, usize>>>, caller: &str) -> Self {
        *pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(caller.to_owned())
            .or_default() += 1;
        Self {
            pending: Arc::clone(pending),
            caller: caller.to_owned(),
        }
    }
}

impl Drop for RemoteReservation {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = pending.get_mut(&self.caller) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                pending.remove(&self.caller);
            }
        }
    }
}

impl Hub {
    /// Agent session `caller`'s `start_session` on another machine,
    /// checked here as a local start is (policy `allowed` only: the
    /// operator approves starts here, not there; quota; limits, its
    /// running children on other machines counted from this hub's
    /// telemetry). It runs in a new worktree there, cut from the caller's
    /// branch as pushed to `origin` (refused when the push is behind).
    pub fn remote_start_request(
        &self,
        caller: &str,
        start: &AgentStart,
    ) -> Result<RemoteStart, HubError> {
        let from = self.store().session(caller)?.clone();
        if !from.runs_agent() {
            return Err(refused(format!(
                "{} is not an agent session: only an agent starts sessions",
                from.name
            )));
        }
        match self.start_policy(&from) {
            StartPolicy::Allowed => {}
            StartPolicy::Off => {
                return Err(refused(format!(
                    "starting sessions is off for {}; ask the operator to start it",
                    from.name
                )));
            }
            StartPolicy::Ask => {
                return Err(refused(
                    "a start on another machine needs start-sessions allowed (the operator \
                     approves starts here, and this one would not wait): start it on this \
                     machine, or ask the operator",
                ));
            }
        }
        if start.account.is_some() || start.top_level {
            return Err(refused(
                "account and top_level are for a start on this machine (drop machine)",
            ));
        }
        self.quota_gate(from.kind, from.account.as_deref())?;
        self.check_start_limits(caller)?;
        let name = trimmed(Some(&start.name))
            .ok_or_else(|| refused("give the new session a short name"))?;
        let name = validate_name(&name)?;
        let prompt = agent::validate_prompt(Some(&start.prompt))
            .map_err(StateError::Invalid)?
            .ok_or_else(|| refused("give the new session's whole first prompt"))?;
        let folder = start.folder.clone().unwrap_or_else(|| from.cwd.clone());
        let origin = crate::git::origin_url(&folder).ok_or_else(|| {
            refused(format!(
                "{} has no origin remote: another machine reaches the repo through origin",
                folder.display()
            ))
        })?;
        let branch = match start
            .worktree
            .as_ref()
            .and_then(|w| trimmed(w.base.as_deref()))
        {
            Some(base) => base,
            None => {
                crate::git::git_answer(&folder, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .ok()
                    .and_then(|(ok, b)| ok.then_some(b))
                    .filter(|b| !b.is_empty())
                    .ok_or_else(|| {
                        refused(format!(
                            "{} is on no branch: give worktree.base, a branch pushed to origin",
                            folder.display()
                        ))
                    })?
            }
        };
        let local = crate::git::commit_id(&folder, &branch).map_err(refused)?;
        let pushed = crate::git::git_answer(
            &folder,
            &["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
        .ok()
        .and_then(|(ok, out)| ok.then_some(out))
        .and_then(|out| out.split_whitespace().next().map(str::to_owned));
        if pushed.as_deref() != Some(local.as_str()) {
            return Err(refused(format!(
                "{branch} at {} is not what origin has ({}): push it first (git push origin \
                 {branch}); the other machine cuts from origin",
                &local[..local.len().min(12)],
                pushed
                    .as_deref()
                    .map_or("no such branch", |p| &p[..p.len().min(12)])
            )));
        }
        let task = start
            .worktree
            .as_ref()
            .and_then(|w| trimmed(Some(&w.task)))
            .unwrap_or_else(|| name.clone());
        let mut launch: AgentLaunch = from.launch.clone().unwrap_or_default();
        if let Some(model) = trimmed(start.model.as_deref()) {
            launch.model = Some(model);
        }
        let mut body = serde_json::json!({
            "origin": origin,
            "kind": from.kind.as_str(),
            "name": name,
            "prompt": started_prompt(
                &from,
                &format!(
                    "You run on another machine than {lead}: push your branch to origin before \
                     your report, so {lead} can merge it; message {lead} by its id.\n\n{prompt}",
                    lead = from.name
                ),
                false,
            ),
            "worktree": { "task": task, "base": format!("origin/{branch}") },
            "parent": { "hub_id": self.telemetry().host(), "session": from.id },
        });
        if let (Some(obj), Ok(serde_json::Value::Object(extra))) =
            (body.as_object_mut(), serde_json::to_value(&launch))
        {
            for (k, v) in extra {
                obj.entry(k).or_insert(v);
            }
        }
        // Checked again with the slot taken, under the gate local starts
        // hold: the slot stays taken until the other machine answers.
        let reservation = {
            let _gate = self
                .start_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.check_start_limits(caller)?;
            RemoteReservation::take(&self.remote_pending, caller)
        };
        Ok(RemoteStart {
            name,
            body,
            reservation,
        })
    }

    /// Record `caller`'s start that `hub_id` answered with `child` (its
    /// id there), count it, and arm its children watch (the child's report
    /// reaches it through this hub's telemetry, forwarded by that machine).
    pub fn remote_started(&self, start: RemoteStart, hub_id: &str, child: &str) {
        let caller = start.reservation.caller.clone();
        let record = crate::state::RemoteChild {
            hub_id: hub_id.to_owned(),
            session: child.to_owned(),
            name: start.name.clone(),
            ended: false,
        };
        // The caller may be gone meanwhile: nothing left to count on.
        let _ = self.store().update_session(&caller, |s| {
            s.starts_made = s.starts_made.saturating_add(1);
            s.remote_children.push(record);
        });
        self.ensure_children_watch(&caller);
    }

    /// Count `caller`'s start whose answer never came: it may run there.
    pub fn remote_start_unknown(&self, start: RemoteStart) {
        let _ = self.store().count_start(&start.reservation.caller);
    }

    /// Mark `caller`'s child `child` on another machine ended.
    pub fn remote_child_ended(&self, caller: &str, child: &str) {
        let _ = self.store().update_session(caller, |s| {
            for c in s.remote_children.iter_mut().filter(|c| c.session == child) {
                c.ended = true;
            }
        });
    }

    /// `caller`'s child on another machine named `to` (its id there, or
    /// its name), among the ones it started and has not ended.
    pub fn remote_child(&self, caller: &str, to: &str) -> Option<crate::state::RemoteChild> {
        let to = to.trim();
        let record = self.store().session(caller).ok()?.clone();
        let ended = self.remote_ended(&record);
        record.remote_children.into_iter().find(|c| {
            !c.ended
                && !ended.contains(&(c.hub_id.clone(), c.session.clone()))
                && (c.session == to || c.name == to)
        })
    }

    /// What this hub's telemetry has of `caller`'s child `child` on
    /// another machine (each machine forwards its events here).
    pub fn remote_snapshot(
        &self,
        caller: &str,
        child: &crate::state::RemoteChild,
    ) -> Option<crate::telemetry::Snapshot> {
        self.remote_telemetry(caller)
            .into_iter()
            .find(|s| s.host == child.hub_id && s.session == child.session)
    }

    /// Starts `caller` has in flight on other machines.
    fn remote_in_flight(&self, caller: &str) -> usize {
        self.remote_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(caller)
            .copied()
            .unwrap_or(0)
    }

    /// `record`'s children on other machines that still count as running:
    /// every one it started there, until it ends it or the telemetry
    /// forwarded here says it ended.
    pub(super) fn remote_running(&self, record: &SessionRecord) -> usize {
        if record.remote_children.iter().all(|c| c.ended) {
            return 0;
        }
        let ended = self.remote_ended(record);
        record
            .remote_children
            .iter()
            .filter(|c| !c.ended && !ended.contains(&(c.hub_id.clone(), c.session.clone())))
            .count()
    }

    /// `(hub, session)` of `record`'s children elsewhere that ended, as
    /// the telemetry forwarded here has them.
    fn remote_ended(&self, record: &SessionRecord) -> HashSet<(String, String)> {
        if record.remote_children.is_empty() {
            return HashSet::new();
        }
        self.remote_telemetry(&record.id)
            .into_iter()
            .filter(|s| s.status == "ended")
            .map(|s| (s.host, s.session))
            .collect()
    }

    /// The telemetry here of sessions labelled as `caller`'s children on
    /// other hubs. Only what `caller` recorded starting is acted on.
    fn remote_telemetry(&self, caller: &str) -> Vec<crate::telemetry::Snapshot> {
        let own = self.telemetry().host().to_owned();
        let query = crate::telemetry::FleetQuery {
            limit: 500,
            labels: vec![crate::labels::Term {
                key: crate::labels::PARENT.to_owned(),
                values: vec![caller.to_owned()],
            }],
            ..Default::default()
        };
        self.telemetry()
            .fleet(&query)
            .map(|page| {
                page.sessions
                    .into_iter()
                    .filter(|s| s.host != own)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// `prompt` under the lines that say who started the session and where
/// its results go.
fn started_prompt(caller: &SessionRecord, prompt: &str, top_level: bool) -> String {
    let from = crate::agent_handoff::header(
        &crate::agent_handoff::Provenance {
            session_id: caller.id.clone(),
            session: caller.name.clone(),
            kind: caller.kind,
            branch: caller.worktree.as_ref().map(|w| w.branch.clone()),
            machine: None,
        },
        caller.cwd.file_name().and_then(|n| n.to_str()),
        "this session was started by that agent session",
    );
    if top_level {
        return format!(
            "{from}\n\n{name} (id {id}) started you as a top-level session: you answer to the \
             operator, not to {name}. Your closing message goes to the operator's board.\n\n\
             {prompt}",
            name = caller.name,
            id = caller.id,
        );
    }
    format!(
        "{from}\n\nYou were started by {name} (id {id}). Your report is your closing \
         message: when you finish, or stop on something only {name} or the operator can \
         settle, end your turn with it (at most ~1500 characters; outcome first, then \
         branch and commit, then what {name} must do). The hub delivers it to {name} in \
         full, so do not also send it with mcp__flywheel__message_session; send that only \
         for something {name} needs while you keep working. Ask the operator only what \
         {name} cannot answer.\n\n{prompt}",
        name = caller.name,
        id = caller.id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::SessionKind;

    fn record(id: &str, opened_by: Option<&str>, running: bool) -> SessionRecord {
        SessionRecord {
            id: id.to_owned(),
            workspace_id: "w".to_owned(),
            name: format!("s-{id}"),
            kind: SessionKind::Claude,
            cwd: PathBuf::from("/r"),
            command: vec!["claude".to_owned()],
            agent_session_id: None,
            created_at: Utc::now(),
            state: if running {
                SessionState::Running
            } else {
                SessionState::stopped(Utc::now(), true)
            },
            fallback_command: None,
            worktree: None,
            companion_of: None,
            launch: None,
            reviewer: None,
            review_of: None,
            reviewing: None,
            account: None,
            continues: None,
            opened_by: opened_by.map(str::to_owned),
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
            no_build_budget: false,
            labels: Default::default(),
        }
    }

    fn limits() -> AgentStarts {
        AgentStarts {
            policy: StartPolicy::Allowed,
            max_running: 2,
            max_total: 3,
            max_depth: 2,
            max_hub: 4,
            close_idle_after: None,
        }
    }

    fn says(why: Option<String>, limit: &str) {
        let why = why.unwrap_or_else(|| panic!("expected {limit} to refuse"));
        assert!(why.contains(limit), "{why}");
    }

    #[test]
    fn each_limit_refuses_by_name() {
        let lead = record("lead", None, true);
        // Two running children: max_running.
        let sessions = vec![
            lead.clone(),
            record("a", Some("lead"), true),
            record("b", Some("lead"), true),
        ];
        says(
            over_limit(&lead, &sessions, &limits(), 0, 0),
            "agent_starts.max_running",
        );
        // An exited child does not count against running.
        let sessions = vec![
            lead.clone(),
            record("a", Some("lead"), true),
            record("b", Some("lead"), false),
        ];
        assert_eq!(over_limit(&lead, &sessions, &limits(), 0, 0), None);
        // Children on other machines, and starts there in flight, count.
        says(
            over_limit(&lead, &sessions, &limits(), 1, 0),
            "agent_starts.max_running",
        );
        says(
            over_limit(&lead, &sessions, &limits(), 0, 1),
            "agent_starts.max_running",
        );
        // A child of a lead on another hub starts nothing.
        let mut remote = record("remote", None, true);
        remote
            .labels
            .insert(crate::labels::PARENT_HUB.to_owned(), "a".repeat(32));
        says(
            over_limit(&remote, &[remote.clone()], &limits(), 0, 0),
            "started from another machine",
        );
        // The total counts starts made, whatever became of them.
        let mut spent = lead.clone();
        spent.starts_made = 3;
        says(
            over_limit(&spent, &[spent.clone()], &limits(), 0, 0),
            "agent_starts.max_total",
        );
        // lead <- mid <- low: a start by low would be 3 deep.
        let mid = record("mid", Some("lead"), true);
        let low = record("low", Some("mid"), true);
        let chain = vec![lead.clone(), mid.clone(), low.clone()];
        assert_eq!(depth_of(&low, &chain), 2);
        assert_eq!(over_limit(&mid, &chain, &limits(), 0, 0), None);
        says(
            over_limit(&low, &chain, &limits(), 0, 0),
            "agent_starts.max_depth",
        );
        // Four agent-started sessions run on the hub.
        let other = record("other", None, true);
        let busy = vec![
            other.clone(),
            record("x1", Some("p"), true),
            record("x2", Some("p"), true),
            record("x3", Some("q"), true),
            record("x4", Some("q"), true),
        ];
        says(
            over_limit(&other, &busy, &limits(), 0, 0),
            "agent_starts.max_hub",
        );
    }

    #[test]
    fn a_cycle_in_the_chain_ends_the_walk() {
        let a = record("a", Some("b"), true);
        let b = record("b", Some("a"), true);
        assert_eq!(depth_of(&a, &[a.clone(), b]), 1);
    }

    #[test]
    fn the_started_prompt_names_its_starter() {
        let lead = record("lead1", None, true);
        let prompt = started_prompt(&lead, "Goal: fix it", false);
        assert!(prompt.starts_with("From s-lead1 in r: "), "{prompt}");
        assert!(prompt.contains("started by s-lead1 (id lead1)"), "{prompt}");
        assert!(prompt.contains("closing message"), "{prompt}");
        assert!(prompt.ends_with("Goal: fix it"), "{prompt}");
    }

    #[test]
    fn spans_read_short() {
        assert_eq!(span(40_000), "40s");
        assert_eq!(span(12 * 60_000), "12m");
        assert_eq!(span(3 * 3_600_000 + 12 * 60_000), "3h 12m");
    }
}
