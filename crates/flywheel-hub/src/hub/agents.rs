mod claude;
pub(super) mod codex;
mod gemini;

use super::telemetry::{mark_relayed, name_session};
use super::{Hub, HubError};
use crate::agent::{AgentLaunch, SessionKind};
use crate::changes::Change;
use crate::conversations::Conversation;
use crate::git::WorktreeRef;
use crate::pty::PtySession;
use crate::report::Report;
use crate::state::SessionRecord;
use crate::status::AgentStatus;
use crate::telemetry::{Draft, What, now_ms};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) struct Wiring<'a> {
    pub report: Option<&'a [String]>,
    pub login: Option<&'a crate::accounts::Launch>,
    pub hub_url: Option<&'a str>,
    pub secret: &'a str,
    pub artifacts: Option<&'a Path>,
    pub lead: Option<&'a str>,
    pub review_checkout: Option<&'a Path>,
    pub cut_worktree: Option<&'a WorktreeRef>,
    pub spec_author: bool,
    pub resume: bool,
}

pub(super) struct Standing {
    pub top_level: bool,
    pub review_checkout: Option<PathBuf>,
    pub cut_worktree: Option<WorktreeRef>,
}

pub(super) fn cut_worktree(record: &SessionRecord, changes: &[Change]) -> Option<WorktreeRef> {
    record.worktree.clone().filter(|w| {
        !changes
            .iter()
            .any(|adopted| adopted.worktree.path == w.path)
    })
}

fn options_of(record: &SessionRecord) -> AgentLaunch {
    record.launch.clone().unwrap_or_default()
}

impl Hub {
    pub(super) fn wire_agent(
        &self,
        record: &SessionRecord,
        wiring: &Wiring<'_>,
        argv: &mut Vec<String>,
        env: &mut Vec<(String, String)>,
    ) -> Result<bool, HubError> {
        match record.kind {
            SessionKind::Claude => self.wire_claude(record, wiring, argv, env),
            SessionKind::Codex => Ok(self.wire_codex(record, wiring, argv)),
            SessionKind::Gemini => self.wire_gemini(record, wiring, argv, env),
            SessionKind::Shell => Ok(wiring.resume),
        }
    }

    pub(super) fn review_checkout(&self, record: &SessionRecord) -> Option<PathBuf> {
        match record.kind {
            SessionKind::Gemini => self.gemini_review_checkout(record),
            SessionKind::Claude | SessionKind::Codex | SessionKind::Shell => None,
        }
    }

    pub(super) fn conversation_exists(&self, record: &SessionRecord) -> bool {
        let Some(conversation) = record.agent_session_id.as_deref() else {
            return false;
        };
        match record.kind {
            SessionKind::Claude => self.claude_transcript_exists(record, conversation),
            SessionKind::Codex => self.codex_rollout_exists(conversation),
            SessionKind::Gemini => self.gemini_transcript_exists(conversation),
            SessionKind::Shell => false,
        }
    }

    pub(super) fn conversation_filed(&self, kind: SessionKind, id: &str, cwd: &Path) -> bool {
        match kind {
            SessionKind::Claude => self.claude_transcript_filed(id, cwd),
            SessionKind::Codex => self.codex_rollout_exists(id),
            SessionKind::Gemini => self.gemini_transcript_exists(id),
            SessionKind::Shell => false,
        }
    }

    pub(super) fn list_conversations(
        &self,
        kind: SessionKind,
        folder: &Path,
        limit: usize,
    ) -> Option<Vec<Conversation>> {
        match kind {
            SessionKind::Claude => Some(self.claude_conversations(folder, limit)),
            SessionKind::Codex => Some(self.codex_conversations(folder, limit)),
            SessionKind::Gemini => Some(self.gemini_conversations(folder, limit)),
            SessionKind::Shell => None,
        }
    }

    pub(super) fn trust_worktree(
        &self,
        kind: SessionKind,
        folder: &Path,
        dir: &Path,
    ) -> Result<(), String> {
        match kind {
            SessionKind::Claude => {
                claude::trust(self.options.claude_config_dir.as_deref(), folder, dir)
            }
            SessionKind::Codex => codex::trust(self.options.codex_home.as_deref(), folder),
            SessionKind::Gemini => self.trust_in_gemini(folder, dir),
            SessionKind::Shell => Ok(()),
        }
    }

    pub(super) fn translated(&self, kind: SessionKind, report: Report) -> Vec<Report> {
        match kind {
            SessionKind::Gemini => self.translate_gemini(&report),
            SessionKind::Claude | SessionKind::Codex | SessionKind::Shell => vec![report],
        }
    }

    pub(super) fn compacted(&self, report: &Report) -> bool {
        match SessionKind::parse(&report.source) {
            Some(SessionKind::Claude | SessionKind::Codex) => {
                crate::agent::claude::compacted(&report.event, report.payload.as_ref())
            }
            Some(SessionKind::Gemini) => self.gemini_compacted(report),
            Some(SessionKind::Shell) | None => false,
        }
    }

    pub(super) fn connect_tools(
        self: &Arc<Self>,
        kind: SessionKind,
        id: &str,
        session: &Arc<PtySession>,
    ) {
        match kind {
            SessionKind::Gemini => self.connect_gemini_tools(id, session),
            SessionKind::Claude | SessionKind::Codex | SessionKind::Shell => {}
        }
    }

    pub(crate) fn record_declared(&self, session: &str, tool: &str, args: &serde_json::Value) {
        let kind = match self.store().session(session) {
            Ok(record) => record.kind,
            Err(_) => return,
        };
        if kind.traits().hides_hub_calls && !self.telemetry.hooked(session) {
            self.synthesize_hub_call(session, tool, args);
        }
    }

    pub(super) fn record_report(
        &self,
        session: &str,
        kind: SessionKind,
        event: &str,
        payload: &serde_json::Value,
    ) -> bool {
        match kind {
            SessionKind::Claude => self.record_claude_report(session, event, payload),
            SessionKind::Codex => {
                self.record_codex_report(session, event, payload);
                false
            }
            SessionKind::Gemini => {
                self.record_gemini_report(session, event, payload);
                false
            }
            SessionKind::Shell => false,
        }
    }

    fn record_hook(
        &self,
        session: &str,
        kind: SessionKind,
        event: &str,
        payload: &serde_json::Value,
        mut drafts: Vec<Draft>,
    ) {
        let prompt = (event == "UserPromptSubmit")
            .then(|| payload.get("prompt").and_then(serde_json::Value::as_str))
            .flatten();
        if let Some(prompt) = prompt {
            if !self.note_prompt(
                session,
                prompt,
                crate::holds::objective_text(prompt).as_deref(),
            ) {
                mark_relayed(&mut drafts);
            }
            self.mark_sender(&mut drafts, prompt);
            self.note_answer_prompt(session, prompt);
        } else {
            self.note_answer_turn_end(session, &drafts);
        }
        if let Ok(record) = self.store().session(session) {
            name_session(&mut drafts, kind, record);
        }
        let rate_limited = drafts
            .iter()
            .any(|d| matches!(d.what, What::RateLimited { .. }));
        self.telemetry.record(session, drafts);
        if rate_limited {
            self.arm_rate_limit_resume(session);
        } else if prompt.is_some() {
            self.drop_rate_limit_resume(session);
        }
    }

    pub(super) fn close_turn_before(&self, kind: SessionKind, report: &Report) {
        if kind != SessionKind::Codex || report.event != "UserPromptSubmit" {
            return;
        }
        let record = self.store().session(&report.session).cloned();
        if let Ok(record) = record {
            self.refresh_commands(&record);
            self.recover_lost_end(&record, &[], true);
        }
    }

    pub(super) fn recover_lost_end(&self, record: &SessionRecord, read: &[Draft], at_once: bool) {
        let generation = self.board().generation(&record.id);
        let status =
            generation.and_then(|generation| self.board().raw_status(&record.id, generation));
        let open = generation.filter(|_| {
            status.is_some_and(|(status, _, reported)| {
                !reported || matches!(status, AgentStatus::Working | AgentStatus::Blocked)
            })
        });
        let lost = match record.kind {
            SessionKind::Codex => self.codex_lost_end(record, read, open.is_some(), at_once),
            SessionKind::Gemini if open.is_some() => self.gemini_lost_end(record),
            SessionKind::Gemini | SessionKind::Claude | SessionKind::Shell => Vec::new(),
        };
        let Some(generation) = open else {
            return;
        };
        for report in lost {
            eprintln!(
                "fw hub: session {}: its turn ended and no hook said so: taking it as a lost {} \
                 report",
                record.id, report.event
            );
            if let Err(e) = self.take_report(record.kind, generation, &report) {
                eprintln!("fw hub: session {}: lost report not taken: {e}", record.id);
            }
        }
    }

    pub(crate) fn record_usage_fallback(&self, record: &SessionRecord) {
        match record.kind {
            SessionKind::Claude => self.claude_usage_fallback(record),
            SessionKind::Codex if !self.telemetry.hooked(&record.id) => {}
            SessionKind::Codex | SessionKind::Gemini => {
                let totals = self.counted_usage(record);
                self.telemetry.record(
                    &record.id,
                    totals
                        .into_iter()
                        .map(|what| Draft::new(now_ms(), what))
                        .collect(),
                );
            }
            SessionKind::Shell => {}
        }
    }

    pub(super) fn counted_usage(&self, record: &SessionRecord) -> Option<What> {
        let view = self
            .commands
            .usage(record, chrono::Local::now().date_naive())?;
        let tokens = &view.total.tokens;
        Some(What::Usage {
            input: tokens.input,
            output: tokens.output,
            cache_read: tokens.cache_read,
            cache_write: tokens.cache_write_5m + tokens.cache_write_1h,
            cost_usd: view.total.priced.then_some(view.total.cost_usd),
        })
    }
}
