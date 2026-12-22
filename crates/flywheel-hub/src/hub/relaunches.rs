use super::{Hub, HubEvent};
use crate::agent::SessionKind;
use crate::state::{RelaunchMode, SessionRecord, Stale};
use crate::status::AgentStatus;
use crate::telemetry::{Draft, What, now_ms};
use chrono::{DateTime, Utc};
use std::time::{Duration, Instant};

const IDLE_GRACE: Duration = Duration::from_secs(10);
const EXIT_WAIT: Duration = Duration::from_secs(30);
const PACE: Duration = Duration::from_secs(30);
const PROCESS_LOOK: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct RelaunchRuntime {
    last: Option<(String, Instant)>,
    processes: std::collections::HashMap<String, (DateTime<Utc>, Instant, Option<String>)>,
}

pub fn stale_note(stale: &Stale) -> String {
    match &stale.held {
        Some(why) => format!("relaunch pending (not automatic: {why})"),
        None if stale.hung_up_at.is_some() => "relaunching".to_owned(),
        None => match &stale.waits {
            Some(why) => format!("relaunch pending (waits: {why})"),
            None => "relaunch pending (at its next safe point)".to_owned(),
        },
    }
}

fn why_text(stale: &Stale) -> String {
    match &stale.cause {
        Some(cause) => cause.clone(),
        None => format!("after the hub upgrade from flywheel {}", stale.from),
    }
}

impl Hub {
    fn relaunches(&self) -> std::sync::MutexGuard<'_, RelaunchRuntime> {
        self.relaunch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn mark_stale(&self, from: &str) -> (usize, RelaunchMode) {
        let mode = self.options.relaunch_on_upgrade;
        let marked = self.mark(from, None, mode, (&[], &[]), false).len();
        if marked > 0 {
            eprintln!(
                "fw hub: {marked} agent session{} from flywheel {from} to relaunch ({})",
                if marked == 1 { "" } else { "s" },
                mode.as_str()
            );
        }
        (marked, mode)
    }

    pub fn relaunch_all(
        &self,
        kinds: &[SessionKind],
        ids: &[String],
        cause: &str,
        now: bool,
    ) -> Vec<(String, Option<String>)> {
        let marked = self.mark(
            env!("CARGO_PKG_VERSION"),
            Some(cause),
            RelaunchMode::SafePoints,
            (kinds, ids),
            now,
        );
        eprintln!(
            "fw hub: {} agent session{} to relaunch ({cause})",
            marked.len(),
            if marked.len() == 1 { "" } else { "s" }
        );
        marked
    }

    fn mark(
        &self,
        from: &str,
        cause: Option<&str>,
        mode: RelaunchMode,
        (kinds, ids): (&[SessionKind], &[String]),
        now: bool,
    ) -> Vec<(String, Option<String>)> {
        let at = Utc::now();
        let records = self.relaunchable(kinds, ids);
        let mut marked = Vec::new();
        for record in &records {
            let held = self.relaunch_held(record, mode);
            let saved = self
                .store()
                .update_session(&record.id, |r| match r.stale.as_mut() {
                    Some(stale) if stale.hung_up_at.is_some() => {}
                    _ => {
                        r.stale = Some(Stale {
                            since: at,
                            from: from.to_owned(),
                            cause: cause.map(str::to_owned),
                            now,
                            mode,
                            held: held.clone(),
                            hung_up_at: None,
                            gave_up: None,
                            waits: None,
                        });
                    }
                });
            match saved {
                Ok(()) => marked.push((record.name.clone(), held)),
                Err(e) => eprintln!("fw hub: session {}: not marked stale: {e}", record.id),
            }
        }
        if !marked.is_empty() {
            self.queue_runtime().wakeup.nudge();
            self.emit(HubEvent::Sessions);
        }
        marked
    }

    fn relaunchable(&self, kinds: &[SessionKind], ids: &[String]) -> Vec<SessionRecord> {
        self.store()
            .sessions()
            .iter()
            .filter(|s| s.state.is_running() && s.runs_agent())
            .filter(|s| kinds.is_empty() || kinds.contains(&s.kind))
            .filter(|s| ids.is_empty() || ids.contains(&s.id))
            .cloned()
            .collect()
    }

    fn relaunch_held(&self, record: &SessionRecord, mode: RelaunchMode) -> Option<String> {
        if record.never_relaunch {
            return Some("opted out: `fw hub relaunch --auto` opts it back in".to_owned());
        }
        if mode == RelaunchMode::Off {
            return Some("the upgrade ran with --relaunch off".to_owned());
        }
        if !self.options.agent_resume {
            return Some("agent resume is off (sessions.agent_resume)".to_owned());
        }
        if !record.kind.is_agent()
            || record.agent_session_id.is_none()
            || !self.conversation_exists(record)
        {
            return Some("its conversation cannot be resumed".to_owned());
        }
        None
    }

    pub fn set_never_relaunch(
        &self,
        id: &str,
        never: bool,
    ) -> Result<super::SessionView, super::HubError> {
        let record = self.store().update_session(id, |r| {
            r.never_relaunch = never;
            r.clone()
        })?;
        self.queue_runtime().wakeup.nudge();
        self.emit(HubEvent::Sessions);
        Ok(self.view(record))
    }

    fn relaunch_ready(&self, record: &SessionRecord) -> Result<(), String> {
        self.at_rest(record, true)?;
        if record.stale.as_ref().is_some_and(|s| s.now) {
            return Ok(());
        }
        let since = self
            .agent_status(&record.id)
            .map_or_else(Utc::now, |s| s.since);
        let cached = self
            .relaunches()
            .processes
            .get(&record.id)
            .filter(|(rest, at, _)| *rest == since && at.elapsed() < PROCESS_LOOK)
            .map(|(_, _, why)| why.clone());
        let running = match cached {
            Some(why) => why,
            None => {
                let why = self.work_running(record);
                self.relaunches()
                    .processes
                    .insert(record.id.clone(), (since, Instant::now(), why.clone()));
                why
            }
        };
        match running {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    pub(crate) fn relaunch_hold(&self, record: &SessionRecord) -> Option<&'static str> {
        let stale = record.stale.as_ref()?;
        if stale.hung_up_at.is_some() {
            return Some("it is being relaunched");
        }
        (stale.held.is_none()
            && record.ending.is_none()
            && record.state.is_running()
            && self.relaunch_ready(record).is_ok())
        .then_some("it is relaunched first")
    }

    fn set_stale(&self, id: &str, edit: impl FnOnce(&mut Stale)) {
        let saved = self.store().update_session(id, |r| {
            if let Some(stale) = r.stale.as_mut() {
                edit(stale);
            }
        });
        if let Err(e) = saved {
            eprintln!("fw hub: session {id}: relaunch: not recorded: {e}");
        }
    }

    pub(crate) fn relaunch_tick(self: &Arc<Self>) -> bool {
        let stale: Vec<SessionRecord> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.stale.is_some())
            .cloned()
            .collect();
        if stale.is_empty() {
            return false;
        }
        if let Some(record) = stale
            .iter()
            .find(|r| r.stale.as_ref().is_some_and(|s| s.hung_up_at.is_some()))
        {
            self.finish_relaunch(record);
            return true;
        }
        let mut changed = false;
        let mut candidates = Vec::new();
        for record in stale {
            if !record.state.is_running() || !record.runs_agent() {
                let _ = self.store().update_session(&record.id, |r| r.stale = None);
                changed = true;
                continue;
            }
            let Some(stale) = record.stale.as_ref() else {
                continue;
            };
            let held = stale
                .gave_up
                .clone()
                .or_else(|| self.relaunch_held(&record, stale.mode));
            if held != stale.held {
                self.set_stale(&record.id, |s| s.held = held.clone());
                changed = true;
            }
            if held.is_none() {
                if record.ending.is_some() {
                    changed |= self.note_wait(&record, "an end of it is in progress");
                } else {
                    candidates.push(record);
                }
            }
        }
        if changed {
            self.emit(HubEvent::Sessions);
        }
        if candidates.is_empty() {
            return false;
        }
        if self.pacing() {
            return true;
        }
        for record in candidates {
            let Some(stale) = record.stale.clone() else {
                continue;
            };
            match self.relaunch_ready(&record) {
                Ok(()) => {
                    self.begin_relaunch(&record);
                    return true;
                }
                Err(why) => {
                    if self.note_wait(&record, &why) {
                        self.emit(HubEvent::Sessions);
                    }
                    let after = (Utc::now() - stale.since).to_std().unwrap_or_default();
                    if stale.mode == RelaunchMode::Idle && after >= IDLE_GRACE {
                        let held = format!("busy at the upgrade (--relaunch idle): {why}");
                        self.set_stale(&record.id, |s| {
                            s.gave_up = Some(held.clone());
                            s.held = Some(held);
                        });
                        self.emit(HubEvent::Sessions);
                    }
                }
            }
        }
        true
    }

    fn note_wait(&self, record: &SessionRecord, why: &str) -> bool {
        let stale = record.stale.as_ref();
        if stale.and_then(|s| s.waits.as_deref()) == Some(why) {
            return false;
        }
        self.set_stale(&record.id, |s| s.waits = Some(why.to_owned()));
        true
    }

    fn pacing(&self) -> bool {
        let last = self.relaunches().last.clone();
        let Some((id, at)) = last else {
            return false;
        };
        let reported = self
            .agent_status(&id)
            .is_some_and(|s| s.status != AgentStatus::Unknown);
        if reported || at.elapsed() >= PACE {
            self.relaunches().last = None;
            return false;
        }
        true
    }

    fn begin_relaunch(&self, record: &SessionRecord) {
        let runtime = self.queue_runtime();
        let _turn = runtime.paste_turn();
        let Ok(fresh) = self.store().session(&record.id).cloned() else {
            return;
        };
        if fresh.stale.as_ref().is_none_or(|s| s.held.is_some())
            || self.relaunch_ready(&fresh).is_err()
        {
            return;
        }
        self.set_stale(&fresh.id, |s| s.hung_up_at = Some(Utc::now()));
        eprintln!(
            "fw hub: session {} ({}): relaunching {}",
            fresh.name,
            fresh.id,
            fresh.stale.as_ref().map(why_text).unwrap_or_default()
        );
        let processes = self.end_processes(&fresh);
        if let Err(e) = self.hang_up_with_its_work(&fresh, &processes) {
            let why = format!("it could not be hung up: {e}");
            self.set_stale(&fresh.id, |s| {
                s.hung_up_at = None;
                s.gave_up = Some(why.clone());
                s.held = Some(why);
            });
        }
        self.emit(HubEvent::Sessions);
    }

    fn finish_relaunch(self: &Arc<Self>, record: &SessionRecord) {
        let Some(stale) = record.stale.clone() else {
            return;
        };
        let Some(hung_up_at) = stale.hung_up_at else {
            return;
        };
        if record.state.is_running() {
            let waited = (Utc::now() - hung_up_at).to_std().unwrap_or_default();
            if waited >= EXIT_WAIT {
                let why = format!(
                    "it did not exit within {}s of a hangup",
                    EXIT_WAIT.as_secs()
                );
                eprintln!("fw hub: session {}: relaunch given up: {why}", record.id);
                self.set_stale(&record.id, |s| {
                    s.hung_up_at = None;
                    s.gave_up = Some(why.clone());
                    s.held = Some(why);
                });
                self.emit(HubEvent::Sessions);
            }
            return;
        }
        let size = self.live_session(&record.id).map(|pty| pty.size());
        let result = if self.conversation_exists(record) {
            self.restart_in_place(&record.id, size.map(|s| s.0), size.map(|s| s.1), true)
                .map_err(|e| e.to_string())
        } else {
            Err("its conversation is gone, so it was not started again".to_owned())
        };
        let why = why_text(&stale);
        match result {
            Ok(_) => {
                eprintln!(
                    "fw hub: session {} ({}): relaunched {why}",
                    record.name, record.id
                );
                self.relaunches().last = Some((record.id.clone(), Instant::now()));
                self.relaunches().processes.remove(&record.id);
                self.telemetry().record(
                    &record.id,
                    vec![Draft::new(now_ms(), What::Relaunched { why, error: None })],
                );
            }
            Err(error) => {
                eprintln!(
                    "fw hub: session {} ({}): relaunch failed, it stays exited: {error}",
                    record.name, record.id
                );
                let held = format!("the relaunch failed: {error}");
                self.set_stale(&record.id, |s| {
                    s.hung_up_at = None;
                    s.gave_up = Some(held.clone());
                    s.held = Some(held);
                });
                self.telemetry().record(
                    &record.id,
                    vec![Draft::new(
                        now_ms(),
                        What::Relaunched {
                            why,
                            error: Some(error),
                        },
                    )],
                );
            }
        }
        self.emit(HubEvent::Sessions);
    }
}

const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const UPDATE_TAIL: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentUpdate {
    pub kind: SessionKind,
    pub program: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub ok: bool,
    pub output: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
}

impl AgentUpdate {
    pub fn summary(&self) -> String {
        let name = self.kind.traits().label;
        let version = |v: &Option<String>| v.clone().unwrap_or_else(|| "unknown".to_owned());
        if !self.ok {
            let why = self.output.lines().rev().find(|l| !l.trim().is_empty());
            let kept = match self.kept.as_slice() {
                [] => String::new(),
                [one] => format!(" ({one} keeps running as it is)"),
                many => format!(" ({} keep running as they are)", many.join(", ")),
            };
            return format!(
                "{name} update failed: {}{kept}",
                why.unwrap_or("no output").trim()
            );
        }
        if self.after.is_none() {
            format!("{name} update ran (version unknown)")
        } else if self.before == self.after {
            format!("{name} already at {}", version(&self.after))
        } else {
            format!(
                "{name} {} -> {}",
                version(&self.before),
                version(&self.after)
            )
        }
    }
}

impl Hub {
    fn update_agent(&self, kind: SessionKind) -> Option<AgentUpdate> {
        let args = kind.traits().update_args?;
        let program = self.options.agents.program(kind)?;
        let mut update = AgentUpdate {
            kind,
            program: program.to_owned(),
            before: None,
            after: None,
            ok: false,
            output: String::new(),
            kept: Vec::new(),
        };
        let Some(path) = crate::agent::which_agent(program) else {
            update.output = format!("{program} is not on this hub's PATH or in ~/.local/bin");
            return Some(update);
        };
        update.program = path.display().to_string();
        let out = self
            .options
            .state_dir
            .join(format!("agent-update-{}.out", kind.as_str()));
        update.before = version_of(&path, &out);
        match run_capped(&path, args, &out, UPDATE_TIMEOUT) {
            Ok((ok, output)) => {
                update.ok = ok;
                update.output = output;
            }
            Err(why) => update.output = why,
        }
        update.after = version_of(&path, &out);
        let _ = std::fs::remove_file(&out);
        Some(update)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RelaunchAll {
    pub updates: Vec<AgentUpdate>,
    pub relaunched: bool,
    pub sessions: Vec<RelaunchAllSession>,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RelaunchAllSession {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
}

impl Hub {
    fn relaunch_kind(
        &self,
        kind: SessionKind,
        update: bool,
        ids: &[String],
        now: bool,
    ) -> (Option<AgentUpdate>, Vec<RelaunchAllSession>) {
        let mut updated = (update && self.updates_for(kind, ids))
            .then(|| self.update_agent(kind))
            .flatten();
        let names: Vec<String> = self
            .relaunchable(&[kind], ids)
            .into_iter()
            .map(|s| s.name)
            .collect();
        if names.is_empty() {
            return (updated, Vec::new());
        }
        if let Some(failed) = updated.as_mut().filter(|u| !u.ok) {
            failed.kept = names;
            return (updated, Vec::new());
        }
        let cause = match updated.as_ref().filter(|u| u.before != u.after) {
            Some(u) => format!(
                "after the {} update to {}",
                kind.traits().label,
                u.after.as_deref().unwrap_or("a new version")
            ),
            None if ids.is_empty() => "on the operator's relaunch of every session".to_owned(),
            None => "on the operator's relaunch".to_owned(),
        };
        let sessions = self
            .relaunch_all(&[kind], ids, &cause, now)
            .into_iter()
            .map(|(name, held)| RelaunchAllSession { name, held })
            .collect();
        (updated, sessions)
    }

    fn updates_for(&self, kind: SessionKind, ids: &[String]) -> bool {
        (ids.is_empty() && kind.traits().expected) || !self.relaunchable(&[kind], ids).is_empty()
    }

    pub fn relaunch_every(
        &self,
        update: bool,
        (kinds, ids): (&[SessionKind], &[String]),
        now: bool,
    ) -> Result<RelaunchAll, super::HubError> {
        for id in ids {
            let record = self.store().session(id).cloned()?;
            let why = if !record.state.is_running() {
                "is not running: relaunch it in place instead"
            } else if !record.kind.is_agent() {
                "is a shell: only agent sessions relaunch at a safe point"
            } else if record.fallback_command.is_some() {
                "runs a plain shell (its agent did not resume): stop it and relaunch it in place"
            } else {
                continue;
            };
            return Err(crate::state::StateError::Conflict(format!(
                "session {} {why}",
                record.name
            ))
            .into());
        }
        let wanted: Vec<SessionKind> = SessionKind::agents()
            .filter(|kind| kinds.is_empty() || kinds.contains(kind))
            .collect();
        let done: Vec<(Option<AgentUpdate>, Vec<RelaunchAllSession>)> =
            std::thread::scope(|scope| {
                let running: Vec<_> = wanted
                    .iter()
                    .map(|kind| scope.spawn(|| self.relaunch_kind(*kind, update, ids, now)))
                    .collect();
                running
                    .into_iter()
                    .map(|one| {
                        one.join()
                            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                    })
                    .collect()
            });
        let (updates, sessions): (Vec<_>, Vec<_>) = done.into_iter().unzip();
        let updates: Vec<AgentUpdate> = updates.into_iter().flatten().collect();
        let sessions: Vec<RelaunchAllSession> = sessions.into_iter().flatten().collect();
        let mut message: Vec<String> = updates.iter().map(AgentUpdate::summary).collect();
        if sessions.is_empty() && updates.iter().any(|u| !u.ok) {
            return Ok(RelaunchAll {
                message: format!("{}; nothing relaunched", message.join("; ")),
                updates,
                relaunched: false,
                sessions,
            });
        }
        let held = sessions.iter().filter(|s| s.held.is_some()).count();
        let due = sessions.len() - held;
        let due_text = match due {
            1 => "1 session relaunches at its next safe point".to_owned(),
            n => format!("{n} sessions relaunch at their next safe point, one at a time"),
        };
        let held_text = match held {
            1 => "1 cannot be relaunched on its own".to_owned(),
            n => format!("{n} cannot be relaunched on their own"),
        };
        message.push(match (sessions.as_slice(), due, held) {
            ([], _, _) => "no running agent sessions to relaunch".to_owned(),
            ([one], _, _) => match &one.held {
                None => format!("{} relaunches at its next safe point", one.name),
                Some(why) => format!("{} cannot be relaunched on its own: {why}", one.name),
            },
            (_, _, 0) => due_text,
            (_, 0, _) => format!("{held} sessions cannot be relaunched on their own"),
            _ => format!("{due_text}; {held_text}"),
        });
        Ok(RelaunchAll {
            updates,
            relaunched: true,
            sessions,
            message: message.join("; "),
        })
    }
}

fn version_of(program: &std::path::Path, out: &std::path::Path) -> Option<String> {
    let (ok, output) = run_capped(program, &["--version"], out, VERSION_TIMEOUT).ok()?;
    if !ok {
        return None;
    }
    let (major, minor, patch) = output.lines().find_map(crate::agent::parse_version)?;
    Some(format!("{major}.{minor}.{patch}"))
}

fn run_capped(
    program: &std::path::Path,
    args: &[&str],
    out: &std::path::Path,
    timeout: Duration,
) -> Result<(bool, String), String> {
    let file = std::fs::File::create(out).map_err(|e| format!("cannot write its output: {e}"))?;
    let err_file = file
        .try_clone()
        .map_err(|e| format!("cannot write its output: {e}"))?;
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(file)
        .stderr(err_file)
        .spawn()
        .map_err(|e| format!("{} did not start: {e}", program.display()))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("timed out after {}s", timeout.as_secs()));
            }
            Err(e) => {
                let _ = child.kill();
                break Err(format!("lost: {e}"));
            }
        }
    };
    let bytes = std::fs::read(out).unwrap_or_default();
    let text = crate::pr::plain(&String::from_utf8_lossy(&bytes));
    let mut start = text.len().saturating_sub(UPDATE_TAIL);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = text[start..].trim().to_owned();
    match status {
        Ok(status) => Ok((status.success(), tail)),
        Err(why) if tail.is_empty() => Err(why),
        Err(why) => Err(format!("{why}: {tail}")),
    }
}

use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;

    fn stale(held: Option<&str>, hung_up: bool) -> Stale {
        Stale {
            since: Utc::now(),
            from: "0.6.0".into(),
            cause: None,
            now: false,
            mode: RelaunchMode::SafePoints,
            held: held.map(str::to_owned),
            hung_up_at: hung_up.then(Utc::now),
            gave_up: None,
            waits: None,
        }
    }

    #[test]
    fn the_note_says_whether_and_when_it_relaunches() {
        assert_eq!(
            stale_note(&stale(None, false)),
            "relaunch pending (at its next safe point)"
        );
        assert_eq!(stale_note(&stale(None, true)), "relaunching");
        assert_eq!(
            stale_note(&stale(Some("opted out"), false)),
            "relaunch pending (not automatic: opted out)"
        );
    }

    #[test]
    fn an_update_says_what_changed() {
        let update = |before: &str, after: &str, ok: bool, output: &str| AgentUpdate {
            kind: SessionKind::Claude,
            program: "/bin/claude".into(),
            before: Some(before.into()),
            after: Some(after.into()),
            ok,
            output: output.into(),
            kept: Vec::new(),
        };
        assert_eq!(
            update("2.1.3", "2.1.5", true, "").summary(),
            "Claude Code 2.1.3 -> 2.1.5"
        );
        assert_eq!(
            update("2.1.5", "2.1.5", true, "").summary(),
            "Claude Code already at 2.1.5"
        );
        assert_eq!(
            update("2.1.5", "2.1.5", false, "Checking\nno permission\n").summary(),
            "Claude Code update failed: no permission"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_capped_run_keeps_its_output_and_dies_at_its_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("agent");
        std::fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = slow ]; then sleep 5; fi\nprintf '\\033[1mv1.2\\033[0m\\n'\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = dir.path().join("out");
        assert_eq!(
            run_capped(&script, &["fast"], &out, Duration::from_secs(10)),
            Ok((false, "v1.2".to_owned()))
        );
        let slow = run_capped(&script, &["slow"], &out, Duration::from_millis(200));
        assert_eq!(slow, Err("timed out after 0s".to_owned()));
    }

    #[test]
    fn modes_parse_from_their_names_only() {
        for mode in RelaunchMode::ALL {
            assert_eq!(RelaunchMode::parse(mode.as_str()), Ok(mode));
        }
        assert_eq!(RelaunchMode::default(), RelaunchMode::SafePoints);
        assert!(RelaunchMode::parse("always").is_err());
    }
}
