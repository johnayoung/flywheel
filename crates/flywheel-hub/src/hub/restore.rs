use super::{Hub, HubError, HubEvent, RestoreOutcome, SessionView, badge_key, forget};
use crate::agent::SessionKind;
use crate::restore::RestoreHow;
use crate::state::{SessionRecord, SessionState, StateError};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

impl Hub {
    pub fn restart_session(
        self: &Arc<Self>,
        id: &str,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<SessionView, HubError> {
        self.restart_in_place(id, cols, rows, false)
    }

    pub(super) fn restart_in_place(
        self: &Arc<Self>,
        id: &str,
        cols: Option<u16>,
        rows: Option<u16>,
        resume: bool,
    ) -> Result<SessionView, HubError> {
        let _sweep = crate::sweep::hold_artifacts(id);
        let mut store = self.store();
        let record = store.session(id)?.clone();
        if record.state.is_running() {
            return Err(StateError::Conflict(format!(
                "session {:?} is still running",
                record.name
            ))
            .into());
        }
        let workspace = store.workspace(&record.workspace_id)?;
        if !workspace.has_folder(record.folder()) {
            return Err(StateError::Invalid(format!(
                "folder {} is no longer part of workspace {}",
                record.folder().display(),
                workspace.name
            ))
            .into());
        }
        let mut record = record;
        record.fallback_command = None;
        if record.kind == SessionKind::Claude && record.agent_session_id.is_none() {
            let conversation = uuid::Uuid::new_v4().hyphenated().to_string();
            store.set_agent_session_id(id, &conversation)?;
            record.agent_session_id = Some(conversation);
        }
        let top_level = super::endings::is_top_level(&record, store.sessions());
        let session = self.spawn_pty(&record, cols, rows, resume, None, top_level)?;
        let record = match store.mark_running(id) {
            Ok(record) => record,
            Err(e) => {
                drop(store);
                session.kill(Duration::ZERO);
                session.release();
                return Err(e.into());
            }
        };
        if store
            .queue(id)
            .is_some_and(|q| q.stalled.is_some() || q.last_delivered_at.is_some())
        {
            match store.update_queue(id, crate::queue::SessionQueue::retry) {
                Ok(()) => {
                    eprintln!("fw hub: queue {id}: relaunched, so its stall is cleared");
                    self.queue_runtime().wakeup.nudge();
                }
                Err(e) => eprintln!("fw hub: queue {id}: stall not cleared: {e}"),
            }
        }
        let previous = self.live().insert(record.id.clone(), session);
        drop(store);
        if let Some(previous) = previous {
            forget(&previous);
        }
        self.git.nudge(badge_key(&record));
        self.emit(HubEvent::Sessions);
        Ok(self.view(record))
    }

    pub fn restore_sessions(self: &Arc<Self>) -> Vec<RestoreOutcome> {
        self.drop_ended_sessions();
        let candidates: Vec<SessionRecord> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.state.is_restorable())
            .cloned()
            .collect();
        candidates
            .into_iter()
            .map(|record| {
                let (cwd, result, note) = match self.restore_one(&record) {
                    Ok((how, cwd, note)) => (cwd, Ok(how), note),
                    Err(message) => {
                        let _ = self.store().set_restore_error(&record.id, &message);
                        (record.cwd, Err(message), None)
                    }
                };
                RestoreOutcome {
                    id: record.id,
                    name: record.name,
                    cwd,
                    result,
                    note,
                }
            })
            .collect()
    }

    pub fn forgo_restore(&self) -> Result<usize, HubError> {
        self.drop_ended_sessions();
        Ok(self.store().forgo_restore()?)
    }

    fn restore_one(
        self: &Arc<Self>,
        record: &SessionRecord,
    ) -> Result<(RestoreHow, PathBuf, Option<String>), String> {
        if !record.cwd.is_dir() {
            return Err(format!(
                "its working directory {} no longer exists",
                record.cwd.display()
            ));
        }
        let (cwd, note) = match &record.state {
            SessionState::Stopped {
                last_cwd: Some(last),
                ..
            } if last.is_dir() => (last.clone(), None),
            SessionState::Stopped {
                last_cwd: Some(last),
                ..
            } if *last != record.cwd => (
                record.cwd.clone(),
                Some(format!(
                    "its last directory {} no longer exists",
                    last.display()
                )),
            ),
            _ => (record.cwd.clone(), None),
        };
        let resume = crate::restore::Resumable {
            enabled: self.options.agent_resume,
            conversation_exists: record.kind.is_agent() && self.conversation_exists(record),
        };
        let plan = crate::restore::plan(record, &self.options.default_shell, resume);
        let (cwd, note) = if plan.how == RestoreHow::Resume {
            (record.cwd.clone(), None)
        } else {
            (cwd, note)
        };
        let mut store = self.store();
        let workspace = store
            .workspace(&record.workspace_id)
            .map_err(|e| e.to_string())?;
        if !workspace.has_folder(record.folder()) {
            return Err(format!(
                "folder {} is no longer part of workspace {}",
                record.folder().display(),
                workspace.name
            ));
        }
        let fallback = (plan.how == RestoreHow::Shell).then_some(plan.command);
        let mut relaunched = record.clone();
        relaunched.fallback_command = fallback.clone();
        relaunched.cwd = cwd.clone();
        let top_level = super::endings::is_top_level(&relaunched, store.sessions());
        let session = self
            .spawn_pty(
                &relaunched,
                None,
                None,
                plan.how == RestoreHow::Resume,
                None,
                top_level,
            )
            .map_err(|e| e.to_string())?;
        if let Err(e) = store.mark_restored(&record.id, fallback) {
            drop(store);
            session.kill(Duration::ZERO);
            session.release();
            return Err(e.to_string());
        }
        let previous = self.live().insert(record.id.clone(), session);
        drop(store);
        if let Some(previous) = previous {
            forget(&previous);
        }
        Ok((plan.how, cwd, note))
    }
}

#[cfg(test)]
mod tests {
    use crate::state::SessionState;
    use crate::{CreateSession, Hub, HubOptions};
    use std::sync::Arc;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::{Duration, Instant};

    fn ended(hub: &Arc<Hub>, workspace: &str) -> String {
        let request: CreateSession = serde_json::from_value(serde_json::json!({
            "workspace_id": workspace,
            "command": ["/bin/sh", "-c", "exit 0"],
        }))
        .unwrap();
        let id = hub.create_session(request).unwrap().record.id;
        wait_ended(hub, &id);
        id
    }

    fn wait_ended(hub: &Arc<Hub>, id: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(
            hub.store().session(id).unwrap().state,
            SessionState::Exited { .. }
        ) {
            assert!(Instant::now() < deadline, "session {id} never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_restart_waits_only_for_the_sweep_removing_its_own_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("repo");
        std::fs::create_dir_all(&folder).unwrap();
        let mut options = HubOptions::new(dir.path().join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.claude_config_dir = Some(dir.path().join("claude-config"));
        options.codex_home = Some(dir.path().join("codex-home"));
        options.import_root = Some(dir.path().join("home/code"));
        let hub = Hub::open(options).unwrap();
        let workspace = hub
            .create_workspace(
                serde_json::from_value(serde_json::json!({ "name": "w", "folders": [folder] }))
                    .unwrap(),
            )
            .unwrap();
        let a = ended(&hub, &workspace.id);
        let b = ended(&hub, &workspace.id);
        let sweep = crate::sweep::hold_artifacts(&a);
        let (done, restarted) = channel();
        std::thread::scope(|s| {
            s.spawn(|| {
                let result = hub.restart_session(&a, None, None);
                done.send(result.map(|_| ())).unwrap();
            });
            let started = Instant::now();
            hub.restart_session(&b, None, None).unwrap();
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(matches!(
                restarted.recv_timeout(Duration::from_millis(500)),
                Err(RecvTimeoutError::Timeout)
            ));
            drop(sweep);
            restarted
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
        });
        hub.shutdown(Duration::from_secs(5));
    }
}
