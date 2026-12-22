use super::{Hub, Wiring, options_of};
use crate::agent::codex::{self as cli, hooks};
use crate::agent::{self, SessionKind};
use crate::conversations::{self, Conversation};
use crate::hub::loops::UNTRUSTED;
use crate::state::SessionRecord;
use crate::telemetry::{claude, codex, now_ms};
use std::path::Path;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

const CODEX_HOOKS_FILE: &str = "codex-hooks.json";

const LOOKUP_RETRY: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub(in crate::hub) struct KnownHooks {
    trust: Option<hooks::Trust>,
    failed: Option<(Instant, String)>,
}

impl Hub {
    pub(super) fn wire_codex(
        &self,
        record: &SessionRecord,
        wiring: &Wiring<'_>,
        argv: &mut Vec<String>,
    ) -> bool {
        let home = self.options.codex_home.as_deref();
        let theirs = cli::user_instructions(home);
        let hooks = match (argv.first(), wiring.report.filter(|r| !r.is_empty())) {
            (Some(program), Some(report)) => self.codex_hooks(program, report),
            _ => Err(None),
        };
        self.note_limits(&record.id, hooks.as_ref().err().cloned().flatten());
        argv.extend(cli::launch_args(&cli::Wiring {
            report: wiring.report,
            hub_url: wiring.hub_url,
            hooks: hooks.as_ref().ok(),
            theirs: theirs.as_deref(),
            artifacts: wiring.artifacts,
            lead: wiring.lead,
        }));
        if let Some(dir) = wiring.artifacts {
            argv.extend(cli::writable_root_args(home, dir));
        }
        if record.labels.contains_key("loop")
            && let (Some(home), Some(worktree)) = (home, &record.worktree)
            && cli::trusts(home, &worktree.repo)
        {
            argv.extend(cli::trust_args(&worktree.path));
        }
        argv.extend(options_of(record).args(record.kind));
        if let Some(thread) = record.agent_session_id.as_deref().filter(|_| wiring.resume) {
            argv.extend(cli::resume_args(thread));
        }
        wiring.resume
    }

    fn codex_hooks(
        &self,
        program: &str,
        report: &[String],
    ) -> Result<hooks::Trust, Option<String>> {
        let path = agent::which_agent(program).ok_or(None)?;
        let version = hooks::installed_version(&path).ok_or_else(|| {
            Some(
                "the hub cannot tell this Codex's version: its status comes from the screen \
                 (`fw hub doctor` checks it)"
                    .to_owned(),
            )
        })?;
        if let Some(old) = hooks::too_old(version) {
            return Err(Some(old));
        }
        let mut known = self
            .capture
            .codex_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let file = self.options.state_dir.join(CODEX_HOOKS_FILE);
        if known.trust.is_none() {
            known.trust = std::fs::read(&file)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        }
        if let Some(trust) = known.trust.as_ref().filter(|t| t.covers(version, report)) {
            return Ok(trust.clone());
        }
        if let Some((at, why)) = &known.failed
            && at.elapsed() < LOOKUP_RETRY
        {
            return Err(Some(why.clone()));
        }
        let home = self.options.codex_home.as_deref().filter(|h| h.is_dir());
        match hooks::look_up(&path, home.map(Path::as_os_str), version, report) {
            Ok(trust) => {
                match serde_json::to_vec(&trust) {
                    Ok(bytes) => {
                        if let Err(e) = crate::auth::write_private(&file, &bytes) {
                            eprintln!("fw hub: cannot save {}: {e}", file.display());
                        }
                    }
                    Err(e) => eprintln!("fw hub: cannot save Codex's hook hashes: {e}"),
                }
                known.trust = Some(trust.clone());
                known.failed = None;
                Ok(trust)
            }
            Err(e) => {
                let why = format!(
                    "the hub's Codex hooks are off: {e}. Status comes from the screen \
                     (`fw hub doctor` checks it)"
                );
                eprintln!("fw hub: {why}");
                known.failed = Some((Instant::now(), why.clone()));
                Err(Some(why))
            }
        }
    }

    pub(super) fn record_codex_report(
        &self,
        session: &str,
        event: &str,
        payload: &serde_json::Value,
    ) {
        if event == "notify" {
            return;
        }
        let drafts = codex::hook(event, payload, now_ms());
        if drafts.is_empty() {
            return;
        }
        let prompt = (event == "UserPromptSubmit")
            .then(|| payload.get("prompt").and_then(serde_json::Value::as_str))
            .flatten();
        self.record_hook(session, SessionKind::Codex, prompt, drafts);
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

pub(super) fn trust(home: Option<&Path>, folder: &Path) -> Result<(), String> {
    match home {
        Some(home) if !cli::trusts(home, folder) => Err(format!(
            "{UNTRUSTED}: Codex has not trusted {} (accept its trust dialog once in a session \
             there, then start the loop)",
            folder.display()
        )),
        _ => Ok(()),
    }
}
