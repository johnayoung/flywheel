use super::{
    Hub, HubError, KILL_GRACE, RemoveOptions, RemoveOutcome, WorktreeInfo, WorktreePlanView,
};
use crate::agent::codex::commit_access;
use crate::agent::{AgentLaunch, SessionKind};
use crate::git;
use crate::state::{SessionRecord, SessionState, StateError};
use std::path::Path;
use std::time::Duration;

fn why_not_over(record: &SessionRecord) -> Option<&'static str> {
    if matches!(record.state, SessionState::Running) {
        Some("runs")
    } else if record.ending.is_some() {
        Some("is still ending")
    } else if !record.handoffs.is_empty() {
        Some("left a handoff that waits on you")
    } else if !record.start_requests.is_empty() || !record.end_requests.is_empty() {
        Some("left a request that waits on you")
    } else {
        None
    }
}

fn not_over(record: &SessionRecord, why: &str) -> HubError {
    StateError::Conflict(format!("kept: {} {why}", record.name)).into()
}

impl Hub {
    pub fn remove_ended_session(&self, id: &str) -> Result<RemoveOutcome, HubError> {
        let (record, mut going, _) = self.worktree_neighbours(id)?;
        going.push(record);
        for one in &going {
            if let Some(why) = why_not_over(one) {
                return Err(not_over(one, why));
            }
            if self.ask_left_open(one) {
                return Err(not_over(one, "left a question that waits on you"));
            }
        }
        let mut removed = Vec::new();
        for one in going {
            match self.remove_session_if(&one.id, |now| why_not_over(now).is_none()) {
                Ok(true) => removed.push(one.id),
                Ok(false) => return Err(not_over(&one, "changed just now")),
                Err(HubError::State(StateError::NotFound(_))) if one.id != id => {}
                Err(e) => return Err(e),
            }
        }
        Ok(RemoveOutcome {
            removed,
            worktree: None,
        })
    }

    pub fn worktree_info(&self, id: &str) -> Result<WorktreeInfo, HubError> {
        let (record, companions, blocking) = self.worktree_neighbours(id)?;
        let worktree = record.worktree.clone().ok_or_else(|| {
            StateError::Invalid(format!(
                "session {:?} does not run in a worktree",
                record.name
            ))
        })?;
        let check = git::removal_check(&worktree).map_err(HubError::Internal)?;
        Ok(WorktreeInfo {
            refusal: check.refusal(),
            worktree,
            check,
            companions: companions.into_iter().map(|s| s.name).collect(),
            blocking: blocking.into_iter().map(|s| s.name).collect(),
        })
    }

    #[allow(clippy::type_complexity)]
    fn worktree_neighbours(
        &self,
        id: &str,
    ) -> Result<(SessionRecord, Vec<SessionRecord>, Vec<SessionRecord>), HubError> {
        let store = self.store();
        let record = store.session(id)?.clone();
        let companions: Vec<SessionRecord> = store
            .sessions()
            .iter()
            .filter(|s| s.companion_of.as_deref() == Some(id) || s.review_of.as_deref() == Some(id))
            .cloned()
            .collect();
        let blocking = match &record.worktree {
            Some(worktree) => store
                .sessions()
                .iter()
                .filter(|s| {
                    s.id != id
                        && s.companion_of.as_deref() != Some(id)
                        && s.review_of.as_deref() != Some(id)
                        && (s.cwd.starts_with(&worktree.path)
                            || s.worktree.as_ref().is_some_and(|w| w.path == worktree.path))
                })
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        Ok((record, companions, blocking))
    }

    pub fn remove_session_with(
        &self,
        id: &str,
        options: RemoveOptions,
    ) -> Result<RemoveOutcome, HubError> {
        let (record, companions, _) = self.worktree_neighbours(id)?;
        if !options.remove_worktree {
            let mut removed: Vec<String> = vec![id.to_owned()];
            removed.extend(companions.into_iter().map(|s| s.id));
            for sid in &removed {
                match self.remove_session(sid) {
                    Ok(()) => {}
                    Err(HubError::State(StateError::NotFound(_))) if sid != id => {}
                    Err(e) => return Err(e),
                }
            }
            return Ok(RemoveOutcome {
                removed,
                worktree: None,
            });
        }
        if let Some(agent) = &record.companion_of {
            let agent = self
                .store()
                .session(agent)
                .map(|a| a.name.clone())
                .unwrap_or_else(|_| agent.clone());
            return Err(StateError::Invalid(format!(
                "{:?} is {agent:?}'s companion shell; the worktree is {agent:?}'s: close {agent:?} to remove it",
                record.name
            ))
            .into());
        }
        if let Some(author) = &record.review_of
            && record.worktree.is_some()
        {
            let author = self
                .store()
                .session(author)
                .map(|a| a.name.clone())
                .unwrap_or_else(|_| author.clone());
            return Err(StateError::Invalid(format!(
                "{:?} reviews {author:?}'s work; the worktree is {author:?}'s: close {author:?} to remove it",
                record.name
            ))
            .into());
        }
        let info = self.worktree_info(id)?;
        if let Some(other) = info.blocking.first() {
            return Err(StateError::Conflict(format!(
                "session {other:?} also uses worktree {}; close it first",
                info.worktree.path.display()
            ))
            .into());
        }
        if !options.force
            && let Some(why) = &info.refusal
        {
            return Err(StateError::Conflict(why.clone()).into());
        }
        let (_, companions, _) = self.worktree_neighbours(id)?;
        let mut removed: Vec<String> = companions.into_iter().map(|s| s.id).collect();
        removed.push(id.to_owned());
        for sid in &removed {
            if let Some(session) = self.live_session(sid)
                && session.exit_info().is_none()
            {
                session.kill(KILL_GRACE);
                session.wait_exit(KILL_GRACE + Duration::from_secs(1));
            }
        }
        for sid in &removed {
            match self.remove_session(sid) {
                Ok(()) | Err(HubError::State(StateError::NotFound(_))) => {}
                Err(e) => return Err(e),
            }
        }
        let worktree =
            git::remove(&info.worktree, options.force, self.state_dir()).map_err(|e| {
                StateError::Conflict(format!(
                    "the session is closed, but its worktree was kept: {e}"
                ))
            })?;
        removed.rotate_right(1);
        Ok(RemoveOutcome {
            removed,
            worktree: Some(worktree),
        })
    }

    pub(super) fn branch_prefix(
        &self,
        kind: SessionKind,
        launch: &AgentLaunch,
        repo: &Path,
    ) -> String {
        let tunables = self.tunables();
        let launch = tunables.agent_defaults.fill(kind, launch);
        let prefix = tunables.worktree_branch_prefix.clone();
        let folder = commit_access::BRANCH_FOLDER;
        if kind == SessionKind::Codex
            && commit_access::may_commit(&launch)
            && !prefix.contains('/')
            && !git::branch_exists(repo, folder)
        {
            format!("{folder}/{prefix}")
        } else {
            prefix
        }
    }

    pub fn worktree_plan(
        &self,
        folder: &Path,
        kind: Option<SessionKind>,
        task: Option<&str>,
        base: Option<&str>,
    ) -> WorktreePlanView {
        let mut view = WorktreePlanView {
            dir: None,
            default_base: None,
            branches: Vec::new(),
            plan: None,
            error: None,
        };
        if !crate::state::is_git_root(folder) {
            view.error = Some(git::not_a_repo_root(folder));
            return view;
        }
        match git::worktrees_dir(folder) {
            Ok(dir) => view.dir = Some(dir),
            Err(e) => {
                view.error = Some(e);
                return view;
            }
        }
        view.branches = git::branches(folder);
        view.default_base = git::status(folder, None).ok().and_then(|s| s.branch);
        if let Some(task) = task.filter(|t| !t.trim().is_empty()) {
            let kind = kind.unwrap_or(SessionKind::Shell);
            let prefix = self.branch_prefix(kind, &AgentLaunch::default(), folder);
            match git::plan(folder, task, &prefix, base) {
                Ok(plan) => view.plan = Some(plan),
                Err(e) => view.error = Some(e),
            }
        }
        view
    }
}
