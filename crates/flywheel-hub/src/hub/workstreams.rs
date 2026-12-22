use super::Hub;
use crate::state::SessionState;
use crate::status::State;
use crate::workstreams::{self, Member, Workstream};
use std::path::Path;

impl Hub {
    pub fn workstreams(&self) -> Vec<Workstream> {
        let members = self
            .sessions(None)
            .into_iter()
            .filter(|v| v.record.runs_agent())
            .map(|view| {
                let record = &view.record;
                if matches!(record.state, SessionState::Running) {
                    self.git.nudge(super::badge_key(record));
                }
                let snap = self.telemetry().snapshot(&record.id);
                let state = match (&record.state, view.agent.as_ref().map(|a| a.state)) {
                    (SessionState::Exited { .. }, _) => "ended",
                    (_, Some(State::Compacting | State::Working | State::Background)) => "working",
                    (_, Some(State::Unknown) | None) => "idle",
                    (_, Some(other)) => other.as_str(),
                };
                let doing = snap.as_ref().and_then(|s| {
                    s.plan
                        .as_ref()
                        .and_then(|p| p.current.clone())
                        .or_else(|| s.turn_title.clone())
                });
                let (ahead, dirty) = view
                    .git
                    .as_ref()
                    .map_or((0, 0), |g| (g.ahead, g.dirty + g.untracked));
                let worktree = record.worktree.as_ref();
                let reviewed = worktree
                    .filter(|_| ahead > 0)
                    .and_then(|w| self.reviewed_ahead(&w.path, &w.base, &w.branch));
                Member {
                    id: record.id.clone(),
                    name: record.name.clone(),
                    parent: view.parent.clone(),
                    state: state.to_owned(),
                    doing,
                    branch: worktree.map(|w| w.branch.clone()),
                    ahead: if worktree.is_some() { ahead } else { 0 },
                    dirty,
                    reviewed,
                    cost_usd: snap
                        .as_ref()
                        .and_then(|s| s.usage.as_ref())
                        .and_then(|u| u.cost_usd),
                    cost_estimated: snap
                        .as_ref()
                        .and_then(|s| s.usage.as_ref())
                        .is_some_and(|u| u.cost_estimated),
                    last: snap
                        .as_ref()
                        .map_or_else(|| record.created_at.timestamp_millis(), |s| s.last_ts),
                }
            })
            .collect();
        workstreams::build(members)
    }

    fn reviewed_ahead(&self, dir: &Path, base: &str, head: &str) -> Option<u32> {
        let common = crate::git::common_dir(dir).ok()?;
        let base = crate::git::commit_id(dir, base).ok()?;
        let head = crate::git::commit_id(dir, head).ok()?;
        let commits =
            crate::git::range_commits(dir, &base, &head, crate::reviews::MAX_COMMITS).ok()?;
        let none = |_: &[String]| std::collections::HashMap::new();
        self.review_store()
            .coverage(&common, &base, &head, &commits, &none)
            .ok()
            .map(|c| c.covered)
    }
}
