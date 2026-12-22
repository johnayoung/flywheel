use super::{Hub, HubError, HubOptions, ServeLock, badge_key};
use crate::perms::PendingExport;
use crate::pty::PtySession;
use crate::pty::handoff::{Adopt, PtyExport};
use crate::queue::TypingExport;
use crate::report::ReportServer;
use crate::state::HubStore;
use crate::status::StatusBoard;
use crate::status::handoff::BoardExport;
use std::collections::HashSet;
use std::os::fd::RawFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

pub(crate) struct FrozenSession {
    pub id: String,
    pub session: Arc<PtySession>,
    pub export: PtyExport,
}

pub(crate) struct Frozen {
    pub sessions: Vec<FrozenSession>,
    pub board: BoardExport,
    pub typing: Vec<TypingExport>,
    pub perms: PendingExport,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HubFds {
    pub serve_lock: RawFd,
    pub report: Option<RawFd>,
}

#[derive(Debug)]
pub(crate) struct IncomingSession {
    pub id: String,
    pub adopt: Adopt,
}

#[derive(Debug)]
pub(crate) struct Incoming {
    pub serve_lock: ServeLock,
    pub report: Option<(PathBuf, UnixListener)>,
    pub board: BoardExport,
    pub sessions: Vec<IncomingSession>,
    pub typing: Vec<TypingExport>,
    pub perms: PendingExport,
}

impl Hub {
    pub(crate) fn handoff_freeze(self: &Arc<Self>, timeout: Duration) -> Result<Frozen, String> {
        let deadline = Instant::now() + timeout;
        let left = || deadline.saturating_duration_since(Instant::now());
        let reports_idle = self
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(|server| server.pause(left()));
        self.commands.stop();
        self.commands.save_all();
        self.activity.pause();
        self.grading.pause();
        if !self.queue.pause(left()) {
            self.handoff_thaw(false);
            return Err(format!(
                "a queued prompt was still being delivered after {}s",
                timeout.as_secs()
            ));
        }
        let _ = self.store().set_read_only(true);
        let live: Vec<(String, Arc<PtySession>)> = self
            .live()
            .iter()
            .filter(|(_, s)| !s.is_released())
            .map(|(id, s)| (id.clone(), Arc::clone(s)))
            .collect();
        for (_, session) in &live {
            session.request_pause();
        }
        let mut stuck = Vec::new();
        for (id, session) in &live {
            if !session.wait_paused(left()) {
                stuck.push(id.clone());
            }
        }
        if !reports_idle || !stuck.is_empty() {
            self.handoff_thaw(false);
            return Err(if reports_idle {
                format!(
                    "session {} did not pause within {}s",
                    stuck.join(", "),
                    timeout.as_secs()
                )
            } else {
                format!(
                    "agent reports were still being handled after {}s",
                    timeout.as_secs()
                )
            });
        }
        self.recordings.freeze();
        let sessions = live
            .into_iter()
            .map(|(id, session)| FrozenSession {
                export: session.handoff_export(),
                id,
                session,
            })
            .collect();
        let board = self.board().handoff_export();
        let typing = self.queue.typing_export();
        let perms = self.perms().handoff_export();
        Ok(Frozen {
            sessions,
            board,
            typing,
            perms,
        })
    }

    pub(crate) fn handoff_thaw(self: &Arc<Self>, forget_held: bool) {
        if let Err(e) = self.store().set_read_only(false) {
            eprintln!("fw hub: {e}");
        }
        self.grading.resume();
        self.queue.resume();
        for row in self.activity.resume() {
            self.emit(super::HubEvent::Activity {
                row: serde_json::to_value(&row).unwrap_or(serde_json::Value::Null),
            });
        }
        self.resume_recordings();
        let live: Vec<Arc<PtySession>> = self.live().values().cloned().collect();
        for session in live {
            if forget_held {
                session.handoff_forget_held();
            }
            session.resume();
        }
        if let Some(server) = &*self.report.lock().unwrap_or_else(PoisonError::into_inner) {
            server.resume();
        }
        crate::transcript::spawn_watcher(self);
    }

    pub(crate) fn handoff_fds(&self) -> HubFds {
        HubFds {
            serve_lock: self._serve_lock.raw_fd(),
            report: self
                .report
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .map(ReportServer::listener_fd),
        }
    }

    pub(crate) fn handoff_release(&self) {
        if let Some(server) = &*self.report.lock().unwrap_or_else(PoisonError::into_inner) {
            server.set_unlink(false);
        }
    }

    pub(crate) fn adopt_handoff(
        options: HubOptions,
        incoming: Incoming,
    ) -> Result<Arc<Self>, HubError> {
        let Incoming {
            serve_lock,
            report,
            board,
            sessions,
            typing,
            perms,
        } = incoming;
        let ids: HashSet<String> = sessions.iter().map(|s| s.id.clone()).collect();
        let store = HubStore::open_keeping(&options.state_dir, &ids)?;
        let hub = Self::assemble(
            options,
            serve_lock,
            store,
            StatusBoard::handoff_import(board),
        )?;
        hub.queue.typing_import(typing);
        if let Err(e) = hub.perms().handoff_import(perms) {
            eprintln!("fw hub: {e}");
        }
        hub.activity.mark_handed_over();
        if let Some((path, listener)) = report {
            let server = ReportServer::adopt(path, listener, hub.report_handler(), true)?;
            *hub.report.lock().unwrap_or_else(PoisonError::into_inner) = Some(server);
        }
        for incoming in sessions {
            let Ok(record) = hub.store().session(&incoming.id).cloned() else {
                continue;
            };
            let generation = hub.board().generation(&record.id);
            let weak = Arc::downgrade(&hub);
            let exit_id = record.id.clone();
            let monitor_generation = generation.filter(|_| record.runs_agent());
            let session = PtySession::adopt(incoming.adopt, move |exit| {
                if let Some(hub) = weak.upgrade() {
                    hub.on_session_exit(&exit_id, monitor_generation, exit);
                }
            })
            .map_err(|e| HubError::Internal(format!("adopting session {}: {e}", record.id)))?;
            if let Some(generation) = monitor_generation
                && session.exit_info().is_none()
            {
                hub.monitor_agent(record.kind, &record.id, generation, &session);
            }
            hub.live().insert(record.id.clone(), session);
            hub.git.nudge(badge_key(&record));
        }
        crate::git::spawn_watcher(&hub);
        crate::pr::spawn_watcher(&hub);
        Ok(hub)
    }

    pub(crate) fn handoff_commit(self: &Arc<Self>) {
        self.recordings.load_active();
        self.resume_recordings();
        let live: Vec<Arc<PtySession>> = self.live().values().cloned().collect();
        for session in live {
            session.resume();
        }
        if let Some(server) = &*self.report.lock().unwrap_or_else(PoisonError::into_inner) {
            server.set_unlink(true);
            server.resume();
        }
        crate::transcript::spawn_watcher(self);
        self.spawn_artifact_sizer();
        self.start_queues();
        self.start_activity();
        self.emit(super::HubEvent::Sessions);
    }
}

#[cfg(test)]
mod tests {
    use crate::{CreateSession, Hub, HubOptions};
    use std::time::{Duration, Instant};

    #[test]
    fn a_hub_with_many_sessions_freezes_in_one_poll_interval() {
        const SESSIONS: usize = 120;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("repo");
        std::fs::create_dir_all(&folder).unwrap();
        let mut options = HubOptions::new(dir.path().join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.claude_config_dir = Some(dir.path().join("claude-config"));
        options.codex_home = Some(dir.path().join("codex-home"));
        options.gemini_home = Some(dir.path().join("gemini-home"));
        options.import_root = Some(dir.path().join("home/code"));
        let hub = Hub::open(options).unwrap();
        let workspace = hub
            .create_workspace(
                serde_json::from_value(serde_json::json!({ "name": "w", "folders": [folder] }))
                    .unwrap(),
            )
            .unwrap();
        for _ in 0..SESSIONS {
            let request: CreateSession = serde_json::from_value(serde_json::json!({
                "workspace_id": workspace.id,
                "command": ["/bin/sh", "-c", "while :; do sleep 1; done"],
            }))
            .unwrap();
            hub.create_session(request).unwrap();
        }
        let started = Instant::now();
        let frozen = hub.handoff_freeze(Duration::from_secs(60));
        let took = started.elapsed();
        let frozen = frozen.expect("every session pauses");
        assert_eq!(frozen.sessions.len(), SESSIONS);
        assert!(took < Duration::from_secs(12), "froze in {took:?}");
        hub.handoff_thaw(false);
        hub.shutdown(Duration::from_secs(5));
    }
}
