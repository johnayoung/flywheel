use super::Hub;
use crate::agent::{self, SessionKind};
use crate::state::SessionRecord;
use crate::telemetry::{Draft, Telemetry, What, now_ms};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

#[derive(Default)]
pub(super) struct Capture {
    url: RwLock<Option<String>>,
    pub(super) status_lines: Mutex<HashSet<String>>,
    pub(super) claude_version: Mutex<Option<(u32, u32, u32)>>,
    pub(super) codex_hooks: Mutex<super::agents::codex::KnownHooks>,
    limits: Mutex<std::collections::HashMap<String, String>>,
    ended_by: Mutex<std::collections::HashMap<String, String>>,
    pub(super) token: Mutex<Option<String>>,
    pub(super) gemini: Mutex<std::collections::HashMap<String, crate::telemetry::gemini::Track>>,
    pub(super) codex_ends: Mutex<std::collections::HashMap<String, Draft>>,
    pub(super) codex_missed: Mutex<std::collections::HashMap<String, HashSet<String>>>,
    pub(super) connecting: Mutex<HashSet<String>>,
}

pub const CLAUDE_VERSION_FILE: &str = "claude-version";

impl Capture {
    pub(super) fn load(state_dir: &Path) -> Self {
        let seen = std::fs::read_to_string(state_dir.join(CLAUDE_VERSION_FILE))
            .ok()
            .and_then(|text| agent::parse_version(&text));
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
            SessionKind::Codex | SessionKind::Gemini => (Some(Submit::Enter), Some(Submit::Enter)),
            SessionKind::Claude => self.claude_submits(record, model),
            SessionKind::Shell => return None,
        };
        Some(Steering {
            lead,
            plain,
            urgent,
        })
    }

    pub fn agent_authenticated(&self, session: &str, secret: &str) -> bool {
        self.board().authenticate(session, secret).is_some()
    }

    pub(crate) fn record_rollout(&self, record: &SessionRecord, drafts: Vec<Draft>) {
        let (mut ends, mut drafts): (Vec<Draft>, Vec<Draft>) = drafts
            .into_iter()
            .partition(|d| matches!(d.what, What::BackgroundFinished { .. }));
        if record.kind == SessionKind::Codex {
            ends.retain(|end| {
                matches!(&end.what, What::BackgroundFinished { task, .. }
                    if self.telemetry.knows_command(&record.id, task))
            });
        }
        self.telemetry.record(&record.id, ends);
        let hooked = self.telemetry.hooked(&record.id);
        if hooked {
            self.recover_lost_end(record, &drafts, false);
            let now = self.telemetry.snapshot(&record.id);
            drafts = crate::telemetry::codex::beside_hooks(
                drafts,
                now.as_ref().and_then(|snap| snap.turn_started),
                now.as_ref().map_or(0, |snap| snap.last_ts),
            );
        }
        if drafts.is_empty() {
            return;
        }
        let failed = drafts
            .iter()
            .any(|d| matches!(d.what, What::TurnFailed { .. }));
        let limited = drafts
            .iter()
            .any(|d| failed && matches!(d.what, What::RateLimited { .. }));
        name_session(&mut drafts, record.kind, record);
        for draft in &mut drafts {
            if draft.agent.is_none()
                && let What::TurnStarted {
                    title,
                    relayed,
                    from: None,
                    fyi: false,
                } = &mut draft.what
                && !*relayed
                && !title.is_empty()
            {
                self.note_answer_prompt(&record.id, title);
                *relayed = !self.note_prompt(&record.id, title, draft.operator_prompt.as_deref());
            }
        }
        self.note_answer_turn_end(&record.id, &drafts);
        if drafts.iter().any(|d| matches!(d.what, What::Usage { .. })) {
            let counted = self.counted_usage(record);
            for draft in &mut drafts {
                if let Some(counted) = &counted
                    && matches!(draft.what, What::Usage { .. })
                {
                    draft.what = counted.clone();
                }
            }
        }
        self.telemetry.record_log(&record.id, drafts);
        if hooked && limited {
            self.arm_rate_limit_resume(&record.id);
        }
        if hooked && failed {
            self.turn_failed(&record.id, record.kind);
        }
    }

    pub(super) fn note_limits(&self, session: &str, limits: Option<String>) {
        let mut known = self
            .capture
            .limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match limits {
            Some(limits) => known.insert(session.to_owned(), limits),
            None => known.remove(session),
        };
    }

    pub(super) fn limits_of(&self, session: &str) -> Option<String> {
        self.capture
            .limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session)
            .cloned()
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
        self.capture
            .codex_ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.note_limits(id, None);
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
        let mut refinements = None;
        let sessions: Vec<_> = page
            .sessions
            .into_iter()
            .zip(known)
            .map(|(mut snap, mut known)| {
                if snap.host == own
                    && let Some(view) = self.batch_agent_status(&snap.session, &mut refinements)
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
    pub(super) fn note_answer_turn_end(&self, session: &str, drafts: &[Draft]) {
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
    pub(super) fn mark_sender(&self, drafts: &mut [Draft], prompt: &str) {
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

pub(super) fn mark_relayed(drafts: &mut [Draft]) {
    for draft in drafts {
        if let What::TurnStarted { relayed, .. } = &mut draft.what {
            *relayed = true;
        }
    }
}

pub(super) fn name_session(drafts: &mut Vec<Draft>, kind: SessionKind, record: &SessionRecord) {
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
