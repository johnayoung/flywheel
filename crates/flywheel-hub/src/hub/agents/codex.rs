use super::{Hub, Wiring, options_of};
use crate::agent::codex as cli;
use crate::conversations::{self, Conversation};
use crate::state::SessionRecord;
use crate::telemetry::{claude, now_ms};
use std::path::Path;

impl Hub {
    pub(super) fn wire_codex(
        &self,
        record: &SessionRecord,
        wiring: &Wiring<'_>,
        argv: &mut Vec<String>,
    ) -> bool {
        let home = self.options.codex_home.as_deref();
        let theirs = cli::user_instructions(home);
        argv.extend(cli::launch_args(
            wiring.report,
            wiring.hub_url,
            theirs.as_deref(),
            wiring.lead,
        ));
        if let Some(dir) = wiring.artifacts {
            argv.extend(cli::writable_root_args(home, dir));
        }
        argv.extend(options_of(record).args(record.kind));
        if let Some(thread) = record.agent_session_id.as_deref().filter(|_| wiring.resume) {
            argv.extend(cli::resume_args(thread));
        }
        wiring.resume
    }

    pub(super) fn codex_rollout_exists(&self, thread: &str) -> bool {
        self.options
            .codex_home
            .as_deref()
            .and_then(|home| cli::rollout(home, thread))
            .is_some()
    }

    pub(super) fn codex_conversations(&self, folder: &Path, limit: usize) -> Vec<Conversation> {
        self.options
            .codex_home
            .as_deref()
            .map(|home| conversations::codex::list(home, folder, limit))
            .unwrap_or_default()
    }

    pub(super) fn synthesize_hub_call(&self, session: &str, tool: &str, args: &serde_json::Value) {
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
}
