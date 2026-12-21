use super::{Hub, HubError, HubEvent};
use crate::close::{CloseChoices, CloseRecord};
use crate::state::{Actor, EndMode, EndRecord, SessionRecord, SessionState, StateError};
use crate::telemetry::now_ms;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::Arc;

impl Hub {
    fn close_neighbours(&self, record: &SessionRecord) -> Vec<String> {
        let store = self.store();
        let dir = record
            .worktree
            .as_ref()
            .map_or(record.cwd.as_path(), |w| w.path.as_path());
        store
            .sessions()
            .iter()
            .filter(|s| s.id != record.id)
            .filter(|s| s.companion_of.as_deref() != Some(record.id.as_str()))
            .filter(|s| s.review_of.as_deref() != Some(record.id.as_str()))
            .filter(|s| s.state == SessionState::Running || s.ended.is_none())
            .filter(|s| {
                s.cwd.starts_with(dir)
                    || match (&s.worktree, &record.worktree) {
                        (Some(theirs), Some(mine)) => {
                            theirs.path == mine.path
                                || (theirs.repo == mine.repo && theirs.branch == mine.branch)
                        }
                        _ => false,
                    }
            })
            .map(|s| s.name.clone())
            .collect()
    }

    fn close_dir(record: &SessionRecord) -> PathBuf {
        record
            .worktree
            .as_ref()
            .map_or_else(|| record.cwd.clone(), |w| w.path.clone())
    }

    pub fn close_checklist(&self, id: &str) -> Result<crate::close::Checklist, HubError> {
        let record = self.store().session(id)?.clone();
        let dir = Self::close_dir(&record);
        let list = crate::close::checklist(
            &dir,
            record.worktree.as_ref(),
            self.close_neighbours(&record),
        );
        self.log_hub_event(
            "close.checked",
            Some(id),
            serde_json::json!({
                "path": list.path,
                "merged": list.merged,
                "dirty": list.dirty,
                "untracked": list.untracked_count,
                "build": list.build.is_some(),
            }),
        );
        Ok(list)
    }

    pub(super) fn close_choices(
        &self,
        target: &SessionRecord,
        choices: Option<CloseChoices>,
    ) -> Result<Option<CloseChoices>, HubError> {
        let Some(mut choices) =
            choices.filter(|c| !c.is_empty() || c.worktree.is_some() || c.session.is_some())
        else {
            return Ok(None);
        };
        if let Some(report) = choices.report.take() {
            let absolute = if report.is_relative() {
                Self::close_dir(target).join(report)
            } else {
                report
            };
            choices.report = Some(absolute);
        }
        if choices.worktree == Some(crate::close::WorktreeChoice::Remove)
            && target.worktree.is_none()
        {
            return Err(StateError::Invalid(format!(
                "{} does not run in a worktree of its own: there is none to remove",
                target.name
            ))
            .into());
        }
        Ok(Some(choices))
    }

    pub(super) fn end_close(
        record: &SessionRecord,
        close: Option<CloseChoices>,
        succeeded: bool,
    ) -> Option<CloseChoices> {
        let reviewer_default = record.reviewing.is_some() && !succeeded;
        let close = match record.worktree.as_ref().filter(|_| reviewer_default) {
            None => close,
            Some(worktree) => {
                let mut close = close.unwrap_or_default();
                if close.worktree.is_none() {
                    close.worktree = Some(crate::close::WorktreeChoice::Remove);
                    if crate::close::build_dir(&worktree.path).is_ok() {
                        close.build = crate::close::BuildChoice::Clean;
                    }
                }
                Some(close)
            }
        };
        close.filter(|c| !c.is_empty())
    }

    pub(super) fn close_after_end(
        self: &Arc<Self>,
        record: &SessionRecord,
        choices: CloseChoices,
        end_id: &str,
        by: Option<&str>,
        ended: Option<(String, bool)>,
        closing: super::ended::Closing,
    ) {
        let hub = Arc::clone(self);
        let id = record.id.clone();
        let record = record.clone();
        let end_id = end_id.to_owned();
        let by = by.map(str::to_owned);
        let fallback = by.clone().zip(ended.clone());
        let spawned = std::thread::Builder::new()
            .name("hub-close".into())
            .spawn(move || {
                let closing = closing;
                let mut said = Vec::new();
                let mut failed = false;
                if !choices.removes_only() {
                    let done = hub.apply_close(&record, &choices, &end_id);
                    failed |= close_failed(&done);
                    said.push(close_words(&done));
                }
                if choices.session == Some(crate::close::SessionChoice::Remove)
                    && failed
                    && closing.auto_drop
                {
                    hub.keep_ended(&record.id);
                    said.push("kept it on the hub (a close step was refused)".to_owned());
                } else if choices.session == Some(crate::close::SessionChoice::Remove) {
                    said.push(match hub.remove_session(&record.id) {
                        Ok(()) => format!(
                            "removed it from the hub (its conversation stays resumable from {}; \
                             its history stays in telemetry)",
                            record.cwd.display()
                        ),
                        Err(e) => {
                            failed = true;
                            format!("kept it on the hub (not removed: {e})")
                        }
                    });
                }
                let Some(by) = by else {
                    return;
                };
                let text = match ended {
                    Some((ended, unexpected)) if unexpected || failed => {
                        format!("{ended} Closed it: {}.", said.join("; "))
                    }
                    None if failed => format!(
                        "From the flywheel hub: closed {} (id {}): {}",
                        record.name,
                        record.id,
                        said.join("; ")
                    ),
                    _ => return,
                };
                hub.tell(&by, &text);
            });
        if let Err(e) = spawned {
            eprintln!("fw hub: session {id}: close not applied: {e}");
            if let Some((by, (ended, _))) = fallback {
                self.tell(&by, &format!("{ended} Its close was not applied: {e}."));
            }
        }
    }

    pub(super) fn apply_close(
        &self,
        record: &SessionRecord,
        choices: &CloseChoices,
        end_id: &str,
    ) -> CloseRecord {
        let folders: Vec<PathBuf> = self
            .store()
            .workspace(&record.workspace_id)
            .map(|w| w.folders.iter().map(|f| f.path.clone()).collect())
            .unwrap_or_default();
        let roots = crate::reports::roots_of(
            &record.cwd,
            record.worktree.as_ref().map(|w| w.path.as_path()),
            Some(&crate::reports::artifacts_dir(self.state_dir(), &record.id)),
            &folders,
        );
        let done = crate::close::apply(
            choices,
            &Self::close_dir(record),
            record.worktree.as_ref(),
            self.close_neighbours(record),
            self.state_dir(),
            &format!("{}-{}", record.id, &end_id[..end_id.len().min(8)]),
            Some(&roots),
            now_ms(),
        );
        let saved = done.clone();
        if let Err(e) = self.store().update_session(&record.id, |r| {
            if let Some(ended) = r.ended.as_mut() {
                ended.close = Some(saved);
            }
        }) {
            eprintln!(
                "fw hub: session {}: closed, but not recorded: {e}",
                record.id
            );
        }
        self.emit(HubEvent::Sessions);
        self.log_hub_event(
            "close.recorded",
            Some(&record.id),
            serde_json::json!({
                "worktree": done.worktree,
                "build": done.build,
                "report": done.report.as_ref().map(|r| &r.stored),
                "report_error": done.report_error,
            }),
        );
        done
    }

    pub fn operator_close(
        self: &Arc<Self>,
        id: &str,
        choices: CloseChoices,
        dry_run: bool,
    ) -> Result<serde_json::Value, HubError> {
        let record = self.store().session(id)?.clone();
        if dry_run {
            let list = self.close_checklist(id)?;
            return Ok(serde_json::json!({ "checklist": list, "text": list.text() }));
        }
        let choices = self
            .close_choices(&record, Some(choices))?
            .unwrap_or_default();
        if record.ending.is_some() {
            return Err(StateError::Conflict(format!(
                "{} is ending already: wait for it, or call that end off first",
                record.name
            ))
            .into());
        }
        let mut end = EndRecord {
            by: Actor::Operator,
            at: Utc::now(),
            mode: EndMode::AtRest,
            killed: Vec::new(),
            dirty: None,
            successor: None,
            by_name: None,
            successor_name: None,
            close: None,
            kept: Some(true),
            handed_on: false,
        };
        if record.state == SessionState::Running {
            if record.runs_agent() {
                self.at_rest(&record, false).map_err(|why| {
                    StateError::Conflict(format!(
                        "{} is not at rest ({why}): nothing is ended mid-flight; try again when \
                         it is",
                        record.name
                    ))
                })?;
            }
            let runtime = self.queue_runtime();
            let turn = runtime.paste_turn();
            let fresh = self.store().session(id)?.clone();
            if fresh.runs_agent() {
                self.at_rest(&fresh, false).map_err(|why| {
                    StateError::Conflict(format!("{} is not at rest ({why})", fresh.name))
                })?;
            }
            let (found, dirty) = self.end_losses(&fresh);
            let inside = self
                .live_session(id)
                .map(|pty| pty.session_processes())
                .unwrap_or_default();
            let (killed, outside): (Vec<_>, Vec<_>) =
                found.into_iter().partition(|p| inside.contains(&p.pid));
            end.kept = Some(
                self.open_ask(&fresh).is_some() || !super::endings::work_of(&outside).is_empty(),
            );
            end.dirty = dirty;
            self.note_ending(id, &crate::state::Actor::Operator);
            self.kill_session(id)?;
            end.killed = killed;
            drop(turn);
        } else {
            end.dirty = self.end_losses(&record).1;
            end.kept =
                Some(!super::endings::exited_cleanly(&record) || self.ask_left_open(&record));
        }
        let mut ours = false;
        self.store().update_session(id, |r| {
            if r.ended.is_none() {
                r.ended = Some(end.clone());
                ours = true;
            }
        })?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self
            .live_session(id)
            .is_some_and(|pty| pty.exit_info().is_none())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let done = self.apply_close(&record, &choices, &crate::state::new_id());
        end.close = Some(done.clone());
        let mut text = close_words(&done);
        let dropped = ours
            && choices.session != Some(crate::close::SessionChoice::Keep)
            && super::endings::operator_end_drops_off(&end)
            && match self.remove_session(id) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("fw hub: session {id}: ended, but not dropped: {e}");
                    self.keep_ended(id);
                    false
                }
            };
        if dropped {
            text.push_str("; removed it from the hub");
        }
        Ok(serde_json::json!({ "close": done, "text": text, "dropped": dropped }))
    }
}

pub(super) fn close_failed(done: &CloseRecord) -> bool {
    use crate::close::Outcome;
    matches!(done.worktree, Outcome::Refused { .. })
        || matches!(done.build, Outcome::Refused { .. })
        || done.report_error.is_some()
}

pub fn close_words(done: &CloseRecord) -> String {
    let mut parts = vec![
        format!("worktree {}", done.worktree.text()),
        format!("build {}", done.build.text()),
    ];
    match (&done.report, &done.report_error) {
        (Some(report), _) => parts.push(format!(
            "report kept at {} ({})",
            report.stored.display(),
            report.title
        )),
        (None, Some(why)) => parts.push(format!("report not kept: {why}")),
        (None, None) => {}
    }
    parts.join("; ")
}
