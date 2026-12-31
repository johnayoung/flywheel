use super::{Hub, HubError, HubEvent, Monitor, SCREEN_LOOK, badge_key};
use crate::agent::{self, SessionKind};
use crate::detect::Detection;
use crate::detect::tracker::{Look, ScreenTracker};
use crate::pty::{PtySession, SessionEvent};
use crate::report::Report;
use crate::status::{
    AgentStatus, Audience, Graded, Refinement, Refinements, Signal, Snapshot, StatusSource,
    StatusView,
};
use crate::vt::TextSource;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Notify, broadcast};

const COMPACT_STALE_MS: i64 = 10 * 60 * 1000;

enum Seen {
    Output,
    Redraw,
    End,
}

impl Seen {
    fn of(event: Result<SessionEvent, broadcast::error::RecvError>) -> Self {
        use broadcast::error::RecvError;
        match event {
            Ok(SessionEvent::Output(_)) | Err(RecvError::Lagged(_)) => Self::Output,
            Ok(SessionEvent::Resize { .. }) => Self::Redraw,
            Ok(SessionEvent::Exit(_)) | Err(RecvError::Closed) => Self::End,
        }
    }

    fn queued(events: &mut broadcast::Receiver<SessionEvent>) -> Option<Self> {
        use broadcast::error::{RecvError, TryRecvError};
        match events.try_recv() {
            Ok(event) => Some(Self::of(Ok(event))),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Lagged(n)) => Some(Self::of(Err(RecvError::Lagged(n)))),
            Err(TryRecvError::Closed) => Some(Self::End),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct StatusAt {
    view: Option<StatusView>,
    turn: Option<(AgentStatus, u64)>,
}

impl StatusAt {
    fn of(board: &crate::status::StatusBoard, id: &str) -> Self {
        Self {
            view: board.status(id, Audience::Anyone, None),
            turn: board.alert(id).map(|a| (a.status, a.spell)),
        }
    }

    fn shown(&self) -> Option<AgentStatus> {
        self.view.as_ref().map(|v| v.status)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Transition {
    before: StatusAt,
    after: StatusAt,
}

impl Hub {
    pub(super) fn monitor_agent(
        self: &Arc<Self>,
        kind: SessionKind,
        id: &str,
        generation: u64,
        session: &Arc<PtySession>,
    ) {
        let attachment = session.attach_with(0);
        if attachment.exit.is_some() {
            return;
        }
        let mut events = attachment.events;
        let weak = Arc::downgrade(self);
        let pty = Arc::downgrade(session);
        let id = id.to_owned();
        let thread_id = id.clone();
        let wake = Arc::new(Notify::new());
        self.monitored().insert(
            id.clone(),
            Monitor {
                generation,
                wake: Arc::clone(&wake),
            },
        );
        let spawned = std::thread::Builder::new()
            .name("hub-agent-monitor".into())
            .spawn(move || {
                let id = thread_id;
                let waiter = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build();
                let mut tracker = ScreenTracker::new(kind);
                let mut dirty = true;
                let mut looked: Option<Instant> = None;
                let mut last_output: Option<Instant> = Some(Instant::now());
                let mut last_spell: Option<u64> = None;
                while let Ok(waiter) = &waiter {
                    let due_at = (dirty || tracker.pending())
                        .then(|| looked.map_or_else(Instant::now, |at| at + SCREEN_LOOK));
                    let first = waiter.block_on(async {
                        let due = async {
                            match due_at {
                                Some(at) => tokio::time::sleep_until(at.into()).await,
                                None => std::future::pending().await,
                            }
                        };
                        tokio::select! {
                            event = events.recv() => Some(Seen::of(event)),
                            () = wake.notified() => None,
                            () = due => None,
                        }
                    });
                    let mut ended = false;
                    let mut next = first;
                    while let Some(seen) = next.take().or_else(|| Seen::queued(&mut events)) {
                        match seen {
                            Seen::Output => {
                                dirty = true;
                                last_output = Some(Instant::now());
                            }
                            Seen::Redraw => dirty = true,
                            Seen::End => {
                                ended = true;
                                break;
                            }
                        }
                    }
                    if ended {
                        break;
                    }
                    let now = Instant::now();
                    let due = looked.is_none_or(|at| now.duration_since(at) >= SCREEN_LOOK);
                    if !due && (dirty || tracker.pending()) {
                        continue;
                    }
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    let Some((status, spell, reported)) = hub.board().raw_status(&id, generation)
                    else {
                        break;
                    };
                    dirty |= last_spell != Some(spell);
                    last_spell = Some(spell);
                    if !((dirty || tracker.pending()) && due) {
                        continue;
                    }
                    let Some(pty) = pty.upgrade() else {
                        break;
                    };
                    looked = Some(now);
                    dirty = false;
                    let screen = pty.screen_text(TextSource::Visible);
                    drop(pty);
                    let manifest = hub.detection.manifest(kind);
                    let verdict = manifest.evaluate(&screen.lines);
                    let file = manifest.source_file();
                    let hooked = hub.telemetry.hooked(&id);
                    let dialog_due = kind.traits().hooks_precede_dialogs
                        && hub.perms().pending_for(&id).is_some();
                    let decision = tracker.observe(Look {
                        status,
                        reported,
                        spell,
                        verdict: &verdict,
                        file: &file,
                        now,
                        last_output,
                        hooked,
                        dialog_due,
                    });
                    if let Some(decision) = decision
                        && hub.apply_screen(&id, generation, spell, decision)
                    {
                        dirty = true;
                    }
                }
                if let Some(hub) = weak.upgrade() {
                    let mut monitored = hub.monitored();
                    if monitored.get(&id).map(|m| m.generation) == Some(generation) {
                        monitored.remove(&id);
                    }
                }
            });
        if spawned.is_err() {
            self.monitored().remove(&id);
        }
    }

    fn apply_screen(
        &self,
        id: &str,
        generation: u64,
        spell: u64,
        decision: crate::detect::tracker::Decision,
    ) -> bool {
        let transition = {
            let mut board = self.board();
            let before = StatusAt::of(&board, id);
            board
                .apply_screen(
                    id,
                    generation,
                    spell,
                    decision.status,
                    decision.detail.as_deref(),
                    decision.source,
                )
                .then(|| Transition {
                    before,
                    after: StatusAt::of(&board, id),
                })
        };
        let applied = transition.is_some();
        if let Some(transition) = transition {
            self.status_changed(id, transition);
        }
        applied
    }

    pub fn detection(&self) -> &Arc<Detection> {
        &self.detection
    }

    pub fn explain(&self, id: &str) -> Result<crate::detect::explain::Explanation, HubError> {
        let record = self.store().session(id)?.clone();
        let screen = self
            .live_session(id)
            .map(|pty| pty.screen_text(TextSource::Visible).lines);
        let mut explanation =
            crate::detect::explain::explain_screen(&self.detection, record.kind, screen.as_deref());
        explanation.session = Some(crate::detect::explain::SessionInfo {
            id: record.id.clone(),
            name: record.name.clone(),
        });
        if record.kind.is_agent() {
            let refine = self.refinements(Some(id)).remove(id);
            let board = self.board();
            explanation.status = board.status(id, Audience::Anyone, refine);
            explanation.source = board.source(id).cloned();
            explanation.source_label = explanation.source.as_ref().map(StatusSource::label);
            explanation.limits = self.limits_of(id);
        }
        Ok(explanation)
    }

    pub(super) fn apply_signal(
        &self,
        id: &str,
        generation: u64,
        signal: Signal,
        detail: Option<&str>,
        source: StatusSource,
    ) {
        let transition = {
            let mut board = self.board();
            let before = StatusAt::of(&board, id);
            board
                .apply_report(id, generation, signal, detail, source)
                .then(|| Transition {
                    before,
                    after: StatusAt::of(&board, id),
                })
        };
        if let Some(transition) = transition {
            if let Some(monitor) = self.monitored().get(id) {
                monitor.wake.notify_one();
            }
            self.status_changed(id, transition);
        }
    }

    fn status_changed(&self, id: &str, transition: Transition) {
        self.announce_status(id, &transition);
        let before = transition.before.shown();
        if before != Some(AgentStatus::Blocked)
            && transition.after.view.as_ref().map(|v| v.status) == Some(AgentStatus::Blocked)
        {
            self.perms_note_blocked(id);
            self.note_confirmed_wait(id);
            if let Some(view) = &transition.after.view {
                self.note_dialog_between_turns(id, view.detail.as_deref());
            }
        }
        if !matches!(before, Some(AgentStatus::Blocked | AgentStatus::Working))
            && self
                .agent_status(id)
                .is_some_and(|s| s.status == AgentStatus::Working)
        {
            self.queue_runtime().clear_draft(id);
        }
        let key = self.store().session(id).ok().map(badge_key);
        if let Some(key) = key {
            self.git.nudge(key);
        }
        self.emit(HubEvent::Status {
            session_id: id.to_owned(),
        });
    }

    fn note_dialog_between_turns(&self, id: &str, detail: Option<&str>) {
        let read_off_screen =
            matches!(self.board().source(id), Some(StatusSource::Manifest { .. }));
        let told_already = self.telemetry().snapshot(id).is_some_and(|snap| {
            matches!(
                snap.status.as_str(),
                "working" | "compacting" | "blocked" | "asking"
            )
        });
        if read_off_screen && !told_already {
            self.log_hub_event(
                crate::telemetry::DIALOG_EVENT,
                Some(id),
                serde_json::json!({ "detail": detail }),
            );
        }
    }

    fn note_confirmed_wait(&self, id: &str) {
        let precedes = self
            .store()
            .session(id)
            .is_ok_and(|r| r.kind.traits().hooks_precede_dialogs);
        if let Some(request) = self.perms().pending_for(id).filter(|_| precedes) {
            self.telemetry.record(
                id,
                vec![crate::telemetry::Draft::new(
                    crate::telemetry::now_ms(),
                    crate::telemetry::What::WaitStarted {
                        reason: crate::telemetry::event::WaitReason::Permission,
                        tool: Some(request.hook_tool().to_owned()),
                    },
                )],
            );
        }
    }

    pub(super) fn turn_failed(&self, id: &str, agent: SessionKind) {
        let Some(generation) = self.board().generation(id) else {
            return;
        };
        self.perms().clear_pending(id);
        self.apply_signal(
            id,
            generation,
            Signal::Done,
            None,
            StatusSource::Hook {
                agent: agent.as_str().to_owned(),
                event: crate::detect::explain::FAILED_TURN.to_owned(),
            },
        );
    }

    pub fn handle_report(&self, report: Report) -> Result<(), String> {
        let kind = self
            .store()
            .session(&report.session)
            .map_err(|e| e.to_string())?
            .kind;
        if !kind.is_agent() || report.source != kind.as_str() {
            return Err(format!(
                "session {} is a {} session, not {}",
                report.session,
                kind.as_str(),
                report.source
            ));
        }
        let Some(generation) = self.board().authenticate(&report.session, &report.secret) else {
            return Err(format!(
                "report secret does not match session {}",
                report.session
            ));
        };
        self.close_turn_before(kind, &report);
        let mut taken = Ok(());
        for report in self.translated(kind, report) {
            taken = taken.and(self.take_report(kind, generation, &report));
        }
        taken
    }

    pub(super) fn take_report(
        &self,
        kind: SessionKind,
        generation: u64,
        report: &Report,
    ) -> Result<(), String> {
        let conversation = self
            .store()
            .session(&report.session)
            .map_err(|e| e.to_string())?
            .agent_session_id
            .clone();
        let payload = report.payload.clone().unwrap_or(serde_json::Value::Null);
        if self.record_report(&report.session, kind, &report.event, &payload) {
            return Ok(());
        }
        let reading = agent::read_report(kind, &report.event, report.detail.as_deref(), &payload);
        let detail = reading.detail;
        let after_turn = reading.from_subagent
            && reading.signal == Some(Signal::Working)
            && matches!(
                self.board()
                    .raw_status(&report.session, generation)
                    .map(|(status, ..)| status),
                Some(AgentStatus::Done | AgentStatus::Idle)
            );
        let signal = reading.signal.filter(|_| !after_turn);
        let asks_permission = kind.traits().hooks_ask_permission;
        if asks_permission {
            self.perms_note_report(&report.session, &report.event, signal, &payload);
        }
        let mut saved = Ok(());
        if let Some(reported) = agent::reported_conversation(kind, &payload)
            && conversation.as_deref() != Some(reported.as_str())
        {
            let set = self
                .store()
                .set_agent_session_id(&report.session, &reported);
            match set {
                Ok(true) => {
                    let record = self.store().session(&report.session).cloned();
                    if let Ok(record) = record {
                        self.note_conversation_login(&record, &reported);
                    }
                    self.emit(HubEvent::Sessions);
                }
                Ok(false) => {}
                Err(e) => saved = Err(e.to_string()),
            }
        }
        self.commands
            .note_report(&report.session, kind, &report.event, &payload);
        if signal == Some(Signal::Done) {
            let record = self.store().session(&report.session).cloned();
            if let Ok(record) = record {
                self.refresh_commands(&record);
                let added = self.commands.note_stop(&record, &payload);
                self.announce_refreshed(&record, added);
            }
        }
        if asks_permission && report.event == "PermissionRequest" {
            let questions = payload
                .get("tool_input")
                .map(crate::status::questions_of)
                .unwrap_or_default();
            let changed = self
                .board()
                .note_questions(&report.session, generation, questions);
            if changed {
                self.emit(HubEvent::Status {
                    session_id: report.session.clone(),
                });
            }
        }
        if let Some(signal) = signal {
            let source = StatusSource::Hook {
                agent: report.source.clone(),
                event: match &report.detail {
                    Some(qualifier) => format!("{} {qualifier}", report.event),
                    None => report.event.clone(),
                },
            };
            self.apply_signal(
                &report.session,
                generation,
                signal,
                detail.as_deref(),
                source,
            );
        }
        saved
    }

    pub fn connect_viewer(&self, client: &str) -> u64 {
        self.board().connect(client)
    }

    pub fn connected_viewers(&self) -> usize {
        self.board().viewer_count()
    }

    pub fn disconnect_viewer(&self, viewer: u64) {
        let left = self.board().disconnect(viewer);
        for session_id in left {
            self.emit(HubEvent::Unwatched { session_id });
        }
    }

    pub fn set_viewing_many(&self, viewer: u64, session_ids: &[&str]) {
        let (seen, left) = {
            let mut board = self.board();
            let before = board.viewing(viewer).to_vec();
            let mut earlier: Vec<(String, StatusAt)> = session_ids
                .iter()
                .map(|id| ((*id).to_owned(), StatusAt::of(&board, id)))
                .collect();
            let seen: Vec<(String, Transition)> = board
                .view_many(viewer, session_ids)
                .into_iter()
                .map(|id| {
                    let before = earlier
                        .iter()
                        .position(|(e, _)| *e == id)
                        .map(|at| earlier.swap_remove(at).1)
                        .unwrap_or_default();
                    let after = StatusAt::of(&board, &id);
                    (id, Transition { before, after })
                })
                .collect();
            let left: Vec<String> = before
                .into_iter()
                .filter(|b| !board.is_watched(b))
                .collect();
            (seen, left)
        };
        for session_id in left {
            self.emit(HubEvent::Unwatched { session_id });
        }
        for (session_id, transition) in seen {
            self.announce_status(&session_id, &transition);
            self.emit(HubEvent::Status { session_id });
        }
    }

    fn announce_status(&self, id: &str, transition: &Transition) {
        let before = &transition.before;
        let Some(view) = &transition.after.view else {
            return;
        };
        let finished = transition.after.turn.is_some_and(|(status, spell)| {
            status == AgentStatus::Done && before.turn != Some((status, spell))
        });
        if finished {
            self.emit(HubEvent::TurnFinished {
                session_id: id.to_owned(),
            });
        }
        let Some(session) = self.event_session(id) else {
            return;
        };
        for change in status_changes(finished, before.shown(), view.status) {
            self.emit_lifecycle(
                "status.changed",
                serde_json::json!({
                    "session": session,
                    "status": change.status,
                    "previous": change.previous,
                    "detail": view.detail,
                    "since": view.since,
                    "seen": change.seen,
                    "turn_finished": change.turn_finished,
                }),
            );
        }
    }

    pub fn alert_subject(&self, id: &str) -> Option<crate::notify::Subject> {
        let mut alert = self.board().alert(id)?;
        if alert.status == AgentStatus::Done {
            alert.held = self
                .refinements(Some(id))
                .get(id)
                .is_some_and(|r| r.status == "background");
        }
        let store = self.store();
        let session = store.session(id).ok()?;
        let workspace = store
            .workspace(&session.workspace_id)
            .map(|w| w.name.clone())
            .unwrap_or_default();
        let session = session.clone();
        drop(store);
        let branch = session.worktree.as_ref().map(|worktree| {
            self.git
                .get(&badge_key(&session))
                .and_then(|git| git.branch)
                .unwrap_or_else(|| worktree.branch.clone())
        });
        let ask = self
            .telemetry()
            .snapshot(&session.id)
            .and_then(|snap| snap.ask)
            .map(|ask| ask.text);
        Some(crate::notify::Subject {
            session_id: session.id,
            session: session.name,
            workspace,
            branch,
            kind: session.kind,
            alert,
            ask,
        })
    }

    pub fn turn_state(&self, id: &str) -> Option<(AgentStatus, u64)> {
        self.board().alert(id).map(|a| (a.status, a.spell))
    }

    pub fn at_rest_since(&self, id: &str) -> Option<u64> {
        let (status, spell) = self.turn_state(id)?;
        let background = self
            .refinements(Some(id))
            .get(id)
            .is_some_and(|r| r.status == "background");
        (matches!(status, AgentStatus::Done | AgentStatus::Idle) && !background).then_some(spell)
    }

    pub fn with_parent_statuses(&self, events: Vec<HubEvent>) -> Vec<HubEvent> {
        if !events.iter().any(|e| matches!(e, HubEvent::Status { .. })) {
            return events;
        }
        let store = self.store();
        let sessions = store.sessions();
        let mut out: Vec<HubEvent> = Vec::with_capacity(events.len());
        for event in events {
            let moved = match &event {
                HubEvent::Status { session_id } => Some(session_id.clone()),
                _ => None,
            };
            out.push(event);
            let Some(mut at) = moved else { continue };
            let mut seen = std::collections::HashSet::from([at.clone()]);
            while let Some(parent) = sessions
                .iter()
                .find(|s| s.id == at)
                .and_then(|s| super::endings::effective_parent(s, sessions))
            {
                if !seen.insert(parent.clone()) {
                    break;
                }
                let push = HubEvent::Status {
                    session_id: parent.clone(),
                };
                out.retain(|e| *e != push);
                out.push(push);
                at = parent;
            }
        }
        out
    }

    pub fn agent_status(&self, id: &str) -> Option<StatusView> {
        let refine = self.refinements(Some(id)).remove(id);
        self.board().status(id, Audience::Anyone, refine)
    }

    pub(super) fn own_status(&self, id: &str) -> Option<StatusView> {
        let refine = self.telemetry_statuses(&[id]).remove(id);
        self.board().status(id, Audience::Anyone, refine)
    }

    pub(super) fn batch_agent_status(
        &self,
        id: &str,
        batch: &mut Option<Refinements>,
    ) -> Option<StatusView> {
        let refine = batch.get_or_insert_with(|| self.refinements(None));
        self.board()
            .status(id, Audience::Anyone, refine.get(id).copied())
    }

    fn telemetry_statuses(&self, ids: &[&str]) -> Refinements {
        let now = crate::telemetry::now_ms();
        self.telemetry
            .refinements(ids)
            .into_iter()
            .filter(|(_, (status, since))| {
                *status != "compacting" || now - since < COMPACT_STALE_MS
            })
            .map(|(id, (status, _))| (id, Refinement { status }))
            .collect()
    }

    pub(crate) fn refinements(&self, only: Option<&str>) -> Refinements {
        if let Some(id) = only {
            if self.board().generation(id).is_none() {
                return Refinements::new();
            }
            let own = self.telemetry_statuses(&[id]);
            if own.get(id).is_none_or(|r| r.status != "done") {
                return own;
            }
        }
        let ids = self.board().tracked();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut refine = self.telemetry_statuses(&ids);
        if refine.values().any(|r| r.status == "done") {
            self.hold_for_children(&mut refine);
        }
        if let Some(id) = only {
            refine.retain(|key, _| key == id);
        }
        refine
    }

    fn hold_for_children(&self, refine: &mut Refinements) {
        let parents: Vec<(String, String)> = {
            let store = self.store();
            let sessions = store.sessions();
            sessions
                .iter()
                .filter(|s| s.state == crate::state::SessionState::Running)
                .filter_map(|s| {
                    super::endings::effective_parent(s, sessions).map(|p| (s.id.clone(), p))
                })
                .collect()
        };
        if !parents.is_empty() {
            let board = self.board();
            crate::status::hold_for_children(refine, &parents, |id| {
                board.alert(id).map(|a| a.status)
            });
        }
    }

    fn graded(&self) -> Graded {
        let store = self.store();
        let mut graded = Graded::default();
        for fanout in store.fanouts() {
            graded
                .sessions
                .extend(fanout.graded_sessions().map(str::to_owned));
            if fanout.needs_you() {
                *graded
                    .fanouts
                    .entry(fanout.workspace_id.clone())
                    .or_default() += 1;
            }
        }
        graded
    }

    pub fn status_snapshot(&self, client: &str) -> Snapshot {
        let graded = self.graded();
        let refine = self.refinements(None);
        self.board()
            .snapshot(Audience::Client(client), &graded, &refine)
    }

    pub(crate) fn statuses_for<'a>(
        &self,
        client: &str,
        ids: impl Iterator<Item = &'a str>,
    ) -> crate::status::StatusUpdates {
        let mut ids = ids.peekable();
        let Some(first) = ids.next() else {
            return Default::default();
        };
        if ids.peek().is_none() {
            return self
                .status_for(client, first)
                .map(|s| (first.to_owned(), s))
                .into_iter()
                .collect();
        }
        let graded = self.graded();
        let refine = self.refinements(None);
        let board = self.board();
        let snapshot = board.snapshot(Audience::Client(client), &graded, &refine);
        std::iter::once(first)
            .chain(ids)
            .filter_map(|id| {
                let workspace = board.workspace_of(id)?;
                let view = snapshot.sessions.get(id)?;
                let rollup = snapshot.workspaces.get(workspace).copied();
                Some((id.to_owned(), (view.clone(), workspace.to_owned(), rollup)))
            })
            .collect()
    }

    pub fn status_for(
        &self,
        client: &str,
        session_id: &str,
    ) -> Option<(StatusView, String, Option<AgentStatus>)> {
        let graded = self.graded();
        let refine = self.refinements(None);
        let board = self.board();
        let view = board.status(
            session_id,
            Audience::Client(client),
            refine.get(session_id).copied(),
        )?;
        let workspace = board.workspace_of(session_id)?.to_owned();
        let rollup = board.workspace_status(&workspace, Audience::Client(client), &graded, &refine);
        Some((view, workspace, rollup))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StatusChange {
    status: AgentStatus,
    previous: Option<AgentStatus>,
    seen: Option<bool>,
    turn_finished: bool,
}

fn status_changes(
    finished: bool,
    mut previous: Option<AgentStatus>,
    shown: AgentStatus,
) -> Vec<StatusChange> {
    let mut out = Vec::new();
    if finished {
        let seen = shown != AgentStatus::Done;
        out.push(StatusChange {
            status: AgentStatus::Done,
            previous,
            seen: Some(seen),
            turn_finished: !seen,
        });
        previous = Some(AgentStatus::Done);
    }
    if previous != Some(shown) {
        out.push(StatusChange {
            status: shown,
            previous,
            seen: None,
            turn_finished: finished,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{AgentStatus::*, StatusChange, status_changes};

    #[test]
    fn batched_statuses_match_individual_views_for_seen_and_missing_sessions() {
        use crate::status::Signal;
        let dir = tempfile::tempdir().unwrap();
        let mut options = crate::HubOptions::new(dir.path().join("state"));
        options.claude_config_dir = Some(dir.path().join("claude-config"));
        options.codex_home = Some(dir.path().join("codex-home"));
        options.gemini_home = Some(dir.path().join("gemini-home"));
        options.import_root = Some(dir.path().join("home/code"));
        let hub = crate::Hub::open(options).unwrap();
        {
            let mut board = hub.board();
            for (id, workspace, signal) in [
                ("done", "w", Signal::Done),
                ("idle", "w", Signal::Ready),
                ("blocked", "other", Signal::Blocked),
            ] {
                let key = board.track(id, workspace).unwrap();
                board.apply(id, key.generation, signal, None);
            }
            let viewer = board.connect("seen");
            board.view_many(viewer, &["done"]);
        }
        for client in ["seen", "new"] {
            let ids = ["done", "idle", "blocked", "missing", "done"];
            let updates = hub.statuses_for(client, ids.into_iter());
            for id in ids {
                assert_eq!(updates.get(id), hub.status_for(client, id).as_ref());
            }
        }
        hub.note_typing("blocked", b"x");
        hub.note_typing("idle", b"x");
        assert_eq!(hub.queue_runtime().draft_chars("blocked"), 0);
        assert_eq!(hub.queue_runtime().draft_chars("idle"), 1);
        hub.shutdown(std::time::Duration::from_secs(5));
    }

    fn change(
        status: crate::status::AgentStatus,
        previous: Option<crate::status::AgentStatus>,
        seen: Option<bool>,
        turn_finished: bool,
    ) -> StatusChange {
        StatusChange {
            status,
            previous,
            seen,
            turn_finished,
        }
    }

    #[test]
    fn a_finished_turn_says_done_once_and_turn_finished_marks_what_it_shows() {
        assert_eq!(
            status_changes(true, Some(Working), Done),
            [change(Done, Some(Working), Some(false), true)]
        );
        assert_eq!(
            status_changes(true, Some(Working), Idle),
            [
                change(Done, Some(Working), Some(true), false),
                change(Idle, Some(Done), None, true),
            ]
        );
        assert_eq!(
            status_changes(true, Some(Done), Done),
            [change(Done, Some(Done), Some(false), true)]
        );
        assert_eq!(
            status_changes(false, Some(Working), Blocked),
            [change(Blocked, Some(Working), None, false)]
        );
        assert!(status_changes(false, Some(Idle), Idle).is_empty());
    }
}
