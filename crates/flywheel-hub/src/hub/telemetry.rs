use super::Hub;
use crate::agent::{self, SessionKind};
use crate::report::{self, Report};
use crate::state::SessionRecord;
use crate::telemetry::{Draft, Telemetry, What, claude, now_ms};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

#[derive(Default)]
pub(super) struct Capture {
    url: RwLock<Option<String>>,
    status_lines: Mutex<HashSet<String>>,
    claude_version: Mutex<Option<(u32, u32, u32)>>,
    ended_by: Mutex<std::collections::HashMap<String, String>>,
    pub(super) token: Mutex<Option<String>>,
}

pub const CLAUDE_VERSION_FILE: &str = "claude-version";

impl Capture {
    pub(super) fn load(state_dir: &Path) -> Self {
        let seen = std::fs::read_to_string(state_dir.join(CLAUDE_VERSION_FILE))
            .ok()
            .and_then(|text| agent::parse_claude_version(&text));
        Self {
            claude_version: Mutex::new(seen),
            ..Self::default()
        }
    }
}

const ASSUMED_WINDOW: u64 = 200_000;
const ASSUMED_LONG_WINDOW: u64 = 1_000_000;

impl Hub {
    pub fn telemetry(&self) -> &Arc<Telemetry> {
        &self.telemetry
    }

    pub(crate) fn watch_engine(&self) -> &crate::watch::Engine {
        &self.watches
    }

    pub fn set_agent_url(&self, url: String) {
        *self
            .capture
            .url
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(url);
    }

    pub(crate) fn agent_url(&self) -> Option<String> {
        self.capture
            .url
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn steering(
        &self,
        record: &SessionRecord,
        model: Option<&str>,
    ) -> Option<crate::queue::Steering> {
        use crate::queue::{Steering, Submit};
        if record.fallback_command.is_some() || record.ending.is_some() {
            return None;
        }
        let lead = {
            let store = self.store();
            super::endings::effective_parent(record, store.sessions())
        };
        let (plain, urgent) = match record.kind {
            SessionKind::Codex => (Some(Submit::Enter), Some(Submit::Enter)),
            SessionKind::Claude => {
                let send_now = record
                    .command
                    .first()
                    .and_then(|program| self.claude_version_of(program))
                    .is_some_and(|v| v >= agent::CLAUDE_SEND_NOW_SINCE)
                    .then_some(Submit::SendNow);
                let haiku = model.is_some_and(|m| m.to_ascii_lowercase().contains("haiku"));
                (if haiku { send_now } else { Some(Submit::Enter) }, send_now)
            }
            SessionKind::Shell => return None,
        };
        Some(Steering {
            lead,
            plain,
            urgent,
        })
    }

    pub(crate) fn claude_version_of(&self, program: &str) -> Option<(u32, u32, u32)> {
        agent::which_agent(program)
            .and_then(|path| agent::installed_claude_version(&path))
            .or_else(|| {
                *self
                    .capture
                    .claude_version
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            })
    }

    fn note_claude_version(&self, payload: &serde_json::Value) {
        let Some(seen) = payload
            .get("version")
            .and_then(serde_json::Value::as_str)
            .and_then(agent::parse_claude_version)
        else {
            return;
        };
        let mut known = self
            .capture
            .claude_version
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *known != Some(seen) {
            *known = Some(seen);
            let text = format!("{}.{}.{}\n", seen.0, seen.1, seen.2);
            let path = self.options.state_dir.join(CLAUDE_VERSION_FILE);
            if let Err(e) = crate::auth::write_private(&path, text.as_bytes()) {
                eprintln!("fw hub: cannot save {}: {e}", path.display());
            }
        }
    }

    pub fn agent_authenticated(&self, session: &str, secret: &str) -> bool {
        self.board().authenticate(session, secret).is_some()
    }

    pub fn hook_report(
        &self,
        session: &str,
        secret: &str,
        payload: serde_json::Value,
    ) -> Result<(), String> {
        let str_of = |key: &str| {
            payload
                .get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let event = str_of("hook_event_name").ok_or("the hook payload names no hook_event_name")?;
        let detail = (event == "Notification")
            .then(|| str_of("notification_type"))
            .flatten();
        self.handle_report(Report {
            session: session.to_owned(),
            secret: secret.to_owned(),
            source: SessionKind::Claude.as_str().to_owned(),
            event,
            detail,
            payload: Some(report::fit_payload(payload, report::MAX_REPORT_BYTES / 2)),
        })
    }

    pub(crate) fn record_declared(&self, session: &str, tool: &str, args: &serde_json::Value) {
        let kind = match self.store().session(session) {
            Ok(record) => record.kind,
            Err(_) => return,
        };
        if kind != SessionKind::Codex {
            return;
        }
        let name = format!("mcp__{}__{tool}", crate::telemetry::mcp::SERVER_NAME);
        let id = format!("mcp-{}", crate::state::new_id());
        let at = now_ms();
        let mut drafts = claude::hook(
            "PreToolUse",
            &serde_json::json!({"tool_name": name, "tool_use_id": id, "tool_input": args}),
            at,
        );
        drafts.extend(claude::hook(
            "PostToolUse",
            &serde_json::json!({"tool_name": name, "tool_use_id": id}),
            at,
        ));
        self.telemetry.record(session, drafts);
    }

    pub(super) fn record_report(
        &self,
        session: &str,
        kind: SessionKind,
        event: &str,
        payload: &serde_json::Value,
    ) -> bool {
        if kind != SessionKind::Claude {
            return false;
        }
        if event == claude::STATUS_LINE_EVENT {
            self.note_claude_version(payload);
            self.capture
                .status_lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(session.to_owned());
            self.telemetry
                .record(session, claude::status_line(payload, now_ms()));
            return true;
        }
        let relayed = event == "UserPromptSubmit"
            && payload
                .get("prompt")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|prompt| !self.note_prompt(session, prompt));
        let mut drafts = claude::hook(event, payload, now_ms());
        if relayed {
            mark_relayed(&mut drafts);
        }
        if event == "UserPromptSubmit"
            && let Some(prompt) = payload.get("prompt").and_then(serde_json::Value::as_str)
        {
            self.mark_sender(&mut drafts, prompt);
        }
        if event == "UserPromptSubmit"
            && let Some(prompt) = payload.get("prompt").and_then(serde_json::Value::as_str)
        {
            self.note_answer_prompt(session, prompt);
        } else {
            self.note_answer_turn_end(session, &drafts);
        }
        if let Ok(record) = self.store().session(session) {
            name_session(&mut drafts, SessionKind::Claude, record);
        }
        let rate_limited = drafts
            .iter()
            .any(|d| matches!(d.what, What::RateLimited { .. }));
        self.telemetry.record(session, drafts);
        if rate_limited {
            self.arm_rate_limit_resume(session);
        } else if event == "UserPromptSubmit" {
            self.drop_rate_limit_resume(session);
        }
        false
    }

    pub(crate) fn record_rollout(&self, record: &SessionRecord, drafts: Vec<Draft>) {
        let (ends, mut drafts): (Vec<Draft>, Vec<Draft>) = drafts
            .into_iter()
            .partition(|d| matches!(d.what, What::BackgroundFinished { .. }));
        self.telemetry.record(&record.id, ends);
        if drafts.is_empty() {
            return;
        }
        name_session(&mut drafts, SessionKind::Codex, record);
        if let Some(title) = drafts.iter().find_map(|d| match &d.what {
            What::TurnStarted { title, .. } => Some(title.clone()),
            _ => None,
        }) {
            self.note_answer_prompt(&record.id, &title);
            if !self.note_prompt(&record.id, &title) {
                mark_relayed(&mut drafts);
            }
        }
        self.note_answer_turn_end(&record.id, &drafts);
        if drafts.iter().any(|d| matches!(d.what, What::Usage { .. })) {
            let priced = self
                .commands
                .usage(record, chrono::Local::now().date_naive())
                .filter(|view| view.total.priced)
                .map(|view| view.total.cost_usd);
            for draft in &mut drafts {
                if let What::Usage { cost_usd, .. } = &mut draft.what {
                    *cost_usd = priced;
                }
            }
        }
        self.telemetry.record_log(&record.id, drafts);
    }

    pub(crate) fn record_usage_fallback(&self, record: &SessionRecord) {
        if record.kind != SessionKind::Claude
            || self
                .capture
                .status_lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&record.id)
        {
            return;
        }
        let Some(view) = self
            .commands
            .usage(record, chrono::Local::now().date_naive())
        else {
            return;
        };
        let now = now_ms();
        let tokens = &view.total.tokens;
        let mut drafts = vec![Draft::new(
            now,
            What::Usage {
                input: tokens.input,
                output: tokens.output,
                cache_read: tokens.cache_read,
                cache_write: tokens.cache_write_5m + tokens.cache_write_1h,
                cost_usd: view.total.priced.then_some(view.total.cost_usd),
            },
        )];
        if let Some(last) = &view.last_turn {
            let tokens = &last.tokens;
            let used =
                tokens.input + tokens.cache_read + tokens.cache_write_5m + tokens.cache_write_1h;
            drafts.push(Draft::new(
                now,
                What::ContextUsage {
                    used,
                    window: assumed_window(used),
                    exact: false,
                },
            ));
        }
        self.telemetry.record(&record.id, drafts);
    }

    pub(super) fn note_ending(&self, id: &str, by: &crate::state::Actor) {
        self.capture
            .ended_by
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned(), by.tag());
    }

    pub(super) fn take_ending(&self, id: &str) -> Option<String> {
        self.capture
            .ended_by
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
    }

    pub(super) fn record_exit(&self, id: &str, reason: &str, by: Option<String>) {
        self.capture
            .status_lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        if self.telemetry.snapshot(id).is_some() {
            self.telemetry.record(
                id,
                vec![Draft::new(
                    now_ms(),
                    What::SessionFinished {
                        reason: Some(reason.to_owned()),
                        by,
                    },
                )],
            );
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LanesView {
    pub total: u64,
    pub placed: u64,
    pub runs: u64,
    pub lanes: Vec<crate::telemetry::lanes::Lane>,
}

impl Hub {
    pub fn name_batches(&self, batches: &mut [crate::telemetry::BatchRollup]) {
        let own = self.telemetry.host();
        let store = self.store();
        for batch in batches {
            if batch.host == own
                && let Some(parent) = &batch.parent
            {
                batch.parent_name = store.session(parent).ok().map(|r| r.name.clone());
            }
        }
    }

    pub fn lanes(
        &self,
        host: Option<String>,
        since: Option<i64>,
    ) -> Result<LanesView, crate::telemetry::StoreError> {
        use crate::telemetry::lanes::{self, Known};
        let mut page = self.telemetry.fleet(&crate::telemetry::FleetQuery {
            host,
            active_since: since,
            limit: crate::telemetry::store::FLEET_PAGE_MAX,
            rollup: true,
            ..Default::default()
        })?;
        self.name_batches(&mut page.batches);
        let own = self.telemetry.host().to_owned();
        let known: Vec<Known> = {
            let store = self.store();
            page.sessions
                .iter()
                .map(|snap| {
                    let record = (snap.host == own)
                        .then(|| store.session(&snap.session).ok())
                        .flatten();
                    Known {
                        project: record
                            .and_then(|r| store.workspace(&r.workspace_id).ok())
                            .map(|w| w.name.clone()),
                        seen: None,
                    }
                })
                .collect()
        };
        let sessions: Vec<_> = page
            .sessions
            .into_iter()
            .zip(known)
            .map(|(mut snap, mut known)| {
                if snap.host == own
                    && let Some(view) = self.agent_status(&snap.session)
                {
                    known.seen = Some(view.status == crate::status::AgentStatus::Idle);
                    use crate::status::State;
                    if !matches!(view.state, State::Done | State::Idle | State::Unknown) {
                        view.state.as_str().clone_into(&mut snap.status);
                    }
                }
                (snap, known)
            })
            .collect();
        let runs: u64 = page.batches.iter().map(|b| b.sessions).sum();
        Ok(LanesView {
            total: page.total,
            placed: sessions.len() as u64,
            runs,
            lanes: lanes::lanes(sessions, page.batches, now_ms()),
        })
    }
}

pub(super) fn assumed_window(used: u64) -> u64 {
    if used > ASSUMED_WINDOW {
        ASSUMED_LONG_WINDOW
    } else {
        ASSUMED_WINDOW
    }
}

fn links_of(record: &SessionRecord) -> crate::telemetry::SessionLinks {
    crate::telemetry::SessionLinks {
        continues: record.continues.clone(),
        opened_by: record.opened_by.clone(),
        ..Default::default()
    }
}

impl Hub {
    fn note_answer_turn_end(&self, session: &str, drafts: &[Draft]) {
        for draft in drafts {
            match &draft.what {
                What::TurnFinished { ending, .. } => {
                    self.note_answer_end(session, ending.as_deref())
                }
                What::TurnFailed { .. } => self.note_answer_failed(session),
                _ => {}
            }
        }
    }
}

impl Hub {
    fn mark_sender(&self, drafts: &mut [Draft], prompt: &str) {
        let from = {
            let store = self.store();
            let sessions = store.sessions();
            match crate::holds::sender_of_prompt(prompt, |n| {
                sessions.iter().any(|known| known.name == n)
            }) {
                crate::holds::Sender::Agent(name) => sessions
                    .iter()
                    .filter(|s| s.name == name)
                    .max_by_key(|s| (s.state.is_running(), s.created_at))
                    .map(|s| s.id.clone()),
                _ => None,
            }
        };
        let Some(from) = from else { return };
        let no_reply = crate::holds::fyi_prompt(prompt);
        for draft in drafts {
            if let What::TurnStarted {
                from: sender, fyi, ..
            } = &mut draft.what
            {
                *sender = Some(from.clone());
                *fyi = no_reply;
            }
        }
    }
}

fn mark_relayed(drafts: &mut [Draft]) {
    for draft in drafts {
        if let What::TurnStarted { relayed, .. } = &mut draft.what {
            *relayed = true;
        }
    }
}

fn name_session(drafts: &mut Vec<Draft>, kind: SessionKind, record: &SessionRecord) {
    let Some(first) = drafts.first().map(|d| d.ts) else {
        return;
    };
    let name = Some(crate::telemetry::summary::text(&record.name));
    let cwd = Some(crate::telemetry::summary::text(
        &record.cwd.to_string_lossy(),
    ));
    let mut named = false;
    for draft in drafts.iter_mut() {
        if let What::SessionStarted {
            label, dir, links, ..
        } = &mut draft.what
        {
            label.clone_from(&name);
            dir.clone_from(&cwd);
            *links = Some(links_of(record));
            named = true;
        }
    }
    if !named {
        drafts.insert(
            0,
            Draft::new(
                first,
                What::SessionStarted {
                    harness: kind.as_str().to_owned(),
                    conversation: None,
                    model: None,
                    label: name,
                    dir: cwd,
                    links: Some(links_of(record)),
                    source: None,
                },
            ),
        );
    }
}
