use super::agents::codex::menu::Menu;
use super::starts::running_agent;
use super::{Hub, HubError};
use crate::agent::SessionKind;
use crate::broadcast::{Counts, TargetResult};
use crate::holds::{self, Decision, Hold, HoldKind, NewDecision};
use crate::needs::{Answer, AskAnswer};
use crate::perms::Folder;
use crate::perms::rule::Target;
use crate::perms::synth::Request;
use crate::state::{PendingEnd, PendingStart, SessionRecord, StateError};
use crate::status::AgentStatus;
use crate::telemetry::ask::{Ask, DIALOG};
use crate::telemetry::event::{AskChoice, AskKind, QuestionType};
use std::sync::{Arc, PoisonError};

const ONLY_IN_SESSION: [&str; 2] = [
    "asks what to do about invalid settings",
    "is not signed in: run `agy login` in a terminal, then relaunch this session",
];

pub(super) fn start_hold(from: &SessionRecord, pending: &PendingStart) -> Hold {
    let first = pending
        .prompt
        .as_deref()
        .and_then(|p| p.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("")
        .trim();
    let named = pending
        .name
        .as_deref()
        .map_or_else(String::new, |n| format!(" {n:?}"));
    Hold {
        id: format!("start:{}:{}", from.id, pending.id),
        kind: HoldKind::AwaitingApproval,
        cause: format!("start_session from {}", from.name),
        session: Some(from.id.clone()),
        session_name: Some(from.name.clone()),
        folder: None,
        question: holds::cap(
            &format!(
                "{} asks to start a {} session{named}: {first}",
                from.name,
                pending.kind.as_str()
            ),
            holds::TEXT_CAP,
        ),
        recommendation: None,
        answers: vec!["approve".into(), "decline".into()],
        since: pending.created_at.timestamp_millis(),
    }
}

pub(super) fn end_hold(from: &SessionRecord, pending: &PendingEnd, target: &str) -> Hold {
    let verb = if pending.replace.is_some() {
        "replace"
    } else {
        "end"
    };
    Hold {
        id: format!("end:{}:{}", from.id, pending.id),
        kind: HoldKind::AwaitingApproval,
        cause: format!("{verb}_session from {}", from.name),
        session: Some(from.id.clone()),
        session_name: Some(from.name.clone()),
        folder: None,
        question: format!("{} asks to {verb} {target}", from.name),
        recommendation: None,
        answers: vec!["approve".into(), "decline".into()],
        since: pending.created_at.timestamp_millis(),
    }
}

pub(super) fn stuck_hold(stuck: &super::leases::Stuck, name_of: &dyn Fn(&str) -> String) -> Hold {
    let span = super::starts::span;
    let typical = stuck.typical_ms.map_or_else(
        || "no history".to_owned(),
        |t| format!("typical {}", span(t)),
    );
    let doing = match stuck.doing.as_slice() {
        [] => String::new(),
        lines => format!(" Its process: {}.", lines.join(" / ")),
    };
    let session = stuck.waiting_sessions.first().cloned();
    Hold {
        id: format!("lease:{}:{}", stuck.lease.id, stuck.lease.granted_at),
        kind: HoldKind::AwaitingApproval,
        cause: format!("lease {} stuck", stuck.lease.resource),
        session_name: session.as_deref().map(name_of),
        session,
        folder: None,
        question: holds::cap(
            &format!(
                "{} held {} by {} ({typical}; stuck after {}) while {} wait{}.{doing} \
                 Release breaks the lease and sends SIGTERM to its process group.",
                stuck.lease.resource,
                span(stuck.held_ms),
                stuck.holder,
                span(stuck.threshold_ms),
                stuck.waiting.join(", "),
                if stuck.waiting.len() == 1 { "s" } else { "" },
            ),
            holds::TEXT_CAP,
        ),
        recommendation: None,
        answers: vec!["release".into(), "keep waiting".into()],
        since: stuck.lease.granted_at + stuck.threshold_ms,
    }
}

pub(super) fn credentials_hold(
    watch: &crate::watch::Watch,
    name_of: &dyn Fn(&str) -> String,
) -> Option<Hold> {
    let check = watch.check.as_ref()?;
    let last = check.last.as_ref()?;
    let sig = last.expired.as_ref()?;
    Some(Hold {
        id: format!("cred:{}:{}", watch.id, last.at.timestamp_millis()),
        kind: HoldKind::NeedsInput,
        cause: format!("credentials: {sig}"),
        session_name: Some(name_of(&watch.owner)),
        session: Some(watch.owner.clone()),
        folder: Some(check.dir.clone()),
        question: holds::cap(
            &format!(
                "{sig}: `{}` (watch {}) can no longer read what it watches. Log in again, \
                 then answer logged in: the hub runs the check at once. Its output: {}",
                check.command,
                watch.short(),
                last.output
            ),
            holds::TEXT_CAP,
        ),
        recommendation: Some("logged in".into()),
        answers: vec![CRED_RETRY.into(), CRED_STOP.into()],
        since: last.at.timestamp_millis(),
    })
}

const CRED_RETRY: &str = "logged in";
const CRED_STOP: &str = "stop watching";

pub(super) fn approval_decision(hold: Hold, answer: &str) -> NewDecision {
    NewDecision {
        hold: hold.id,
        kind: Some(hold.kind),
        cause: hold.cause,
        session: hold.session,
        session_name: hold.session_name,
        question: hold.question,
        recommendation: hold.recommendation,
        answer: answer.to_owned(),
        by: "operator".into(),
        batch: None,
    }
}

fn request_text(request: &Request) -> (String, String) {
    match &request.target {
        Target::Command { command } => {
            let program = command
                .split_whitespace()
                .find(|w| !w.contains('='))
                .unwrap_or("");
            (
                format!("{} {command}", request.tool),
                format!("{} {program}", request.tool).trim().to_owned(),
            )
        }
        Target::Edit { path } | Target::Read { path } => (
            format!("{} {}", request.tool, request.edited(path)),
            request.tool.clone(),
        ),
        Target::Fetch { url } => {
            let host = crate::perms::rule::url_host(url).unwrap_or_default();
            (
                format!("{} {url}", request.tool),
                format!("{} {host}", request.tool).trim().to_owned(),
            )
        }
        Target::Tool { name } => (name.clone(), name.clone()),
    }
}

fn refuses(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "no" | "decline" | "deny"
    )
}

fn permission_answers(kind: SessionKind) -> Vec<String> {
    let mut answers = vec!["yes".to_owned()];
    if kind.traits().no_ends_turn {
        answers.push("no".into());
    }
    answers
}

pub(crate) fn permission_decision(
    record: &SessionRecord,
    request: &Request,
    answer: &str,
) -> NewDecision {
    let (question, cause) = request_text(request);
    NewDecision {
        hold: format!("perm:{}:{}", record.id, request.key),
        kind: Some(HoldKind::Permission),
        cause,
        session: Some(record.id.clone()),
        session_name: Some(record.name.clone()),
        question: holds::cap(&question, holds::TEXT_CAP),
        recommendation: None,
        answer: answer.to_owned(),
        by: "operator".into(),
        batch: None,
    }
}

const EVENT_ANSWER_CAP: usize = 2000;

impl Hub {
    pub fn decisions(&self) -> &holds::DecisionStore {
        &self.decisions
    }

    pub fn record_decision(&self, mut new: NewDecision) -> Option<Decision> {
        if new.batch.is_none() {
            new.batch = self.take_batch(&new.hold);
        }
        let at = chrono::Utc::now().timestamp_millis();
        match self.decisions.record(&new, at) {
            Ok(decision) => {
                let session = decision
                    .session
                    .as_deref()
                    .and_then(|id| self.event_session(id))
                    .unwrap_or(serde_json::Value::Null);
                self.emit_lifecycle(
                    "decision.made",
                    serde_json::json!({
                        "session": session,
                        "id": decision.id,
                        "hold": decision.hold,
                        "kind": decision.kind,
                        "cause": decision.cause,
                        "answer": holds::cap(&decision.answer, EVENT_ANSWER_CAP),
                        "by": decision.by,
                        "at": decision.at,
                        "batch": decision.batch,
                    }),
                );
                Some(decision)
            }
            Err(e) => {
                eprintln!("fw hub: could not record the decision on {}: {e}", new.hold);
                None
            }
        }
    }

    fn batches(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, String>> {
        self.batches.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_batch(&self, hold: &str) -> Option<String> {
        self.batches().remove(hold)
    }

    pub fn session_holds(&self) -> Vec<Hold> {
        let records: Vec<SessionRecord> = self.store().sessions().to_vec();
        let name_of = |id: &str| {
            records
                .iter()
                .find(|r| r.id == id)
                .map_or_else(|| format!("a removed session ({id})"), |r| r.name.clone())
        };
        let mut out = Vec::new();
        for record in &records {
            for pending in &record.start_requests {
                out.push(start_hold(record, pending));
            }
            for pending in &record.end_requests {
                out.push(end_hold(record, pending, &name_of(&pending.target)));
            }
            if !running_agent(record) {
                continue;
            }
            if let Some(hold) = self.blocked_hold(record) {
                out.push(hold);
            } else if let Some(hold) = self.ask_hold(record) {
                out.push(hold);
            }
        }
        out.extend(self.stuck_leases().iter().map(|s| stuck_hold(s, &name_of)));
        out.extend(
            self.watches(None)
                .iter()
                .filter_map(|w| credentials_hold(w, &name_of)),
        );
        out.extend(self.spec_holds());
        out
    }

    fn no_ends_turn(&self, session: &str) -> bool {
        self.store()
            .session(session)
            .is_ok_and(|r| r.kind.traits().no_ends_turn)
    }

    fn blocked_hold(&self, record: &SessionRecord) -> Option<Hold> {
        let status = self.agent_status(&record.id)?;
        if status.status != AgentStatus::Blocked || self.dialog_ask(&record.id).is_some() {
            return None;
        }
        let since = status.since.timestamp_millis();
        let base = |id: String, kind, cause: String, question: String, answers| Hold {
            id,
            kind,
            cause,
            session: Some(record.id.clone()),
            session_name: Some(record.name.clone()),
            folder: None,
            question: holds::cap(&question, holds::TEXT_CAP),
            recommendation: None,
            answers,
            since,
        };
        if let Some(first) = status.questions.first() {
            let question = first.question.clone();
            return Some(base(
                format!("dialog:{}:{since}", record.id),
                HoldKind::NeedsInput,
                holds::cause_of(&question),
                question,
                Vec::new(),
            ));
        }
        if let Some(request) = self.perms().pending_for(&record.id) {
            let (question, cause) = request_text(&request);
            return Some(base(
                format!("perm:{}:{}", record.id, request.key),
                HoldKind::Permission,
                cause,
                question,
                permission_answers(record.kind),
            ));
        }
        if let Some(menu) = self.menu_of(record) {
            let mut hold = base(
                format!("menu:{}:{since}", record.id),
                HoldKind::NeedsInput,
                holds::cause_of(&menu.question),
                String::new(),
                menu.options,
            );
            hold.question = menu.question;
            return Some(hold);
        }
        if let Some(detail) = status
            .detail
            .clone()
            .filter(|d| ONLY_IN_SESSION.contains(&d.as_str()))
        {
            return Some(base(
                format!("dialog:{}:{since}", record.id),
                HoldKind::NeedsInput,
                holds::cause_of(&detail),
                detail,
                Vec::new(),
            ));
        }
        let snap = self.telemetry().snapshot(&record.id);
        let tool = snap.as_ref().and_then(|s| s.blocked_tool.clone());
        let summary = snap
            .as_ref()
            .and_then(|s| s.tool.as_ref())
            .filter(|t| Some(&t.name) == tool.as_ref())
            .and_then(|t| t.summary.clone());
        let (question, cause) = match (&tool, &summary) {
            (Some(tool), Some(summary)) => {
                let program = summary.split_whitespace().next().unwrap_or("");
                (
                    format!("{tool} {summary}"),
                    format!("{tool} {program}").trim().to_owned(),
                )
            }
            (Some(tool), None) => (tool.clone(), tool.clone()),
            _ => {
                let detail = status.detail.unwrap_or_else(|| "waiting on you".into());
                (detail.clone(), holds::cause_of(&detail))
            }
        };
        Some(base(
            format!("perm:{}:{since}", record.id),
            HoldKind::Permission,
            cause,
            question,
            vec!["yes".into()],
        ))
    }

    fn menu_of(&self, record: &SessionRecord) -> Option<Menu> {
        (record.kind == SessionKind::Codex)
            .then(|| self.codex_menu(record))
            .flatten()
    }

    fn dialog_ask(&self, session: &str) -> Option<Ask> {
        self.telemetry()
            .snapshot(session)?
            .ask
            .filter(|ask| ask.source == DIALOG)
    }

    fn answer_dialog(
        &self,
        record: &SessionRecord,
        hold: Hold,
        ask: &Ask,
        request: &AskAnswer,
        text: &str,
    ) -> Result<(), HubError> {
        self.type_dialog_answer(record, &ask.questions, request)?;
        self.record_decision(approval_decision(hold, text));
        let note = request.note.as_deref().map_or("", str::trim);
        if !note.is_empty() {
            self.send_or_queue(&record.id, note).map_err(|e| {
                StateError::Conflict(format!("answered, but the note was not sent: {e}"))
            })?;
        }
        Ok(())
    }

    fn answer_dialog_hold(
        &self,
        record: &SessionRecord,
        hold: Hold,
        ask: &Ask,
        answer: &str,
    ) -> Result<(), HubError> {
        let [only] = ask.questions.as_slice() else {
            return Err(StateError::Invalid(format!(
                "{} asks {} questions: answer each one on its card",
                record.name,
                ask.questions.len()
            ))
            .into());
        };
        let label = |o: &AskChoice| o.label.eq_ignore_ascii_case(answer);
        let reply = match (only.options.iter().position(label), only.kind) {
            (Some(at), QuestionType::Multi) => Answer::picks(vec![at]),
            (Some(at), _) => Answer::pick(at),
            (None, _) => Answer::text(answer),
        };
        let request = AskAnswer {
            answers: vec![reply],
            ..AskAnswer::default()
        };
        self.answer_dialog(record, hold, ask, &request, answer)
    }

    pub(super) fn ask_hold(&self, record: &SessionRecord) -> Option<Hold> {
        let snap = self.telemetry().snapshot(&record.id)?;
        let asking = snap.status == "asking";
        if snap.continued_by.is_some() {
            return None;
        }
        let working = snap.status == "working";
        let ask = snap
            .ask
            .filter(|ask| asking || ask.source == DIALOG || (working && ask.live))?;
        if ask.kind == AskKind::Handoff {
            return None;
        }
        let question = match &ask.command {
            Some(command) => format!("{} (run: {command})", ask.text),
            None => ask.text.clone(),
        };
        let recommendation = ask
            .recommendation
            .clone()
            .or_else(|| crate::telemetry::ask::recommended_picks(&ask.questions))
            .or_else(|| {
                (ask.kind == AskKind::Decide)
                    .then(|| ask.options.first().cloned())
                    .flatten()
            });
        Some(Hold {
            id: format!("ask:{}:{}", record.id, ask.since),
            kind: ask.hold.unwrap_or(HoldKind::NeedsInput),
            cause: ask
                .cause
                .clone()
                .unwrap_or_else(|| holds::cause_of(&ask.text)),
            session: Some(record.id.clone()),
            session_name: Some(record.name.clone()),
            folder: None,
            question: holds::cap(&question, holds::TEXT_CAP),
            recommendation,
            answers: ask.options.clone(),
            since: ask.since,
        })
    }

    pub fn answer_ask(
        &self,
        session: &str,
        request: &AskAnswer,
    ) -> Result<serde_json::Value, HubError> {
        let record = self.store().session(session)?.clone();
        let gone = || -> HubError {
            StateError::NotFound(format!(
                "an open ask from {} (answered already, or gone)",
                record.name
            ))
            .into()
        };
        let hold = running_agent(&record)
            .then(|| self.ask_hold(&record))
            .flatten()
            .ok_or_else(gone)?;
        let ask = self
            .telemetry()
            .snapshot(&record.id)
            .and_then(|s| s.ask)
            .filter(|a| a.since == hold.since)
            .ok_or_else(gone)?;
        if request.since.is_some_and(|since| since != ask.since) {
            return Err(StateError::Conflict(format!(
                "{} asks something newer now ({}): answer that one",
                record.name, hold.id
            ))
            .into());
        }
        let text = crate::needs::reply(&ask.questions, request)
            .map_err(|p| HubError::from(StateError::Invalid(p.to_string())))?;
        if request.preview {
            return Ok(serde_json::json!({ "hold": hold.id, "text": text, "preview": true }));
        }
        if ask.source == DIALOG {
            let id = hold.id.clone();
            self.answer_dialog(&record, hold, &ask, request, &text)?;
            return Ok(serde_json::json!({
                "hold": id,
                "text": text,
                "counts": Counts { sent: 1, ..Counts::default() },
                "results": [TargetResult::sent(&record)],
            }));
        }
        let sent = self.broadcast(&crate::broadcast::BroadcastRequest {
            targets: vec![record.id.clone()],
            text: text.clone(),
            into_turn: ask.live,
            ask_since: Some(ask.since),
            ..crate::broadcast::BroadcastRequest::default()
        })?;
        let mut body = serde_json::to_value(&sent).unwrap_or_default();
        body["hold"] = serde_json::Value::String(hold.id);
        body["text"] = serde_json::Value::String(text);
        Ok(body)
    }

    pub fn answer_session_hold(
        self: &Arc<Self>,
        id: &str,
        answer: &str,
        batch: Option<&str>,
    ) -> Result<String, HubError> {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(StateError::Invalid("give an answer".into()).into());
        }
        if id.starts_with("spec:") {
            return Err(StateError::Invalid(
                "spec questions are answered in the Specs view".into(),
            )
            .into());
        }
        let mut parts = id.splitn(3, ':');
        let (prefix, session, rest) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let not_found = || -> HubError {
            StateError::NotFound(format!("the hold {id} (answered already, or gone)")).into()
        };
        if session.is_empty() || rest.is_empty() {
            return Err(not_found());
        }
        let current = self
            .session_holds()
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(not_found)?;
        let yes_no = |answer: &str| match answer.to_ascii_lowercase().as_str() {
            "approve" | "approved" | "yes" | "start" => Ok(true),
            "decline" | "declined" | "no" | "deny" => Ok(false),
            other => Err(HubError::from(StateError::Invalid(format!(
                "{other:?}: answer approve or decline"
            )))),
        };
        if let Some(batch) = batch {
            self.batches().insert(id.to_owned(), batch.to_owned());
        }
        let done = match prefix {
            "cred" => match answer.to_ascii_lowercase().as_str() {
                CRED_RETRY | "done" | "yes" | "retry" => self
                    .watch_run_now(session)
                    .map(|w| format!("watch {} runs again now", w.short())),
                CRED_STOP | "stop" | "unwatch" => self
                    .watch_remove(session)
                    .map(|w| format!("watch {} stopped", w.short())),
                other => Err(StateError::Invalid(format!(
                    "{other:?}: answer {CRED_RETRY} or {CRED_STOP}"
                ))
                .into()),
            }
            .inspect(|_| {
                self.record_decision(approval_decision(current.clone(), answer));
            }),
            "lease" => self.answer_stuck_lease(session, answer).inspect(|_| {
                self.record_decision(approval_decision(current.clone(), answer));
            }),
            "start" => {
                if yes_no(answer)? {
                    self.approve_start(session, rest, None, None)
                        .map(|view| format!("started {}", view.record.name))
                } else {
                    self.decline_start(session, rest)
                        .map(|()| "declined".to_owned())
                }
            }
            "end" => {
                if yes_no(answer)? {
                    self.approve_end(session, rest)
                        .map(|_| "approved".to_owned())
                } else {
                    self.decline_end(session, rest)
                        .map(|()| "declined".to_owned())
                }
            }
            "perm" if refuses(answer) && self.no_ends_turn(session) => {
                let record = self.store().session(session)?.clone();
                let folder = Folder::resolve(&record.cwd).map_err(StateError::Invalid)?;
                let (answered, note) = self.perms_refuse(&record, &folder, rest);
                if answered {
                    Ok(note)
                } else {
                    Err(StateError::Conflict(note).into())
                }
            }
            "perm" => {
                if !answer.eq_ignore_ascii_case("yes") {
                    Err(StateError::Invalid(
                        "a permission prompt takes yes here; answer anything else in the session"
                            .into(),
                    )
                    .into())
                } else {
                    let record = self.store().session(session)?.clone();
                    let folder = Folder::resolve(&record.cwd).map_err(StateError::Invalid)?;
                    let request = self.perms_request(&record, &folder);
                    let trusted = match request {
                        Some(_) => None,
                        None => self.trust_answer(&record),
                    };
                    let (answered, note) = match trusted {
                        Some((answered, note)) => {
                            if answered {
                                self.record_decision(approval_decision(
                                    current.clone(),
                                    "yes (once)",
                                ));
                            }
                            (answered, note)
                        }
                        None => {
                            if let (Some(batch), Some(request)) = (batch, request) {
                                self.batches().insert(
                                    format!("perm:{}:{}", record.id, request.key),
                                    batch.to_owned(),
                                );
                            }
                            self.perms_answer(&record, &folder, None)
                        }
                    };
                    if answered {
                        Ok(note)
                    } else {
                        Err(StateError::Conflict(note).into())
                    }
                }
            }
            "menu" => {
                let record = self.store().session(session)?.clone();
                self.answer_codex_menu(&record, &current.question, &current.answers, answer)
                    .inspect(|_| {
                        self.record_decision(approval_decision(current.clone(), answer));
                    })
            }
            "ask" => match self.dialog_ask(session) {
                Some(ask) => {
                    let record = self.store().session(session)?.clone();
                    self.answer_dialog_hold(&record, current.clone(), &ask, answer)
                        .map(|()| "sent".to_owned())
                }
                None => {
                    let live = self
                        .telemetry()
                        .snapshot(session)
                        .and_then(|snap| snap.ask)
                        .is_some_and(|ask| ask.live);
                    self.send_or_queue_answer(session, answer, current.since, live)
                        .map(|delivery| match delivery {
                            crate::queue::Delivery::Pasted { .. } => "sent".to_owned(),
                            crate::queue::Delivery::Queued { .. } => "queued".to_owned(),
                        })
                }
            },
            _ => Err(StateError::Invalid(format!(
                "{} shows a question dialog: answer it in the session",
                current.session_name.as_deref().unwrap_or("the session")
            ))
            .into()),
        };
        if prefix != "ask" || done.is_err() {
            self.take_batch(id);
        }
        self.batches()
            .retain(|key, _| !key.starts_with(&format!("perm:{session}:")));
        done
    }

    pub(super) fn note_prompt(&self, session: &str, prompt: &str, objective: Option<&str>) -> bool {
        let (record, by) = {
            let store = self.store();
            let sessions = store.sessions();
            let Some(record) = sessions.iter().find(|r| r.id == session).cloned() else {
                return true;
            };
            let sender =
                holds::sender_of_prompt(prompt, |n| sessions.iter().any(|known| known.name == n));
            let by = match sender {
                holds::Sender::Operator => "operator".to_owned(),
                holds::Sender::Agent(name) => {
                    let lead = super::endings::effective_owner(&record, sessions);
                    let leads = sessions
                        .iter()
                        .any(|s| s.name == name && lead.as_deref() == Some(s.id.as_str()));
                    if !leads {
                        return false;
                    }
                    format!("agent:{name}")
                }
                holds::Sender::Relay => return false,
            };
            (record, by)
        };
        if by == "operator"
            && let Some(prompt) = objective
        {
            self.note_objective(&record, prompt);
        }
        let ask = self.telemetry().snapshot(session).and_then(|snap| snap.ask);
        let Some(ask) = ask.filter(|ask| ask.source != DIALOG) else {
            return true;
        };
        let hold = self.ask_hold(&record);
        let id = format!("ask:{session}:{}", ask.since);
        let batch = self.take_batch(&id);
        self.batches()
            .retain(|key, _| !key.starts_with(&format!("ask:{session}:")));
        self.record_decision(NewDecision {
            hold: id,
            kind: Some(hold.as_ref().map_or(HoldKind::NeedsInput, |h| h.kind)),
            cause: hold
                .as_ref()
                .map_or_else(|| holds::cause_of(&ask.text), |h| h.cause.clone()),
            session: Some(record.id.clone()),
            session_name: Some(record.name.clone()),
            question: hold
                .as_ref()
                .map_or_else(|| ask.text.clone(), |h| h.question.clone()),
            recommendation: hold.and_then(|h| h.recommendation),
            answer: prompt.trim().to_owned(),
            by,
            batch,
        });
        true
    }

    pub(crate) fn note_permission_moved_on(&self, session: &str, request: &Request) {
        let Ok(record) = self.store().session(session).cloned() else {
            return;
        };
        self.record_decision(permission_decision(
            &record,
            request,
            "answered in the terminal",
        ));
    }
}
