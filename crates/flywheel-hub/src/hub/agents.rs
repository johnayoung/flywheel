mod claude;
mod codex;
mod gemini;

use super::Hub;
use crate::agent::{AgentLaunch, SessionKind};
use crate::conversations::Conversation;
use crate::pty::PtySession;
use crate::report::Report;
use crate::state::SessionRecord;
use std::path::Path;
use std::sync::Arc;

pub(super) struct Wiring<'a> {
    pub report: Option<&'a [String]>,
    pub hub_url: Option<&'a str>,
    pub secret: &'a str,
    pub artifacts: Option<&'a Path>,
    pub lead: Option<&'a str>,
    pub spec_author: bool,
    pub resume: bool,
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
    ) -> bool {
        match record.kind {
            SessionKind::Claude => self.wire_claude(record, wiring, argv, env),
            SessionKind::Codex => self.wire_codex(record, wiring, argv),
            SessionKind::Gemini => self.wire_gemini(record, wiring, argv, env),
            SessionKind::Shell => wiring.resume,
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
            SessionKind::Gemini => self.trust_in_gemini(folder, dir),
            SessionKind::Codex | SessionKind::Shell => Ok(()),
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
            Some(SessionKind::Claude) => {
                crate::agent::claude::compacted(&report.event, report.payload.as_ref())
            }
            Some(SessionKind::Gemini) => self.gemini_compacted(report),
            Some(SessionKind::Codex | SessionKind::Shell) | None => false,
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
        if kind.traits().hides_hub_calls {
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
            SessionKind::Gemini => {
                self.record_hooks(kind, session, event, payload);
                false
            }
            SessionKind::Codex | SessionKind::Shell => false,
        }
    }

    pub(crate) fn record_usage_fallback(&self, record: &SessionRecord) {
        match record.kind {
            SessionKind::Claude => self.claude_usage_fallback(record),
            SessionKind::Gemini => self.gemini_usage(record),
            SessionKind::Codex | SessionKind::Shell => {}
        }
    }
}
