use super::starts::{refused, running_agent, span, trimmed};
use super::{Hub, HubError, HubEvent, SessionView};
use crate::agent::{self, SessionKind};
use crate::git;
use crate::queue::{ItemState, QueueItem, SETTLE, SessionQueue, When};
use crate::state::{
    Actor, ApprovalWhy, DirtyNote, DroppedItem, EndMode, EndPhase, EndRecord, Ending, PendingEnd,
    PendingStart, ProcessNote, SessionRecord, SessionState, StartPolicy, StateError, Successor,
    WorktreeRequest, new_id, validate_name,
};
use crate::status::{AgentStatus, State};
use crate::telemetry::reduce::{WorkSource, WorkStatus};
use crate::telemetry::{Draft, What, now_ms};
use chrono::Utc;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub const DEFAULT_WAIT_MINUTES: u32 = 20;
pub const MAX_WAIT_MINUTES: u32 = 120;
const PROCESSES_NAMED: usize = 20;
const COMMAND_CHARS: usize = 120;
const PREVIEW_CHARS: usize = 100;
const WAKE_WINDOW_MS: i64 = 120_000;
const OPEN_TURN_QUIET_MS: i64 = 300_000;
pub const FORCE_REFUSED: &str = "force is operator only (pane menu or fw hub kill)";

#[derive(Debug, Clone)]
pub struct AgentEnd {
    pub to: String,
    pub mode: EndMode,
    pub final_prompt: Option<String>,
    pub wait_minutes: Option<u32>,
    pub close: Option<crate::close::CloseChoices>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AgentReplace {
    pub to: String,
    pub name: String,
    pub prompt: String,
    pub final_prompt: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub folder: Option<PathBuf>,
    pub worktree: Option<WorktreeRequest>,
    pub wait_minutes: Option<u32>,
    pub session: Option<crate::close::SessionChoice>,
}

pub const OPERATOR_OWNER: &str = "operator";

const HUB_ACTOR: &str = "hub (idle)";

fn alive(record: &SessionRecord) -> bool {
    record.state == SessionState::Running || record.state.is_restorable()
}

pub(crate) fn effective_owner(
    record: &SessionRecord,
    sessions: &[SessionRecord],
) -> Option<String> {
    if record.owner.as_deref() == Some(OPERATOR_OWNER) {
        return None;
    }
    let start = record.owner.clone().or_else(|| record.opened_by.clone())?;
    Some(controller(start, sessions))
}

pub(crate) fn is_top_level(record: &SessionRecord, sessions: &[SessionRecord]) -> bool {
    record.owner.as_deref() == Some(OPERATOR_OWNER)
        || (effective_owner(record, sessions).is_none()
            && !record.labels.contains_key(crate::labels::PARENT_HUB))
}

pub(crate) fn effective_parent(
    record: &SessionRecord,
    sessions: &[SessionRecord],
) -> Option<String> {
    if record.owner.as_deref() == Some(OPERATOR_OWNER) {
        return None;
    }
    let present = |id: &String| *id != record.id && sessions.iter().any(|s| s.id == *id);
    record
        .owner
        .clone()
        .map(|owner| controller(owner, sessions))
        .filter(present)
        .or_else(|| {
            record
                .opened_by
                .clone()
                .map(|opener| controller(opener, sessions))
                .filter(present)
        })
}

pub(crate) fn controller(start: String, sessions: &[SessionRecord]) -> String {
    let mut at = start;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(at.clone()) {
            return at;
        }
        let current = sessions.iter().find(|s| s.id == at);
        if current.is_some_and(alive) {
            return at;
        }
        let next = current
            .and_then(|s| s.ended.as_ref())
            .and_then(|e| e.successor.clone())
            .or_else(|| {
                sessions
                    .iter()
                    .filter(|s| s.continues.as_deref() == Some(at.as_str()))
                    .max_by_key(|s| s.created_at)
                    .map(|s| s.id.clone())
            });
        match next {
            Some(next) => at = next,
            None => return at,
        }
    }
}

fn wait_of(minutes: Option<u32>) -> Result<u32, HubError> {
    match minutes {
        None => Ok(DEFAULT_WAIT_MINUTES),
        Some(m) if (1..=MAX_WAIT_MINUTES).contains(&m) => Ok(m),
        Some(m) => Err(refused(format!(
            "wait_minutes {m} is outside 1..={MAX_WAIT_MINUTES}"
        ))),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((cut, _)) => format!("{}...", &flat[..cut]),
        None => flat,
    }
}

pub(crate) fn preview(item: &QueueItem) -> String {
    let body = match &item.from {
        Some(_) => item
            .text
            .split_once("\n\n")
            .map_or(item.text.as_str(), |(_, rest)| rest),
        None => item.text.as_str(),
    };
    let first = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    one_line(first, PREVIEW_CHARS)
}

pub(super) fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

fn command_of(pid: u32) -> String {
    let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|raw| {
            raw.split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|c| !c.is_empty())
        .or_else(|| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|c| c.trim().to_owned())
        })
        .unwrap_or_else(|| "?".to_owned());
    one_line(&argv, COMMAND_CHARS)
}

const ANCESTRY_MAX: usize = 64;

fn is_helper(
    pid: u32,
    leader: u32,
    kind: SessionKind,
    parent: &dyn Fn(u32) -> Option<u32>,
    command: &dyn Fn(u32) -> String,
) -> bool {
    let mut at = pid;
    for _ in 0..ANCESTRY_MAX {
        if at == leader {
            return true;
        }
        if agent::is_tool_shell(kind, &command(at)) {
            return false;
        }
        match parent(at) {
            Some(up) if up > 1 => at = up,
            _ => return false,
        }
    }
    false
}

fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

pub(in crate::hub) fn descendants(leader: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let parents: std::collections::HashMap<u32, u32> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, parent_of(pid)?)))
        .collect();
    let mut found = Vec::new();
    for &pid in parents.keys() {
        let mut at = pid;
        for _ in 0..ANCESTRY_MAX {
            match parents.get(&at) {
                Some(&up) if up == leader => {
                    found.push(pid);
                    break;
                }
                Some(&up) if up > 1 => at = up,
                _ => break,
            }
        }
    }
    found.sort_unstable();
    found
}

#[cfg(windows)]
fn hang_up_outside(pids: Vec<(u32, String)>) {
    for (pid, command) in &pids {
        if command_of(*pid) == *command {
            let _ = crate::sys::terminate(*pid);
        }
    }
}

#[cfg(unix)]
fn hang_up_outside(pids: Vec<(u32, String)>) {
    if pids.is_empty() {
        return;
    }
    let same = |pid: u32, command: &str| command_of(pid) == command;
    let signal = |pid: u32, sig: libc::c_int| {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: kill(2) has no memory-safety preconditions.
            unsafe { libc::kill(pid, sig) };
        }
    };
    for (pid, command) in &pids {
        if same(*pid, command) {
            signal(*pid, libc::SIGHUP);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("hub-end-reap".into())
        .spawn(move || {
            std::thread::sleep(super::KILL_GRACE);
            for (pid, command) in &pids {
                if same(*pid, command) {
                    signal(*pid, libc::SIGKILL);
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("fw hub: ending: cannot wait to kill what outlived its hangup: {e}");
    }
}

pub(super) fn work_of(killed: &[ProcessNote]) -> Vec<&ProcessNote> {
    killed.iter().filter(|p| !p.helper).collect()
}

pub(super) fn drops_off(end: &EndRecord) -> bool {
    end.kept == Some(false) && unkept_drops_off(end)
}

fn unkept_drops_off(end: &EndRecord) -> bool {
    (end.successor.is_some() || end.by.session().is_some()) && nothing_at_risk(end)
}

fn nothing_at_risk(end: &EndRecord) -> bool {
    let owned_on = |d: &DirtyNote| end.handed_on && d.unreadable.is_none();
    work_of(&end.killed).is_empty()
        && !end
            .dirty
            .as_ref()
            .is_some_and(|d| d.at_risk() && !owned_on(d))
        && !end.close.as_ref().is_some_and(super::close::close_failed)
}

pub(super) fn operator_end_drops_off(end: &EndRecord) -> bool {
    end.by == Actor::Operator
        && end.mode != EndMode::Force
        && end.kept == Some(false)
        && nothing_at_risk(end)
}

pub(super) fn exited_cleanly(record: &SessionRecord) -> bool {
    matches!(
        &record.state,
        SessionState::Exited { exit, .. } if exit.signal.is_none() && exit.code == Some(0)
    )
}

pub(super) fn legacy_drops_off(record: &SessionRecord, end: &EndRecord) -> bool {
    end.kept.is_none() && exited_cleanly(record) && unkept_drops_off(end)
}

fn helpers_text(killed: &[ProcessNote]) -> Option<String> {
    let helpers = killed.iter().filter(|p| p.helper).count();
    (helpers > 0).then(|| {
        format!(
            "{} of the agent's own (MCP servers and their tooling, which end with any session)",
            if helpers == 1 {
                "1 helper process".to_owned()
            } else {
                format!("{helpers} helper processes")
            }
        )
    })
}

fn processes_text(killed: &[&ProcessNote]) -> String {
    let mut named: Vec<String> = killed
        .iter()
        .take(PROCESSES_NAMED)
        .map(|p| format!("{} {}", p.pid, p.command))
        .collect();
    if killed.len() > PROCESSES_NAMED {
        named.push(format!("and {} more", killed.len() - PROCESSES_NAMED));
    }
    named.join("; ")
}

fn dirty_text(note: &DirtyNote) -> String {
    let mut what = Vec::new();
    if note.dirty > 0 {
        what.push(plural(note.dirty as usize, "uncommitted change"));
    }
    if note.untracked > 0 {
        what.push(plural(note.untracked as usize, "untracked file"));
    }
    if note.unmerged > 0 {
        let held = if note.elsewhere == 0 {
            String::new()
        } else if note.elsewhere >= note.unmerged {
            ", all on another branch".to_owned()
        } else {
            format!(", {} of them on another branch", note.elsewhere)
        };
        what.push(plural(note.unmerged as usize, "commit") + " not merged" + &held);
    }
    if let Some(why) = &note.unreadable {
        what.push(format!("work that could not be read ({why})"));
    }
    format!(
        "{}{} has {}",
        note.path.display(),
        note.branch
            .as_deref()
            .map_or_else(String::new, |b| format!(" (branch {b})")),
        what.join(", ")
    )
}

fn loss_text(killed: &[ProcessNote], dirty: Option<&DirtyNote>) -> String {
    let mut said = Vec::new();
    let work = work_of(killed);
    if !work.is_empty() {
        said.push(format!(
            "processes in its terminal that end with it: {}",
            processes_text(&work)
        ));
    }
    if let Some(note) = dirty {
        said.push(format!(
            "{}: ending never touches it, so a successor can pick it up",
            dirty_text(note)
        ));
    }
    let mut text = if said.is_empty() {
        "nothing I can see (a process that left the agent, reparented away from it, cannot be seen)"
            .to_owned()
    } else {
        said.join("; ")
    };
    if let Some(helpers) = helpers_text(killed) {
        text.push_str(&format!("; besides, {helpers}"));
    }
    text
}

impl Hub {
    pub(super) fn session_named(&self, to: &str) -> Result<SessionRecord, HubError> {
        let store = self.store();
        crate::script::find_by(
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
            .into()
        })
    }

    pub fn session_owner(&self, id: &str) -> Result<Option<String>, HubError> {
        let store = self.store();
        let record = store.session(id)?;
        Ok(effective_owner(record, store.sessions()))
    }

    pub fn session_role(&self, id: &str) -> Result<super::Role, HubError> {
        let Some(lead) = self.session_owner(id)? else {
            return Ok(super::Role::TopLevel);
        };
        let name = self.store().session(&lead).ok().map(|s| s.name.clone());
        Ok(super::Role::Worker { lead, name })
    }

    pub(crate) fn role_report(&self, report: &crate::report::Report) -> Result<String, String> {
        if self
            .board()
            .authenticate(&report.session, &report.secret)
            .is_none()
        {
            return Err(format!(
                "report secret does not match session {}",
                report.session
            ));
        }
        let role = self
            .session_role(&report.session)
            .map_err(|e| e.to_string())?;
        serde_json::to_string(&role).map_err(|e| e.to_string())
    }

    fn owner_words(&self, owner: Option<&str>, asker: &str) -> String {
        match owner {
            None => "the operator started it".to_owned(),
            Some(id) if id == asker => "it is yours".to_owned(),
            Some(id) => match self.store().session(id) {
                Ok(s) => format!("its owner is {} (id {})", s.name, s.id),
                Err(_) => format!("its owner was a removed session (id {id})"),
            },
        }
    }

    pub(super) fn session_name(&self, id: &str) -> String {
        self.store()
            .session(id)
            .map_or_else(|_| format!("a removed session ({id})"), |s| s.name.clone())
    }

    pub(super) fn tell(&self, id: &str, text: &str) {
        let record = self.store().session(id).cloned();
        if let Ok(record) = record {
            self.tell_starter(&record, text);
        }
    }

    fn record_both(&self, target: &str, by: Option<&str>, what: What, on_caller: What) {
        let now = now_ms();
        self.telemetry().record(target, vec![Draft::new(now, what)]);
        if let Some(by) = by.filter(|b| *b != target) {
            self.telemetry()
                .record(by, vec![Draft::new(now, on_caller)]);
        }
    }

    pub(super) fn end_losses(
        &self,
        record: &SessionRecord,
    ) -> (Vec<ProcessNote>, Option<DirtyNote>) {
        let killed = self.end_processes(record);
        (killed, self.work_left(record))
    }

    pub(super) fn work_left(&self, record: &SessionRecord) -> Option<DirtyNote> {
        match &record.worktree {
            Some(worktree) => Some(match git::removal_check(worktree) {
                Err(why) => DirtyNote {
                    path: worktree.path.clone(),
                    branch: Some(worktree.branch.clone()),
                    dirty: 0,
                    untracked: 0,
                    unmerged: 0,
                    elsewhere: 0,
                    shared: false,
                    unreadable: Some(why),
                },
                Ok(c) => {
                    let repo = if worktree.repo.is_dir() {
                        &worktree.repo
                    } else {
                        &worktree.path
                    };
                    let alone = if c.unmerged > 0 {
                        git::uncontained(repo, &c.branch, &c.base).unwrap_or(c.unmerged)
                    } else {
                        0
                    };
                    DirtyNote {
                        path: c.path,
                        branch: Some(c.branch),
                        dirty: c.dirty,
                        untracked: c.untracked,
                        unmerged: c.unmerged,
                        elsewhere: c.unmerged.saturating_sub(alone),
                        shared: false,
                        unreadable: None,
                    }
                }
            }),
            None if matches!(record.cwd.try_exists(), Ok(false)) => None,
            None => {
                let left = |branch, dirty, untracked, unreadable| DirtyNote {
                    path: record.cwd.clone(),
                    branch,
                    dirty,
                    untracked,
                    unmerged: 0,
                    elsewhere: 0,
                    shared: record.opened_by.is_some()
                        && record.owner.as_deref() != Some(OPERATOR_OWNER),
                    unreadable,
                };
                match git::status(&record.cwd, None) {
                    Ok(s) => Some(left(s.branch, s.dirty, s.untracked, None)),
                    Err(why) => git::in_checkout(&record.cwd).then(|| left(None, 0, 0, Some(why))),
                }
            }
        }
        .filter(|n| n.unreadable.is_some() || n.dirty + n.untracked + n.unmerged > 0)
    }

    pub(super) fn end_processes(&self, record: &SessionRecord) -> Vec<ProcessNote> {
        self.live_session(&record.id)
            .map(|pty| {
                let leader = pty.pid();
                let full = |pid: u32| {
                    std::fs::read(format!("/proc/{pid}/cmdline"))
                        .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
                        .unwrap_or_default()
                };
                let mut pids = pty.session_processes();
                if let Some(leader) = leader {
                    pids.extend(descendants(leader));
                }
                pids.sort_unstable();
                pids.dedup();
                pids.into_iter()
                    .filter(|p| Some(*p) != leader)
                    .map(|pid| ProcessNote {
                        pid,
                        command: command_of(pid),
                        helper: leader
                            .is_some_and(|l| is_helper(pid, l, record.kind, &parent_of, &full)),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn work_running(&self, record: &SessionRecord) -> Option<String> {
        let processes = self.end_processes(record);
        let work = work_of(&processes);
        work.first()?;
        let wrapper = |command: &str| command.contains("/shell-snapshots/");
        let first = work
            .iter()
            .find(|p| !wrapper(&p.command))
            .or_else(|| work.first())?;
        let named = format!("{} {}", first.pid, one_line(&first.command, 60));
        Some(match work.len() {
            1 => format!("a process it started still runs: {named}"),
            n => format!("{n} processes it started still run: {named}, ..."),
        })
    }

    fn check_end(from: &SessionRecord, target: &SessionRecord) -> Result<(), HubError> {
        if !from.runs_agent() {
            return Err(refused(format!(
                "{} is not an agent session: only an agent ends sessions this way",
                from.name
            )));
        }
        if !target.runs_agent() || target.state != SessionState::Running {
            return Err(refused(format!(
                "{} is not a running agent session",
                target.name
            )));
        }
        if let Some(ending) = &target.ending {
            return Err(StateError::Conflict(format!(
                "{} is ending already (request {})",
                target.name, ending.id
            ))
            .into());
        }
        Ok(())
    }

    pub(super) fn open_ask(&self, target: &SessionRecord) -> Option<String> {
        self.declared_ask(target)
            .map(|hold| Self::ask_headline(&hold))
    }

    pub(super) fn ask_left_open(&self, record: &SessionRecord) -> bool {
        self.telemetry()
            .detail(None, &record.id)
            .is_some_and(|detail| {
                let snap = detail.snapshot;
                snap.continued_by.is_none()
                    && snap
                        .ask
                        .as_ref()
                        .or(snap.unanswered.as_ref())
                        .is_some_and(|ask| {
                            ask.source == "declared"
                                && ask.kind != crate::telemetry::event::AskKind::Handoff
                        })
            })
    }

    fn declared_ask(&self, target: &SessionRecord) -> Option<crate::holds::Hold> {
        let snap = self.telemetry().snapshot(&target.id)?;
        if snap.ask.as_ref()?.source != "declared" {
            return None;
        }
        self.ask_hold(target)
    }

    fn ask_headline(hold: &crate::holds::Hold) -> String {
        let first = hold
            .question
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        one_line(first, PREVIEW_CHARS)
    }

    fn refuse_asking(&self, target: &SessionRecord) -> Result<(), HubError> {
        match self.open_ask(target) {
            Some(headline) => Err(refused(format!(
                "{name} is waiting on the operator, who has not answered its ask: \"{headline}\". \
                 Do not end it under them: message_session {name} instead, or wait with watch \
                 session={name} state=done",
                name = target.name
            ))),
            None => Ok(()),
        }
    }

    fn final_text(by: &SessionRecord, end: &str, prompt: &str) -> Result<String, HubError> {
        let from = crate::agent_handoff::header(
            &crate::agent_handoff::Provenance {
                session_id: by.id.clone(),
                session: by.name.clone(),
                kind: by.kind,
                branch: by.worktree.as_ref().map(|w| w.branch.clone()),
                machine: None,
            },
            by.cwd.file_name().and_then(|n| n.to_str()),
            "a message from that agent session",
        );
        Ok(crate::queue::validate_text(&format!(
            "{from}\n\nThis is your final prompt: once this turn is over and nothing runs, the \
             flywheel hub ends this session (end request {end}). Wrap up as it asks; do not start \
             new work.\n\n{}",
            prompt.trim()
        ))?)
    }

    pub fn agent_end(self: &Arc<Self>, caller: &str, end: AgentEnd) -> Result<String, HubError> {
        let from = self.store().session(caller)?.clone();
        let target = self.session_named(&end.to)?;
        Self::check_end(&from, &target)?;
        let own = target.id == from.id;
        if end.dry_run {
            let list = self.close_checklist(&target.id)?;
            return Ok(format!(
                "Close checklist for {} (nothing ended):\n{}\nTo end it with cleanups, call \
                 end_session again with close (worktree remove, build clean, report).",
                target.name,
                list.text()
            ));
        }
        if !own {
            self.refuse_asking(&target)?;
        }
        let close = self.close_choices(&target, end.close)?;
        let final_prompt = trimmed(end.final_prompt.as_deref());
        let mode = match end.mode {
            EndMode::Graceful if own && final_prompt.is_some() => {
                return Err(refused(
                    "you are ending yourself: no final_prompt; use mode at_rest and finish this \
                     turn",
                ));
            }
            EndMode::Graceful if own => EndMode::AtRest,
            mode => mode,
        };
        match mode {
            EndMode::Force => return Err(refused(FORCE_REFUSED)),
            EndMode::Graceful if final_prompt.is_none() => {
                return Err(refused(
                    "a graceful end needs final_prompt: its last prompt (wrap up, commit, \
                     report); or use mode at_rest",
                ));
            }
            EndMode::AtRest if final_prompt.is_some() => {
                return Err(refused(
                    "at_rest takes no final_prompt: use mode graceful to send one",
                ));
            }
            _ => {}
        }
        let wait = wait_of(end.wait_minutes)?;
        self.begin_end(
            &target,
            &from,
            mode,
            final_prompt.as_deref(),
            wait,
            None,
            close,
            None,
        )
    }

    pub fn agent_replace(
        self: &Arc<Self>,
        caller: &str,
        replace: AgentReplace,
    ) -> Result<String, HubError> {
        let from = self.store().session(caller)?.clone();
        let target = self.session_named(&replace.to)?;
        Self::check_end(&from, &target)?;
        let own = target.id == from.id;
        if !own {
            self.refuse_asking(&target)?;
        }
        let final_prompt = trimmed(Some(&replace.final_prompt));
        let (mode, final_prompt) = match final_prompt {
            Some(_) if own => {
                return Err(refused(
                    "you are replacing yourself: no final_prompt; finish this turn and your \
                     successor starts",
                ));
            }
            None if own => (EndMode::AtRest, None),
            Some(p) => (EndMode::Graceful, Some(p)),
            None => {
                return Err(refused(
                    "give final_prompt: the old session's last prompt (wrap up, commit, report)",
                ));
            }
        };
        let name = trimmed(Some(&replace.name))
            .ok_or_else(|| refused("give the new session a short name"))?;
        let name = validate_name(&name)?;
        let prompt = crate::agent::validate_prompt(Some(&replace.prompt))
            .map_err(StateError::Invalid)?
            .ok_or_else(|| refused("give the new session's whole first prompt"))?;
        let workspace = self.workspace(&target.workspace_id)?;
        let folder = replace
            .folder
            .as_deref()
            .map(|f| match self.tracked_worktree(&workspace, f) {
                Some(w) => Ok(w.path),
                None => self.workspace_folder(&workspace, f),
            })
            .transpose()?;
        let worktree = match replace.worktree {
            Some(w) => Some(WorktreeRequest {
                task: trimmed(Some(&w.task))
                    .ok_or_else(|| refused("a worktree needs a task name"))?,
                base: trimmed(w.base.as_deref()),
                at: None,
            }),
            None => None,
        };
        let wait = wait_of(replace.wait_minutes)?;
        let close = replace.session.map(|session| crate::close::CloseChoices {
            session: Some(session),
            ..Default::default()
        });
        let policy = self.start_policy(&from);
        if policy == StartPolicy::Off {
            return Err(refused(format!(
                "starting sessions is off for {} (its start-sessions setting, or hub.toml \
                 agent_starts.policy): a replacement starts one; ask the operator",
                from.name
            )));
        }
        self.check_start_limits(&from.id)?;
        let choice = self.choose_agent(
            &target,
            from.kind,
            &super::Wanted {
                agent: replace.agent.as_deref(),
                model: replace.model.as_deref(),
                account: None,
            },
        )?;
        self.agent_program(choice.kind)?;
        let note = choice.note.map_or_else(String::new, |n| format!(" {n}"));
        let successor = Successor {
            name,
            kind: (choice.kind != target.kind).then_some(choice.kind),
            model: trimmed(replace.model.as_deref()),
            prompt,
            folder,
            worktree,
            auto: None,
        };
        let mut pending = successor_start(&target, &successor);
        self.resolve_in_worktree(&mut pending)?;
        self.start_request(&target, &pending)?;
        if policy == StartPolicy::Ask {
            let owner = self.session_owner(&target.id)?;
            return self
                .ask_end(
                    &from,
                    &target,
                    PendingEnd {
                        id: new_id(),
                        target: target.id.clone(),
                        mode,
                        final_prompt,
                        wait_minutes: Some(wait),
                        replace: Some(successor),
                        why: ApprovalWhy::StartPolicyAsk,
                        created_at: Utc::now(),
                        close: close.clone(),
                    },
                    owner.as_deref(),
                )
                .map(|said| said + &note);
        }
        self.begin_end(
            &target,
            &from,
            mode,
            final_prompt.as_deref(),
            wait,
            Some(successor),
            close,
            None,
        )
        .map(|said| said + &note)
    }

    fn ask_end(
        &self,
        from: &SessionRecord,
        target: &SessionRecord,
        pending: PendingEnd,
        owner: Option<&str>,
    ) -> Result<String, HubError> {
        let why = match pending.why {
            ApprovalWhy::NotOwner => format!(
                "{} is not yours to end ({})",
                target.name,
                self.owner_words(owner, &from.id)
            ),
            ApprovalWhy::StartPolicyAsk => {
                "your start-sessions setting asks the operator before you start a session"
                    .to_owned()
            }
            ApprovalWhy::Both => format!(
                "{} is not yours to end ({}), and your start-sessions setting asks the operator \
                 before you start a session",
                target.name,
                self.owner_words(owner, &from.id)
            ),
        };
        let id = pending.id.clone();
        let kind = request_kind(&pending);
        let (killed, dirty) = self.end_losses(target);
        self.store().add_end_request(&from.id, pending)?;
        self.emit(HubEvent::Sessions);
        Ok(format!(
            "Waiting for the operator's approval ({kind} request {id}): {why}. You get a message \
             when they approve or decline it. Keep working. If it goes ahead, what I can see \
             would be lost: {}.",
            loss_text(&killed, dirty.as_ref())
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin_end(
        &self,
        target: &SessionRecord,
        by: &SessionRecord,
        mode: EndMode,
        final_prompt: Option<&str>,
        wait: u32,
        replace: Option<Successor>,
        close: Option<crate::close::CloseChoices>,
        idle_close: Option<u64>,
    ) -> Result<String, HubError> {
        let id = new_id();
        let now = Utc::now();
        let final_text = final_prompt
            .map(|p| Self::final_text(by, &id, p))
            .transpose()?;
        let (killed, dirty) = self.end_losses(target);
        let replacing = replace.as_ref().map(|s| s.name.clone());
        let owner = self.session_owner(&target.id)?;
        let (dropped, paused) = {
            let mut store = self.store();
            let current = store.session(&target.id)?.clone();
            if let Some(ending) = &current.ending {
                return Err(StateError::Conflict(format!(
                    "{} is ending already (request {})",
                    current.name, ending.id
                ))
                .into());
            }
            let by_id = by.id.clone();
            let (held, final_item, paused) = store.update_queue(&target.id, |q| {
                let held: Vec<QueueItem> = q
                    .items
                    .iter()
                    .filter(|i| matches!(i.state, ItemState::Pending))
                    .cloned()
                    .collect();
                q.items.retain(|i| !matches!(i.state, ItemState::Pending));
                let final_item = final_text.map(|text| {
                    let item = QueueItem {
                        id: new_id(),
                        text,
                        when: When::Done,
                        added_at: now,
                        blocked_at: None,
                        from: Some(by_id),
                        priority: true,
                        watch: None,
                        topic: None,
                        state: ItemState::Pending,
                    };
                    let id = item.id.clone();
                    q.insert_pending(item);
                    id
                });
                (held, final_item, q.paused)
            })?;
            let dropped: Vec<DroppedItem> = held
                .iter()
                .map(|i| DroppedItem {
                    id: i.id.clone(),
                    from: i.from.clone(),
                    preview: preview(i),
                })
                .collect();
            let ending = Ending {
                id: id.clone(),
                by: Actor::Session(by.id.clone()),
                mode,
                final_item: final_item.clone(),
                final_at: None,
                phase: if final_item.is_some() {
                    EndPhase::AwaitFinal
                } else {
                    EndPhase::Settling
                },
                deadline: now + chrono::Duration::minutes(i64::from(wait)),
                dropped: dropped.clone(),
                held: held.clone(),
                replace,
                successor: None,
                requested_at: now,
                close,
                idle_close,
            };
            if let Err(e) = store.update_session(&target.id, |r| r.ending = Some(ending)) {
                let _ = store.update_queue(&target.id, |q| {
                    q.items.retain(|i| Some(&i.id) != final_item.as_ref());
                    for item in held {
                        q.insert_pending(item);
                    }
                });
                return Err(e.into());
            }
            (dropped, paused)
        };
        eprintln!(
            "fw hub: session {}: ending ({}, request {id}, by {})",
            target.id,
            mode.as_str(),
            if idle_close.is_some() {
                "the hub: finished and idle"
            } else {
                by.name.as_str()
            }
        );
        self.queue_changed();
        let by_tag = if idle_close.is_some() {
            HUB_ACTOR.to_owned()
        } else {
            by.id.clone()
        };
        let requested = |target_id: Option<String>| What::EndRequested {
            by: by_tag.clone(),
            mode: mode.as_str().to_owned(),
            dropped: u32::try_from(dropped.len()).unwrap_or(u32::MAX),
            target: target_id,
        };
        self.record_both(
            &target.id,
            Some(by.id.as_str()).filter(|_| idle_close.is_none()),
            requested(None),
            requested(Some(target.id.clone())),
        );
        self.tell_owner(
            owner.as_deref(),
            by,
            &target.id,
            &match &replacing {
                Some(name) if by.id == target.id => format!("is replacing itself with {name}"),
                Some(name) => format!(
                    "is replacing {} (id {}) with {name}",
                    target.name, target.id
                ),
                None if by.id == target.id => "is ending itself".to_owned(),
                None => format!("is ending {} (id {})", target.name, target.id),
            },
        );
        for item in &dropped {
            if let Some(sender) = item.from.as_deref().filter(|s| *s != by.id) {
                self.tell(
                    sender,
                    &format!(
                        "From the flywheel hub: your message {} queued for {} was set aside: {} is \
                         ending (asked by {}). It is delivered after all if the end is called off; \
                         else {}.",
                        item.id,
                        target.name,
                        target.name,
                        by.name,
                        match &replacing {
                            Some(name) => format!("it goes to {name}, its successor"),
                            None => "it is dropped".to_owned(),
                        }
                    ),
                );
            }
        }
        let mut said = vec![match &replacing {
            Some(name) if by.id == target.id => format!(
                "Replacing yourself with {name}: scheduled, request {id}. Finish this turn now and \
                 start nothing new; once it is over and nothing runs, {name} starts (your owner, \
                 children, watches, rulings, and saved state pass to it), then this session ends."
            ),
            Some(name) => format!(
                "Replacing {} (id {}) with {name}: scheduled, request {id}. Its final prompt goes \
                 at its next turn boundary; once that turn is over and nothing runs, {name} \
                 starts, then {} ends.",
                target.name, target.id, target.name
            ),
            None if by.id == target.id => format!(
                "Ending yourself: scheduled, request {id}. Finish this turn now and start nothing \
                 new; once it is over and no tool call, subagent, or background command runs, \
                 this session ends{}.",
                owner.as_deref().map_or_else(String::new, |o| format!(
                    " ({} is told only if it goes otherwise)",
                    self.session_name(o)
                ))
            ),
            None if mode == EndMode::AtRest => format!(
                "Ending {} (id {}): scheduled, request {id}. It ends at its next rest, once no \
                 tool call or subagent runs.",
                target.name, target.id
            ),
            None => format!(
                "Ending {} (id {}): scheduled, request {id}. Its final prompt goes at its next \
                 turn boundary; once that turn is over and nothing runs, it ends.",
                target.name, target.id
            ),
        }];
        said.push(if by.id == target.id {
            format!("If that has not happened in {wait} minutes, the end is called off and you hear why.")
        } else {
            format!(
                "If that has not happened in {wait} minutes, nothing changes. An end that goes \
                 as asked sends no message; you hear only if it goes otherwise."
            )
        });
        if paused && final_prompt.is_some() {
            said.push(
                "Its queue is paused: the final prompt goes when the operator resumes it."
                    .to_owned(),
            );
        }
        if !dropped.is_empty() {
            let listed: Vec<String> = dropped
                .iter()
                .map(|d| {
                    let sender = match &d.from {
                        Some(f) if *f == by.id => "you".to_owned(),
                        Some(f) => self.session_name(f),
                        None => "the operator".to_owned(),
                    };
                    format!("{} from {sender}: {}", d.id, d.preview)
                })
                .collect();
            said.push(format!(
                "Set aside {} it had queued ({}back if the end is called off): {}.",
                plural(dropped.len(), "message"),
                if replacing.is_some() {
                    "passed to the successor once it starts, "
                } else {
                    ""
                },
                listed.join("; ")
            ));
        }
        said.push(format!(
            "What I can see would be lost: {}.",
            loss_text(&killed, dirty.as_ref())
        ));
        Ok(said.join(" "))
    }

    fn tell_owner(&self, owner: Option<&str>, by: &SessionRecord, target: &str, did: &str) {
        let Some(owner) = owner.filter(|o| *o != by.id && *o != target) else {
            return;
        };
        let runs = self.store().session(owner).is_ok_and(running_agent);
        if runs {
            self.tell(
                owner,
                &format!(
                    "From the flywheel hub: {} (id {}) {did}, one of your sessions.",
                    by.name, by.id
                ),
            );
        }
    }

    fn refuse_loop(&self, target: &SessionRecord, next: &SessionRecord) -> Result<(), HubError> {
        if next.id == target.id {
            return Err(refused("a session cannot own itself"));
        }
        let store = self.store();
        let sessions = store.sessions();
        let mut at = Some(next.id.clone());
        let mut seen = HashSet::new();
        while let Some(here) = at {
            if here == target.id {
                return Err(refused(format!(
                    "{} is under {} already: that would be a loop",
                    next.name, target.name
                )));
            }
            if !seen.insert(here.clone()) {
                break;
            }
            at = sessions
                .iter()
                .find(|s| s.id == here)
                .and_then(|s| effective_parent(s, sessions));
        }
        Ok(())
    }

    pub fn give_session(
        &self,
        caller: &str,
        to: &str,
        new_owner: &str,
    ) -> Result<String, HubError> {
        let from = self.store().session(caller)?.clone();
        if !from.runs_agent() {
            return Err(refused(format!("{} is not an agent session", from.name)));
        }
        let target = self.session_named(to)?;
        let owner = self.session_owner(&target.id)?;
        let to_operator = new_owner.trim() == OPERATOR_OWNER;
        let next = if to_operator {
            if target.owner.as_deref() == Some(OPERATOR_OWNER) {
                return Err(refused(format!(
                    "{} is the operator's already",
                    target.name
                )));
            }
            None
        } else {
            let next = self.session_named(new_owner)?;
            if next.id == target.id {
                return Err(refused("a session cannot own itself"));
            }
            if owner.as_deref() == Some(next.id.as_str()) {
                return Err(refused(format!(
                    "{} is {}'s already",
                    target.name,
                    if next.id == caller {
                        "yours"
                    } else {
                        next.name.as_str()
                    }
                )));
            }
            if !running_agent(&next) {
                return Err(refused(format!(
                    "{} is not a running agent session",
                    next.name
                )));
            }
            self.refuse_loop(&target, &next)?;
            Some(next)
        };
        let previous = target.owner.clone();
        let next_owner = next
            .as_ref()
            .map_or_else(|| OPERATOR_OWNER.to_owned(), |n| n.id.clone());
        let stored = next_owner.clone();
        self.store()
            .update_session(&target.id, |r| r.owner = Some(stored))?;
        self.refresh_parents();
        self.emit(HubEvent::Sessions);
        self.telemetry().record(
            &target.id,
            vec![Draft::new(
                now_ms(),
                What::OwnerChanged {
                    from: previous.or(owner.clone()),
                    to: next_owner,
                    by: caller.to_owned(),
                },
            )],
        );
        let given_to = next.as_ref().map_or("the operator", |n| n.name.as_str());
        self.tell_owner(
            owner.as_deref(),
            &from,
            &target.id,
            &format!("gave {} (id {}) to {given_to}", target.name, target.id),
        );
        match next {
            Some(next) => {
                if next.id != caller {
                    self.tell(
                        &next.id,
                        &format!(
                            "From the flywheel hub: {} (id {}) gave you control of {} (id {}). \
                             Its report (its closing message) reaches you through your children \
                             watch; you may end or replace it (end_session, replace_session), or \
                             give it on (give_session); check on it with session_status.",
                            from.name, from.id, target.name, target.id
                        ),
                    );
                }
                self.ensure_children_watch(&next.id);
                Ok(format!(
                    "{} (id {}) is now {}'s: its report goes to it.",
                    target.name, target.id, next.name
                ))
            }
            None => Ok(format!(
                "{} (id {}) is now the operator's: a top-level session; its report goes to the \
                 operator's board.",
                target.name, target.id
            )),
        }
    }

    pub fn set_owner(&self, id: &str, owner: Option<&str>) -> Result<SessionView, HubError> {
        let target = self.store().session(id)?.clone();
        let wanted = owner.map(str::trim).filter(|o| !o.is_empty());
        let to_operator = wanted == Some(OPERATOR_OWNER);
        let next = match wanted.filter(|_| !to_operator) {
            None => None,
            Some(wanted) => {
                let next = self.session_named(wanted)?;
                if !running_agent(&next) && next.id != target.id {
                    return Err(refused(format!(
                        "{} is not a running agent session",
                        next.name
                    )));
                }
                self.refuse_loop(&target, &next)?;
                Some(next)
            }
        };
        let previous = target.owner.clone();
        let next_id = match &next {
            Some(n) => Some(n.id.clone()),
            None if to_operator => Some(OPERATOR_OWNER.to_owned()),
            None => None,
        };
        self.store()
            .update_session(&target.id, |r| r.owner = next_id)?;
        self.refresh_parents();
        self.emit(HubEvent::Sessions);
        let now_under = {
            let store = self.store();
            store
                .session(&target.id)
                .ok()
                .and_then(|r| effective_owner(r, store.sessions()))
        };
        self.telemetry().record(
            &target.id,
            vec![Draft::new(
                now_ms(),
                What::OwnerChanged {
                    from: previous,
                    to: now_under.clone().unwrap_or_else(|| {
                        if to_operator {
                            OPERATOR_OWNER.to_owned()
                        } else {
                            String::new()
                        }
                    }),
                    by: "operator".to_owned(),
                },
            )],
        );
        if let Some(next) = &next {
            self.tell(
                &next.id,
                &format!(
                    "From the flywheel hub: the operator put {} (id {}) under you. Its report \
                     (its closing message) reaches you through your children watch; you may \
                     end, replace, or give it; check on it with session_status.",
                    target.name, target.id
                ),
            );
            self.ensure_children_watch(&next.id);
        }
        self.session(&target.id)
    }

    pub fn approve_end(self: &Arc<Self>, id: &str, end: &str) -> Result<SessionView, HubError> {
        let from = self.store().session(id)?.clone();
        let pending = from
            .end_requests
            .iter()
            .find(|e| e.id == end)
            .cloned()
            .ok_or_else(|| {
                StateError::NotFound(format!("{} has no pending end {end}", from.name))
            })?;
        let taken = self.store().remove_end_request(id, end)?;
        let found = self.store().session(&pending.target).cloned();
        let target = match found {
            Ok(target) => target,
            Err(_) => {
                self.emit(HubEvent::Sessions);
                self.tell(
                    &from.id,
                    &format!(
                        "From the flywheel hub: your {} request {end} is dropped: its session \
                         was removed.",
                        request_kind(&pending)
                    ),
                );
                return Err(StateError::NotFound(format!(
                    "the session end request {end} names (it was removed)"
                ))
                .into());
            }
        };
        let started = (|| {
            if target.state != SessionState::Running {
                return Err(refused(format!("{} is not running", target.name)));
            }
            if let Some(ending) = &target.ending {
                return Err(StateError::Conflict(format!(
                    "{} is ending already (request {})",
                    target.name, ending.id
                ))
                .into());
            }
            if pending.replace.is_some() {
                self.check_start_limits(&from.id)?;
            }
            self.begin_end(
                &target,
                &from,
                pending.mode,
                pending.final_prompt.as_deref(),
                pending.wait_minutes.unwrap_or(DEFAULT_WAIT_MINUTES),
                pending.replace.clone(),
                pending.close.clone(),
                None,
            )
        })();
        match started {
            Ok(said) => {
                let record = self.store().session(&target.id)?.clone();
                self.emit(HubEvent::Sessions);
                self.record_decision(super::holds::approval_decision(
                    super::holds::end_hold(&from, &taken, &target.name),
                    "approved",
                ));
                self.tell(
                    &from.id,
                    &format!(
                        "From the flywheel hub: the operator approved your {} request {end}. {said}",
                        request_kind(&pending)
                    ),
                );
                Ok(self.view(record))
            }
            Err(failed) => {
                let _ = self.store().add_end_request(id, taken);
                self.emit(HubEvent::Sessions);
                Err(failed)
            }
        }
    }

    pub fn decline_end(&self, id: &str, end: &str) -> Result<(), HubError> {
        let removed = self.store().remove_end_request(id, end)?;
        self.emit(HubEvent::Sessions);
        let name = self.session_name(&removed.target);
        let from = self.store().session(id).cloned();
        if let Ok(from) = from {
            self.record_decision(super::holds::approval_decision(
                super::holds::end_hold(&from, &removed, &name),
                "declined",
            ));
        }
        self.tell(
            id,
            &format!(
                "From the flywheel hub: the operator declined your {} request {end}; {name} keeps \
                 running{}.",
                request_kind(&removed),
                if removed.replace.is_some() {
                    " and its replacement was not started"
                } else {
                    ""
                }
            ),
        );
        Ok(())
    }

    pub fn cancel_ending(&self, id: &str) -> Result<SessionView, HubError> {
        let record = self.store().session(id)?.clone();
        if record.ending.is_none() {
            return Err(
                StateError::NotFound(format!("an end of {} in progress", record.name)).into(),
            );
        }
        self.call_off(&record, "the operator called it off");
        let record = self.store().session(id)?.clone();
        Ok(self.view(record))
    }

    pub(super) fn hang_up_with_its_work(
        &self,
        record: &SessionRecord,
        killed: &[ProcessNote],
    ) -> Result<(), HubError> {
        let inside: Vec<u32> = self
            .live_session(&record.id)
            .map(|pty| pty.session_processes())
            .unwrap_or_default();
        let outside: Vec<(u32, String)> = killed
            .iter()
            .filter(|p| !inside.contains(&p.pid))
            .map(|p| (p.pid, p.command.clone()))
            .collect();
        self.kill_session(&record.id)?;
        hang_up_outside(outside);
        Ok(())
    }

    pub fn operator_kill(&self, id: &str) -> Result<(), HubError> {
        let record = self.store().session(id)?.clone();
        let (killed, dirty) = self.end_losses(&record);
        self.note_ending(id, &Actor::Operator);
        self.hang_up_with_its_work(&record, &killed)?;
        let end = EndRecord {
            by: Actor::Operator,
            at: Utc::now(),
            mode: EndMode::Force,
            killed,
            dirty,
            successor: None,
            by_name: None,
            successor_name: None,
            close: None,
            kept: Some(false),
            handed_on: false,
        };
        let ending = record.ending.clone();
        let saved = end.clone();
        if let Err(e) = self.store().update_session(id, |r| {
            r.ending = None;
            r.ended = Some(saved);
        }) {
            eprintln!("fw hub: session {id}: killed, but how is not recorded: {e}");
        }
        self.emit(HubEvent::Sessions);
        self.telemetry()
            .record(id, vec![Draft::new(now_ms(), ended_event(&end, None))]);
        if let Some(ending) = ending
            && let Some(by) = self.end_notice_to(&record, &ending)
        {
            self.tell(
                &by,
                &format!(
                    "From the flywheel hub: the operator killed {} (id {}) while end request {} \
                     was in progress{}.",
                    record.name,
                    record.id,
                    ending.id,
                    if ending.replace.is_some() && ending.successor.is_none() {
                        "; its replacement was not started"
                    } else {
                        ""
                    }
                ),
            );
        }
        Ok(())
    }

    pub(crate) fn endings_tick(self: &Arc<Self>) -> bool {
        let ending: Vec<SessionRecord> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.ending.is_some())
            .cloned()
            .collect();
        for record in &ending {
            self.drive_end(record);
        }
        !ending.is_empty()
    }

    pub(crate) fn idle_close_tick(self: &Arc<Self>) {
        let Some(after) = self.tunables().agent_starts.close_idle_after else {
            return;
        };
        let spared = match self.specs.open_spec_sessions() {
            Ok(spared) => spared,
            Err(e) => {
                eprintln!("fw hub: idle close: skipped, open specs unreadable: {e}");
                return;
            }
        };
        let candidates: Vec<(SessionRecord, SessionRecord)> = {
            let store = self.store();
            let sessions = store.sessions();
            sessions
                .iter()
                .filter(|s| {
                    running_agent(s)
                        && s.ending.is_none()
                        && s.opened_by.is_some()
                        && s.start_requests.is_empty()
                        && !spared.contains(&s.id)
                })
                .filter_map(|s| {
                    let owner = effective_owner(s, sessions)?;
                    let owner = sessions
                        .iter()
                        .find(|o| o.id == owner && o.id != s.id && o.runs_agent())?;
                    Some((s.clone(), owner.clone()))
                })
                .filter(|(s, _)| {
                    !sessions.iter().any(|c| {
                        c.id != s.id
                            && running_agent(c)
                            && effective_owner(c, sessions).as_deref() == Some(s.id.as_str())
                    })
                })
                .collect()
        };
        let now = Utc::now();
        for (record, owner) in candidates {
            let Some(status) = self.agent_status(&record.id) else {
                continue;
            };
            if !matches!(status.state, State::Done | State::Idle)
                || (now - status.since).to_std().unwrap_or_default() < after
                || self.remote_running(&record) > 0
            {
                continue;
            }
            let queued = self
                .store()
                .queue(&record.id)
                .is_some_and(|q| q.head().is_some());
            let waits = self
                .store()
                .watches()
                .iter()
                .any(|w| w.owner == record.id && w.filter.children.is_none());
            if queued
                || waits
                || !self.leases_of(&record.id).leases.is_empty()
                || self.at_rest(&record, true).is_err()
            {
                continue;
            }
            let close = (record.opened_by.as_deref() == Some(owner.id.as_str())).then(|| {
                crate::close::CloseChoices {
                    session: Some(crate::close::SessionChoice::Remove),
                    ..Default::default()
                }
            });
            let started = self.close_choices(&record, close).and_then(|close| {
                self.begin_end(
                    &record,
                    &owner,
                    EndMode::AtRest,
                    None,
                    DEFAULT_WAIT_MINUTES,
                    None,
                    close,
                    Some(after.as_secs()),
                )
            });
            match started {
                Ok(_) => eprintln!(
                    "fw hub: session {}: finished and idle {}: the hub ends it (its owner: {})",
                    record.id,
                    crate::share::format_ttl(after),
                    owner.name
                ),
                Err(e) => eprintln!("fw hub: session {}: idle close: {e}", record.id),
            }
        }
    }

    fn end_notice_to(&self, record: &SessionRecord, ending: &Ending) -> Option<String> {
        match ending.by.session() {
            Some(by) if by == record.id => self.session_owner(&record.id).ok().flatten(),
            by => by.map(str::to_owned),
        }
    }

    fn set_ending(&self, id: &str, edit: impl FnOnce(&mut Ending)) {
        let saved = self.store().update_session(id, |r| {
            if let Some(ending) = r.ending.as_mut() {
                edit(ending);
            }
        });
        if let Err(e) = saved {
            eprintln!("fw hub: session {id}: ending: not recorded: {e}");
        }
    }

    pub(crate) fn final_prompt_sent(&self, id: &str, item: &str, at: chrono::DateTime<Utc>) {
        let ending = self.store().session(id).ok().and_then(|r| r.ending.clone());
        if ending.is_some_and(|e| {
            e.phase == EndPhase::AwaitFinal && e.final_item.as_deref() == Some(item)
        }) {
            self.set_ending(id, |e| {
                e.phase = EndPhase::FinalTurn;
                e.final_at = Some(at);
            });
        }
    }

    fn drive_end(self: &Arc<Self>, record: &SessionRecord) {
        let Some(ending) = record.ending.clone() else {
            return;
        };
        let now = Utc::now();
        match &record.state {
            SessionState::Exited { .. } => {
                let mut ending = ending;
                if ending.replace.is_some() && ending.successor.is_none() {
                    match self.start_successor(record, &ending) {
                        Ok(id) => ending.successor = Some(id),
                        Err(e) => {
                            if let Some(by) = self.end_notice_to(record, &ending) {
                                self.tell(
                                    &by,
                                    &format!(
                                        "From the flywheel hub: {} exited on its own during end \
                                         request {}, and its replacement did not start: {e}",
                                        record.name, ending.id
                                    ),
                                );
                            }
                        }
                    }
                }
                self.finish_end(record, &ending, false);
                return;
            }
            SessionState::Stopped { .. } if now < ending.deadline => return,
            _ => {}
        }
        if now >= ending.deadline {
            let minutes = (ending.deadline - ending.requested_at).num_minutes();
            self.call_off(
                record,
                &format!(
                    "it was still {} when its {minutes} minutes ran out",
                    ending.phase.words()
                ),
            );
            return;
        }
        match ending.phase {
            EndPhase::AwaitFinal => {
                let state = self.store().queue(&record.id).and_then(|q| {
                    q.items
                        .iter()
                        .find(|i| Some(&i.id) == ending.final_item.as_ref())
                        .map(|i| i.state.clone())
                });
                match state {
                    Some(ItemState::Delivered { delivered_at, .. }) => {
                        self.set_ending(&record.id, |e| {
                            e.phase = EndPhase::FinalTurn;
                            e.final_at = Some(delivered_at);
                        });
                        self.emit(HubEvent::Sessions);
                    }
                    Some(_) => {}
                    None => self.call_off(record, "its final prompt was taken out of its queue"),
                }
            }
            EndPhase::FinalTurn => {
                let done = self.agent_status(&record.id).is_some_and(|s| {
                    matches!(s.status, AgentStatus::Done | AgentStatus::Idle)
                        && ending.final_at.is_some_and(|at| s.since >= at)
                });
                if done {
                    self.set_ending(&record.id, |e| e.phase = EndPhase::Settling);
                    self.emit(HubEvent::Sessions);
                }
            }
            EndPhase::Settling => {
                if let Some(headline) = self.asked_since(record, &ending) {
                    self.call_off(
                        record,
                        &format!(
                            "it began asking the operator before it ended (\"{headline}\"), and \
                             an end would drop the ask unanswered"
                        ),
                    );
                    return;
                }
                if self.end_ready(record).is_err() {
                    return;
                }
                let mut ending = ending;
                if ending.replace.is_some() && ending.successor.is_none() {
                    match self.start_successor(record, &ending) {
                        Ok(id) => {
                            let started = id.clone();
                            self.set_ending(&record.id, |e| e.successor = Some(started));
                            ending.successor = Some(id);
                        }
                        Err(e) => {
                            if let Some(auto) =
                                ending.replace.as_ref().and_then(|r| r.auto.as_ref())
                            {
                                self.auto_handoff_failed(record, auto, &e.to_string());
                            }
                            self.call_off(record, &format!("its successor did not start: {e}"));
                            return;
                        }
                    }
                }
                let runtime = self.queue_runtime();
                let turn = runtime.paste_turn();
                let Ok(fresh) = self.store().session(&record.id).cloned() else {
                    return;
                };
                if self.end_ready(&fresh).is_err() {
                    return;
                }
                let (killed, dirty) = self.end_losses(&fresh);
                let inside: Vec<u32> = self
                    .live_session(&fresh.id)
                    .map(|pty| pty.session_processes())
                    .unwrap_or_default();
                let outside: Vec<(u32, String)> = killed
                    .iter()
                    .filter(|p| !inside.contains(&p.pid))
                    .map(|p| (p.pid, p.command.clone()))
                    .collect();
                let closing = self.closing(&fresh.id);
                let end = self.record_end(&fresh, &ending, killed, dirty);
                self.note_ending(&fresh.id, &ending.by);
                if let Err(e) = self.kill_session(&fresh.id) {
                    eprintln!("fw hub: session {}: ending: {e}", fresh.id);
                }
                hang_up_outside(outside);
                drop(turn);
                self.announce_end(&fresh, &ending, &end, true, closing);
            }
        }
    }

    fn asked_since(&self, record: &SessionRecord, ending: &Ending) -> Option<String> {
        if ending.by.session().is_none_or(|by| by == record.id) {
            return None;
        }
        let hold = self.declared_ask(record)?;
        (hold.since >= ending.requested_at.timestamp_millis()).then(|| Self::ask_headline(&hold))
    }

    fn end_ready(&self, record: &SessionRecord) -> Result<(), String> {
        self.at_rest(record, false)?;
        if self
            .store()
            .queue(&record.id)
            .is_some_and(|q| q.pending_count() > 0)
        {
            return Err("a queued prompt waits".to_owned());
        }
        Ok(())
    }

    pub(super) fn at_rest(&self, record: &SessionRecord, shown: bool) -> Result<(), String> {
        self.at_rest_with_status(record, shown, self.agent_status(&record.id))
    }

    pub(super) fn at_rest_with_status(
        &self,
        record: &SessionRecord,
        shown: bool,
        status: Option<crate::status::StatusView>,
    ) -> Result<(), String> {
        let facts = self.rest_facts_with_status(record, &SessionQueue::default(), status);
        match facts.presence {
            crate::queue::Presence::Ready => {}
            crate::queue::Presence::Starting(why) => return Err(why.to_owned()),
            crate::queue::Presence::Gone(why) => return Err(why),
        }
        let status = facts
            .status
            .ok_or_else(|| "no status reported yet".to_owned())?;
        if !matches!(status.status, AgentStatus::Done | AgentStatus::Idle) {
            return Err(format!("{:?}", status.status).to_lowercase());
        }
        if shown && !matches!(status.state, State::Done | State::Idle | State::Failed) {
            return Err(status.state.as_str().to_owned());
        }
        if (facts.now - status.since).to_std().unwrap_or_default() < SETTLE {
            return Err("just finished: settling".to_owned());
        }
        if let Some(owner) = facts.owner {
            return Err(format!("{owner} is using it"));
        }
        if facts.typed_ago.is_some_and(|ago| ago < facts.quiet) {
            return Err("someone is typing into it".to_owned());
        }
        if facts.draft > 0 {
            return Err("something typed into it is unsent".to_owned());
        }
        if self
            .store()
            .queue(&record.id)
            .and_then(|q| q.last_delivered_at)
            .is_some_and(|at| at >= status.since)
        {
            return Err("a prompt sent to it has not started yet".to_owned());
        }
        if let Some(snapshot) = self.telemetry().snapshot(&record.id) {
            if snapshot.open_tools > 0 {
                return Err("a tool call is open".to_owned());
            }
            if snapshot.status == "working" && now_ms() - snapshot.last_ts < OPEN_TURN_QUIET_MS {
                return Err("its turn is still open".to_owned());
            }
        }
        if let Some(detail) = self.telemetry().detail(None, &record.id) {
            let work = &detail.work;
            if work
                .iter()
                .any(|w| w.source == WorkSource::Subagent && w.status == WorkStatus::Active)
            {
                return Err("a subagent runs".to_owned());
            }
            if work
                .iter()
                .any(|w| w.source == WorkSource::Shell && w.status == WorkStatus::Active)
            {
                return Err("a background command runs".to_owned());
            }
            let turn_end = work
                .iter()
                .filter(|w| w.source == WorkSource::Turn)
                .filter_map(|w| w.finished)
                .max();
            let now = now_ms();
            if work.iter().any(|w| {
                w.source == WorkSource::Subagent
                    && matches!(w.status, WorkStatus::Done | WorkStatus::Failed)
                    && w.finished.is_some_and(|f| {
                        turn_end.is_none_or(|end| f > end) && now - f < WAKE_WINDOW_MS
                    })
            }) {
                return Err("a background subagent finished: its agent takes it up".to_owned());
            }
            if work.iter().any(|w| {
                w.source == WorkSource::Shell
                    && w.finished.is_some_and(|f| now - f < WAKE_WINDOW_MS)
            }) {
                return Err("a background command finished: its agent may take it up".to_owned());
            }
        }
        Ok(())
    }

    fn start_successor(
        self: &Arc<Self>,
        record: &SessionRecord,
        ending: &Ending,
    ) -> Result<String, HubError> {
        let successor = ending
            .replace
            .as_ref()
            .ok_or_else(|| refused("no successor asked for"))?;
        let by = ending
            .by
            .session()
            .ok_or_else(|| refused("only an agent's end starts a successor"))?
            .to_owned();
        let mut pending = successor_start(record, successor);
        self.resolve_in_worktree(&mut pending)?;
        let mut request = self.start_request(record, &pending)?;
        let operator_owned = record.owner.as_deref() == Some(OPERATOR_OWNER);
        request.top_level = operator_owned;
        let auto = successor.auto.clone();
        let continuity = auto.as_ref().map(|_| {
            let mut context = record.continuity.clone();
            context.automatic = true;
            if let Some(plan) = self.telemetry().snapshot(&record.id).and_then(|s| s.plan) {
                context.inherited_open = plan.current.is_some();
            }
            if let Some(prompt) = &mut request.prompt {
                *prompt = super::handover::auto_prompt(record, prompt);
            }
            context
        });
        if let Some(prompt) = &request.prompt
            && let Some(brief) = self.handover_brief(&record.id, prompt, auto.is_some())
        {
            request.prompt = Some(format!("{}\n\n{brief}", prompt.trim_end()));
        }
        let prompt_chars = request.prompt.as_deref().map_or(0, |p| p.chars().count());
        let starter = if by == record.id {
            self.session_owner(&record.id)?
                .filter(|o| self.store().session(o).is_ok_and(running_agent))
        } else {
            Some(by)
        };
        let view = match &starter {
            Some(starter) => self.start_linked(starter, request)?,
            None => self.create_session(request)?,
        };
        let new_id = view.record.id.clone();
        let owner = if operator_owned {
            Some(OPERATOR_OWNER.to_owned())
        } else {
            starter
        };
        let continues = record.id.clone();

        self.store().update_session(&new_id, |r| {
            r.owner = owner;
            r.continues = Some(continues);
            if let Some(context) = continuity {
                r.first_prompt.clone_from(&record.first_prompt);
                r.continuity = context;
            }
        })?;
        self.build_handed_on(&record.id, &new_id);
        match &auto {
            Some(auto) => {
                self.hand_over(&record.id, &new_id);
                self.auto_handoff_started(record, &new_id, auto, prompt_chars);
            }
            None => {
                self.inherit_rulings(&record.id, &new_id);
                self.inherit_state(&record.id, &new_id);
                self.refresh_parents();
                self.emit(HubEvent::Sessions);
            }
        }
        Ok(new_id)
    }

    fn record_end(
        &self,
        record: &SessionRecord,
        ending: &Ending,
        killed: Vec<ProcessNote>,
        dirty: Option<DirtyNote>,
    ) -> EndRecord {
        let dirty_path = dirty.as_ref().map(|d| d.path.clone());
        let kept_by_choice = ending.close.as_ref().and_then(|c| c.session)
            == Some(crate::close::SessionChoice::Keep);
        let failed = matches!(
            &record.state,
            SessionState::Exited { exit, .. }
                if exit.signal.is_some() || exit.code.is_some_and(|c| c != 0)
        );
        let end = EndRecord {
            by: ending.by.clone(),
            at: Utc::now(),
            mode: ending.mode,
            killed,
            dirty,
            successor: ending.successor.clone(),
            by_name: if ending.idle_close.is_some() {
                Some(HUB_ACTOR.to_owned())
            } else {
                ending.by.session().map(|id| self.session_name(id))
            },
            successor_name: ending.successor.as_deref().map(|id| self.session_name(id)),
            close: None,
            kept: Some(kept_by_choice || failed || self.open_ask(record).is_some()),
            handed_on: ending
                .successor
                .as_deref()
                .zip(dirty_path)
                .is_some_and(|(id, path)| self.holds_path(id, &path)),
        };
        let saved = end.clone();
        let final_item = ending.final_item.clone();
        let mut store = self.store();
        if let Err(e) = store.update_session(&record.id, |r| {
            r.ending = None;
            r.ended = Some(saved);
        }) {
            eprintln!(
                "fw hub: session {}: ended, but not recorded: {e}",
                record.id
            );
        }
        let _ = store.update_queue(&record.id, |q| {
            q.items.retain(|i| {
                !(matches!(i.state, ItemState::Pending) && Some(&i.id) == final_item.as_ref())
            });
        });
        drop(store);
        self.refresh_parents();
        end
    }

    fn finish_end(self: &Arc<Self>, record: &SessionRecord, ending: &Ending, killed: bool) {
        let (_, dirty) = self.end_losses(record);
        let closing = self.closing(&record.id);
        let end = self.record_end(record, ending, Vec::new(), dirty);
        self.announce_end(record, ending, &end, killed, closing);
    }

    fn announce_end(
        self: &Arc<Self>,
        record: &SessionRecord,
        ending: &Ending,
        end: &EndRecord,
        killed: bool,
        mut closing: super::ended::Closing,
    ) {
        if let Some(successor) = &end.successor {
            let held: Vec<QueueItem> = ending
                .held
                .iter()
                .filter(|i| i.from.as_deref() != Some(successor.as_str()))
                .cloned()
                .collect();
            self.pass_queue(&record.id, successor, held);
        }
        let by = self.end_notice_to(record, ending);
        let words = by
            .as_ref()
            .map(|_| self.end_words(record, ending, end, killed));
        let unexpected = end.successor.is_some()
            || ending.idle_close.is_some()
            || !killed
            || !work_of(&end.killed).is_empty()
            || end.dirty.as_ref().is_some_and(|d| d.shared || d.at_risk());
        let mut close = ending.close.clone();
        let auto_drop = drops_off(end) && close.as_ref().is_none_or(|c| c.session.is_none());
        closing.auto_drop = auto_drop;
        if auto_drop {
            close.get_or_insert_with(Default::default).session =
                Some(crate::close::SessionChoice::Remove);
        }
        let close = Self::end_close(record, close, end.successor.is_some());
        let tell_now = match close {
            Some(close) => {
                self.close_after_end(
                    record,
                    close,
                    &ending.id,
                    by.as_deref(),
                    words.map(|said| (said, unexpected)),
                    closing,
                );
                None
            }
            None => words.filter(|_| unexpected),
        };
        eprintln!(
            "fw hub: session {}: ended (request {}){}",
            record.id,
            ending.id,
            end.successor
                .as_deref()
                .map_or_else(String::new, |s| format!(", replaced by {s}"))
        );
        self.emit(HubEvent::Sessions);
        let by = by.as_deref();
        let idle = ending.idle_close.is_some();
        let ended = |target: Option<String>| {
            let mut event = ended_event(end, target);
            if idle && let What::Ended { by, .. } = &mut event {
                HUB_ACTOR.clone_into(by);
            }
            event
        };
        self.record_both(
            &record.id,
            by.filter(|_| !idle),
            ended(None),
            ended(Some(record.id.clone())),
        );
        if let Some(successor) = &end.successor {
            self.telemetry().record(
                &record.id,
                vec![Draft::new(
                    now_ms(),
                    What::Replaced {
                        successor: successor.clone(),
                    },
                )],
            );
        }
        if let (Some(by), Some(said)) = (by, tell_now) {
            self.tell(by, &said);
        }
    }

    fn end_words(
        &self,
        record: &SessionRecord,
        ending: &Ending,
        end: &EndRecord,
        killed: bool,
    ) -> String {
        let head = match &end.successor {
            Some(successor) => format!(
                "{} (id {}) is replaced by {} (id {}): it started (opened by you, continuing {}'s \
                 work), then {} ended",
                record.name,
                record.id,
                self.session_name(successor),
                successor,
                record.name,
                record.name
            ),
            None if killed => match ending.idle_close {
                Some(secs) => format!(
                    "ended {} (id {}) after {} finished and idle; start a fresh session for new \
                     work",
                    record.name,
                    record.id,
                    crate::share::format_ttl(std::time::Duration::from_secs(secs))
                ),
                None => format!("{} (id {}) ended", record.name, record.id),
            },
            None => format!(
                "{} (id {}) exited on its own before the end was done",
                record.name, record.id
            ),
        };
        let mut said = format!("From the flywheel hub: {head} (end request {}).", ending.id);
        let work = work_of(&end.killed);
        if !work.is_empty() {
            said.push_str(&format!(
                " Processes that ended with it: {}.",
                processes_text(&work)
            ));
        }
        if let Some(dirty) = &end.dirty {
            said.push_str(&format!(" Left as it was: {}.", dirty_text(dirty)));
        }
        said
    }

    fn call_off(&self, record: &SessionRecord, why: &str) {
        let Some(ending) = record.ending.clone() else {
            return;
        };
        {
            let mut store = self.store();
            let final_item = ending.final_item.clone();
            let held = ending.held.clone();
            if let Err(e) = store.update_queue(&record.id, |q| {
                q.items.retain(|i| {
                    !(matches!(i.state, ItemState::Pending) && Some(&i.id) == final_item.as_ref())
                });
                for item in held {
                    q.insert_pending(item);
                }
            }) {
                eprintln!(
                    "fw hub: session {}: ending: queue not restored: {e}",
                    record.id
                );
            }
            if let Err(e) = store.update_session(&record.id, |r| r.ending = None) {
                eprintln!("fw hub: session {}: ending: not called off: {e}", record.id);
                return;
            }
        }
        eprintln!(
            "fw hub: session {}: end request {} called off: {why}",
            record.id, ending.id
        );
        self.queue_changed();
        let by = ending.by.session();
        self.record_both(
            &record.id,
            by,
            What::EndCancelled {
                why: why.to_owned(),
                target: None,
            },
            What::EndCancelled {
                why: why.to_owned(),
                target: Some(record.id.clone()),
            },
        );
        let Some(by) = by else {
            return;
        };
        let mut said = format!(
            "From the flywheel hub: the end of {} (id {}, request {}) was called off: {why}. It \
             keeps running",
            record.name, record.id, ending.id
        );
        if !ending.held.is_empty() {
            said.push_str(&format!(
                ", and the {} set aside are back in its queue",
                plural(ending.held.len(), "message")
            ));
        }
        said.push('.');
        match (&ending.replace, &ending.successor) {
            (Some(_), Some(started)) => said.push_str(&format!(
                " Its successor {} (id {started}) had started and keeps running.",
                self.session_name(started)
            )),
            (Some(s), None) => said.push_str(&format!(" {} was not started.", s.name)),
            _ => {}
        }
        if by == record.id
            && let Some(owner) = self.session_owner(&record.id).ok().flatten()
        {
            self.tell(&owner, &said);
        }
        if let Ok(snap) = self.agent_session_status(by, &record.id) {
            said.push_str(&format!("\n{snap}"));
        }
        self.tell(by, &said);
    }

    fn holds_path(&self, id: &str, path: &std::path::Path) -> bool {
        self.store().session(id).is_ok_and(|s| {
            s.worktree
                .as_ref()
                .map_or(s.cwd.as_path(), |w| w.path.as_path())
                == path
        })
    }

    pub(super) fn keep_ended(&self, id: &str) {
        if let Err(e) = self.store().update_session(id, |r| {
            if let Some(ended) = r.ended.as_mut() {
                ended.kept = Some(true);
            }
        }) {
            eprintln!("fw hub: session {id}: kept on the hub, but not recorded: {e}");
        }
    }

    pub fn drop_ended_sessions(&self) -> Vec<String> {
        let ended: Vec<String> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| {
                matches!(s.state, SessionState::Exited { .. })
                    && s.ending.is_none()
                    && s.ended.as_ref().is_some_and(|e| {
                        drops_off(e) || (legacy_drops_off(s, e) && !self.ask_left_open(s))
                    })
            })
            .map(|s| s.id.clone())
            .collect();
        ended
            .into_iter()
            .filter(|id| match self.remove_session(id) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("fw hub: session {id}: ended, but not dropped: {e}");
                    false
                }
            })
            .collect()
    }

    pub(super) fn ending_removed(&self, record: &SessionRecord) {
        let Some(ending) = &record.ending else {
            return;
        };
        if let Some(by) = self.end_notice_to(record, ending) {
            self.tell(
                &by,
                &format!(
                    "From the flywheel hub: the operator removed {} (id {}) while end request {} \
                     was in progress.",
                    record.name, record.id, ending.id
                ),
            );
        }
    }

    pub fn agent_queued(&self, caller: &str, to: Option<&str>) -> Result<String, HubError> {
        self.store().session(caller)?;
        let Some(to) = to.map(str::trim).filter(|t| !t.is_empty()) else {
            return self.agent_queued_everywhere(caller);
        };
        let target = self.session_named(to)?;
        let queue = self.store().queue(&target.id).cloned().unwrap_or_default();
        let total = queue.pending_count();
        let now = now_ms();
        let mine: Vec<String> = queue
            .waiting()
            .enumerate()
            .filter(|(_, i)| {
                i.from.as_deref() == Some(caller) && matches!(i.state, ItemState::Pending)
            })
            .map(|(at, i)| {
                format!(
                    "  {} #{} {}{}sent {} ago: {}",
                    i.id,
                    at + 1,
                    if i.priority { "priority, " } else { "" },
                    i.topic
                        .as_deref()
                        .map(|t| format!("topic {t}, "))
                        .unwrap_or_default(),
                    span(now - i.added_at.timestamp_millis()),
                    preview(i)
                )
            })
            .collect();
        let mut said = if mine.is_empty() {
            format!(
                "None of your messages wait for {} ({} queued in all).",
                target.name,
                plural(total, "message")
            )
        } else {
            format!(
                "{} of yours wait{} for {} (id {}); {} queued in all (#: place in its queue):\n{}",
                plural(mine.len(), "message"),
                if mine.len() == 1 { "s" } else { "" },
                target.name,
                target.id,
                plural(total, "message"),
                mine.join("\n")
            )
        };
        if let Some(ending) = &target.ending {
            let held = ending
                .held
                .iter()
                .filter(|i| i.from.as_deref() == Some(caller))
                .count();
            said.push_str(&format!(
                "\n{} is ending (request {}){}.",
                target.name,
                ending.id,
                if held > 0 {
                    format!(
                        "; {} of yours set aside come back only if the end is called off",
                        plural(held, "message")
                    )
                } else {
                    String::new()
                }
            ));
        }
        Ok(said)
    }

    fn agent_queued_everywhere(&self, caller: &str) -> Result<String, HubError> {
        let now = now_ms();
        let mut lines = Vec::new();
        let mut count = 0;
        {
            let store = self.store();
            for (id, queue) in store.queues() {
                let mine: Vec<String> = queue
                    .waiting()
                    .enumerate()
                    .filter(|(_, i)| {
                        i.from.as_deref() == Some(caller) && matches!(i.state, ItemState::Pending)
                    })
                    .map(|(at, i)| {
                        format!(
                            "  {} #{} {}{}sent {} ago: {}",
                            i.id,
                            at + 1,
                            if i.priority { "priority, " } else { "" },
                            i.topic
                                .as_deref()
                                .map(|t| format!("topic {t}, "))
                                .unwrap_or_default(),
                            span(now - i.added_at.timestamp_millis()),
                            preview(i)
                        )
                    })
                    .collect();
                if mine.is_empty() {
                    continue;
                }
                count += mine.len();
                let name = store
                    .session(id)
                    .map_or_else(|_| id.clone(), |s| s.name.clone());
                lines.push(format!(
                    "{name} (id {id}), {} queued in all:",
                    plural(queue.pending_count(), "message")
                ));
                lines.extend(mine);
            }
        }
        Ok(if count == 0 {
            "None of your messages wait in any session's queue.".to_owned()
        } else {
            format!(
                "{} of yours wait{} (#: place in that queue):\n{}",
                plural(count, "message"),
                if count == 1 { "s" } else { "" },
                lines.join("\n")
            )
        })
    }

    pub fn agent_cancel(
        &self,
        caller: &str,
        to: &str,
        item: Option<&str>,
    ) -> Result<String, HubError> {
        self.store().session(caller)?;
        let target = self.session_named(to)?;
        let wanted = trimmed(item);
        if let Some(r) = &wanted
            && r.len() < 4
        {
            return Err(refused(
                "name a message by its id (4+ characters) from queued_messages",
            ));
        }
        let mine = |i: &QueueItem| i.from.as_deref() == Some(caller);
        let (removed, sending, left) = self.store().update_queue(&target.id, |q| {
            let picked: Vec<String> = match &wanted {
                Some(r) => {
                    let found: Vec<&QueueItem> = q
                        .items
                        .iter()
                        .filter(|i| mine(i) && i.id.starts_with(r.as_str()))
                        .collect();
                    match found.as_slice() {
                        [] => {
                            return Err(StateError::NotFound(format!(
                                "a message of yours {r} in {}'s queue",
                                target.name
                            )));
                        }
                        [one] => match one.state {
                            ItemState::Pending => vec![one.id.clone()],
                            ItemState::Sending { .. } => {
                                return Err(StateError::Conflict(format!(
                                    "message {} is being delivered right now: it cannot be \
                                     cancelled",
                                    one.id
                                )));
                            }
                            ItemState::Delivered { .. } => {
                                return Err(StateError::Conflict(format!(
                                    "message {} was delivered already",
                                    one.id
                                )));
                            }
                        },
                        _ => {
                            return Err(StateError::Invalid(format!(
                                "{r} matches more than one of your messages: give more of its id"
                            )));
                        }
                    }
                }
                None => q
                    .items
                    .iter()
                    .filter(|i| mine(i) && matches!(i.state, ItemState::Pending))
                    .map(|i| i.id.clone())
                    .collect(),
            };
            let sending = q
                .items
                .iter()
                .filter(|i| mine(i) && matches!(i.state, ItemState::Sending { .. }))
                .count();
            q.items.retain(|i| !picked.contains(&i.id));
            if q.stalled
                .as_ref()
                .is_some_and(|s| s.item.as_ref().is_some_and(|i| picked.contains(i)))
                && q.head().is_none()
            {
                q.stalled = None;
            }
            Ok((picked.len(), sending, q.pending_count()))
        })??;
        if removed > 0 {
            self.queue_changed();
            self.telemetry().record(
                &target.id,
                vec![Draft::new(
                    now_ms(),
                    What::QueueCancelled {
                        by: caller.to_owned(),
                        items: u32::try_from(removed).unwrap_or(u32::MAX),
                    },
                )],
            );
        }
        let mut said = format!(
            "Cancelled {} of yours to {}; {} still queued there.",
            plural(removed, "message"),
            target.name,
            plural(left, "message")
        );
        if sending > 0 && wanted.is_none() {
            said.push_str(" One of yours is being delivered right now: it cannot be cancelled.");
        }
        Ok(said)
    }
}

fn request_kind(pending: &PendingEnd) -> &'static str {
    if pending.replace.is_some() {
        "replace"
    } else {
        "end"
    }
}

pub(super) fn successor_start(record: &SessionRecord, successor: &Successor) -> PendingStart {
    let kind = successor.kind.unwrap_or(record.kind);
    let own = record.launch.clone().unwrap_or_default();
    let crosses = kind != record.kind;
    let mut launch = if crosses {
        crate::agent::crossing::cross(record.kind, &own, kind).launch
    } else {
        own
    };
    if let Some(model) = &successor.model {
        launch.set_model(model.clone());
    }
    PendingStart {
        id: new_id(),
        workspace_id: record.workspace_id.clone(),
        name: Some(successor.name.clone()),
        kind,
        prompt: Some(successor.prompt.clone()),
        folder: successor.folder.clone(),
        worktree: successor.worktree.clone(),
        in_worktree: None,
        launch: (!launch.is_empty()).then_some(launch),
        account: record.account.clone().filter(|_| !crosses),
        created_at: Utc::now(),
        build_budget: record.no_build_budget.then_some(false),
        top_level: false,
        spec: record.labels.get(crate::labels::SPEC).map(String::as_str)
            == Some(crate::labels::SPEC_AUTHOR),
        reviewing: record.reviewing.clone(),
        labels: record
            .labels
            .iter()
            .filter(|(k, _)| !k.starts_with(crate::labels::HUB_PREFIX))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

fn ended_event(end: &EndRecord, target: Option<String>) -> What {
    What::Ended {
        by: end.by.tag(),
        killed: work_of(&end.killed)
            .iter()
            .map(|p| format!("{} {}", p.pid, p.command))
            .collect(),
        dirty: end.dirty.as_ref().map(dirty_text),
        successor: end.successor.clone(),
        target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::SessionKind;
    use chrono::{DateTime, TimeZone};

    fn at(minute: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + minute * 60, 0).unwrap()
    }

    #[test]
    fn top_level_is_an_operator_owned_or_unparented_session() {
        let lead = record("lead", None, true);
        let worker = record("w", Some("lead"), true);
        let all = [lead.clone(), worker.clone()];
        assert!(is_top_level(&lead, &all));
        assert!(!is_top_level(&worker, &all));
        let mut promoted = worker.clone();
        promoted.owner = Some(OPERATOR_OWNER.to_owned());
        assert!(is_top_level(&promoted, &all));
        let mut remote = record("r", None, true);
        remote
            .labels
            .insert(crate::labels::PARENT_HUB.to_owned(), "a".repeat(32));
        assert!(!is_top_level(&remote, &all));
    }

    fn record(id: &str, opened_by: Option<&str>, running: bool) -> SessionRecord {
        SessionRecord {
            id: id.to_owned(),
            workspace_id: "w".to_owned(),
            name: format!("s-{id}"),
            kind: SessionKind::Claude,
            cwd: PathBuf::from("/r"),
            command: vec!["claude".to_owned()],
            agent_session_id: None,
            created_at: at(0),
            state: if running {
                SessionState::Running
            } else {
                SessionState::Exited {
                    exit: crate::pty::ExitInfo {
                        code: Some(0),
                        signal: None,
                    },
                    at: at(1),
                }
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
            first_prompt: None,
            continuity: Default::default(),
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

    #[test]
    fn the_owner_is_the_opener_unless_given_and_passes_to_successors() {
        let worker = record("worker", Some("lead1"), true);
        let lead1 = record("lead1", None, true);
        assert_eq!(
            effective_owner(&worker, &[lead1.clone(), worker.clone()]).as_deref(),
            Some("lead1")
        );
        assert_eq!(effective_owner(&lead1, std::slice::from_ref(&lead1)), None);
        let gone = record("lead1", None, false);
        let mut lead2 = record("lead2", None, true);
        lead2.continues = Some("lead1".into());
        lead2.created_at = at(5);
        let mut older = record("lead2-old", None, false);
        older.continues = Some("lead1".into());
        older.created_at = at(3);
        let all = vec![gone.clone(), older, lead2.clone(), worker.clone()];
        assert_eq!(effective_owner(&worker, &all).as_deref(), Some("lead2"));
        let mut replaced = gone.clone();
        replaced.ended = Some(EndRecord {
            by: Actor::Session("x".into()),
            at: at(4),
            mode: EndMode::Graceful,
            killed: Vec::new(),
            dirty: None,
            successor: Some("lead3".into()),
            by_name: Some("s-x".into()),
            successor_name: Some("s-lead3".into()),
            close: None,
            kept: Some(false),
            handed_on: false,
        });
        let mut lead3 = record("lead3", Some("x"), false);
        lead3.continues = Some("lead1".into());
        let mut lead4 = record("lead4", None, true);
        lead4.continues = Some("lead3".into());
        let all = vec![replaced, lead3, lead4, worker.clone()];
        assert_eq!(effective_owner(&worker, &all).as_deref(), Some("lead4"));
        let mut given = worker.clone();
        given.owner = Some("other".into());
        let other = record("other", None, true);
        assert_eq!(
            effective_owner(&given, &[lead1, other, given.clone()]).as_deref(),
            Some("other")
        );
        assert_eq!(effective_owner(&worker, &[gone]).as_deref(), Some("lead1"));
    }

    #[test]
    fn the_parent_is_the_owner_while_on_the_hub_else_the_opener_else_none() {
        let lead1 = record("lead1", None, false);
        let lead2 = record("lead2", None, true);
        let mut worker = record("worker", Some("lead1"), true);
        assert_eq!(
            effective_parent(&worker, &[lead1.clone(), worker.clone()]).as_deref(),
            Some("lead1")
        );
        worker.owner = Some("lead2".into());
        let all = [lead1.clone(), lead2.clone(), worker.clone()];
        assert_eq!(effective_parent(&worker, &all).as_deref(), Some("lead2"));
        let gone = [lead2.clone(), worker.clone()];
        assert_eq!(effective_parent(&worker, &gone).as_deref(), Some("lead2"));
        assert_eq!(
            effective_parent(&worker, &[lead1.clone(), worker.clone()]).as_deref(),
            Some("lead1")
        );
        let mut lead3 = record("lead3", None, true);
        lead3.continues = Some("lead2".into());
        let mut ended = lead2;
        ended.state = lead1.state.clone();
        assert_eq!(
            effective_parent(&worker, &[ended, lead3, worker.clone()]).as_deref(),
            Some("lead3")
        );
        assert_eq!(
            effective_parent(&worker, std::slice::from_ref(&worker)),
            None
        );
    }

    #[test]
    fn a_cycle_of_successors_ends_the_walk() {
        let mut a = record("a", None, false);
        a.continues = Some("b".into());
        let mut b = record("b", None, false);
        b.continues = Some("a".into());
        let w = record("w", Some("a"), true);
        assert!(effective_owner(&w, &[a, b, w.clone()]).is_some());
    }

    #[test]
    fn waits_are_bounded() {
        assert_eq!(wait_of(None).unwrap(), DEFAULT_WAIT_MINUTES);
        assert_eq!(wait_of(Some(1)).unwrap(), 1);
        assert_eq!(wait_of(Some(MAX_WAIT_MINUTES)).unwrap(), MAX_WAIT_MINUTES);
        assert!(wait_of(Some(0)).is_err());
        assert!(wait_of(Some(MAX_WAIT_MINUTES + 1)).is_err());
    }

    #[test]
    fn previews_skip_the_sender_line() {
        let item = QueueItem {
            id: "i".into(),
            text: "From lead in repo: a message\n\nstop the build\nmore".into(),
            when: When::Done,
            added_at: at(0),
            blocked_at: None,
            from: Some("lead".into()),
            priority: false,
            watch: None,
            topic: None,
            state: ItemState::Pending,
        };
        assert_eq!(preview(&item), "stop the build");
        let operator = QueueItem {
            from: None,
            text: "first\n\nsecond".into(),
            ..item
        };
        assert_eq!(preview(&operator), "first");
    }

    #[test]
    fn losses_read_plainly() {
        assert!(loss_text(&[], None).starts_with("nothing I can see"));
        let said = loss_text(
            &[
                ProcessNote {
                    pid: 7,
                    command: "npm run dev".into(),
                    helper: false,
                },
                ProcessNote {
                    pid: 8,
                    command: "npx @playwright/mcp".into(),
                    helper: true,
                },
            ],
            Some(&DirtyNote {
                path: PathBuf::from("/wt/x"),
                branch: Some("feat/x".into()),
                dirty: 2,
                untracked: 1,
                unmerged: 3,
                elsewhere: 0,
                shared: false,
                unreadable: None,
            }),
        );
        assert!(said.contains("7 npm run dev"), "{said}");
        assert!(
            said.contains("/wt/x (branch feat/x) has 2 uncommitted changes, 1 untracked file, 3 commits not merged"),
            "{said}"
        );
        assert!(
            !said.contains("playwright"),
            "helpers are counted, not named: {said}"
        );
        assert!(
            said.ends_with(
                "besides, 1 helper process of the agent's own (MCP servers and their tooling, \
                 which end with any session)"
            ),
            "{said}"
        );
        let only_helpers = loss_text(
            &[ProcessNote {
                pid: 8,
                command: "serena".into(),
                helper: true,
            }],
            None,
        );
        assert!(
            only_helpers.starts_with("nothing I can see"),
            "{only_helpers}"
        );
    }

    #[test]
    fn the_agents_own_helpers_are_told_from_work_it_started() {
        let tree: &[(u32, u32, &str)] = &[
            (11, 10, "uvx serena start-mcp-server"),
            (12, 11, "python serena"),
            (13, 10, "sh -c playwright-mcp"),
            (
                20,
                10,
                "/bin/bash -c source /home/u/.claude/shell-snapshots/x.sh && eval 'npm run dev'",
            ),
            (21, 20, "node dev-server"),
            (30, 1, "node worker.js"),
            (40, 10, "bash -lc cargo watch"),
            (41, 40, "cargo watch"),
        ];
        let parent = |pid: u32| tree.iter().find(|t| t.0 == pid).map(|t| t.1);
        let command = |pid: u32| {
            tree.iter()
                .find(|t| t.0 == pid)
                .map_or(String::new(), |t| t.2.to_owned())
        };
        let helper = |pid, kind| is_helper(pid, 10, kind, &parent, &command);
        assert!(helper(11, SessionKind::Claude));
        assert!(helper(12, SessionKind::Claude));
        assert!(
            helper(13, SessionKind::Claude),
            "a shell an MCP config runs is not the Bash tool's"
        );
        assert!(!helper(20, SessionKind::Claude));
        assert!(
            !helper(21, SessionKind::Claude),
            "started through the Bash tool"
        );
        assert!(!helper(30, SessionKind::Claude), "left the agent: work");
        assert!(helper(41, SessionKind::Claude));
        assert!(!helper(41, SessionKind::Codex), "Codex's shell tool");
    }

    #[test]
    fn a_reviewer_ending_alone_removes_its_worktree_unless_kept_or_replaced() {
        use crate::close::{BuildChoice, CloseChoices, SessionChoice, WorktreeChoice};
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("target")).unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "").unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "target/\n").unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(init.success());
        let mut reviewer = record("rev", Some("lead"), true);
        reviewer.reviewing = Some("abc".into());
        reviewer.worktree = Some(crate::git::WorktreeRef {
            link: None,
            repo: PathBuf::from("/r"),
            path: tmp.path().to_path_buf(),
            branch: "review-abc".into(),
            base: "main".into(),
        });
        let removes = Hub::end_close(&reviewer, None, false).expect("a default close");
        assert_eq!(removes.worktree, Some(WorktreeChoice::Remove));
        assert_eq!(removes.build, BuildChoice::Clean);

        let session = CloseChoices {
            session: Some(SessionChoice::Remove),
            ..Default::default()
        };
        let both = Hub::end_close(&reviewer, Some(session.clone()), false).unwrap();
        assert_eq!(both.worktree, Some(WorktreeChoice::Remove));
        assert_eq!(both.session, Some(SessionChoice::Remove));

        let keep = CloseChoices {
            worktree: Some(WorktreeChoice::Keep),
            ..Default::default()
        };
        assert_eq!(
            Hub::end_close(&reviewer, Some(keep), false),
            None,
            "an explicit keep wins"
        );
        assert_eq!(
            Hub::end_close(&reviewer, None, true),
            None,
            "a successor carries the review on in the same worktree"
        );
        assert_eq!(
            Hub::end_close(&reviewer, Some(session.clone()), true),
            Some(session.clone())
        );

        let mut worker = reviewer.clone();
        worker.reviewing = None;
        assert_eq!(Hub::end_close(&worker, None, false), None);
        assert_eq!(
            Hub::end_close(&worker, Some(session.clone()), false),
            Some(session)
        );
    }
}
