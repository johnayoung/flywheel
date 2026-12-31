pub(in crate::hub) mod menu;

use super::{Hub, Wiring, options_of};
use crate::agent::codex::{self as cli, commit_access, hooks};
use crate::agent::{self, SessionKind};
use crate::conversations::{self, Conversation};
use crate::git::WorktreeRef;
use crate::hub::endings::descendants;
use crate::hub::loops::UNTRUSTED;
use crate::report::{LOST_AFTER, Report};
use crate::state::SessionRecord;
use crate::telemetry::reduce::BACKGROUND_LOST;
use crate::telemetry::{Draft, What, claude, codex, now_ms};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

const CODEX_HOOKS_FILE: &str = "codex-hooks.json";

const CALL_ENV: &[u8] = b"CODEX_TOOL_CALL_ID=";

const MAX_META_BYTES: u64 = 1024 * 1024;

const LOOKUP_RETRY: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub(in crate::hub) struct KnownHooks {
    trust: Option<BTreeMap<PathBuf, hooks::Trust>>,
    failed: HashMap<PathBuf, (Instant, String)>,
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
            (Some(program), Some(report)) => {
                let at = wiring.login.and_then(|l| l.codex_home.as_deref()).or(home);
                self.codex_hooks(program, report, at)
            }
            _ => Err(None),
        };
        let commits = self.codex_commits(
            record,
            wiring.cut_worktree,
            argv.first().map(String::as_str),
        );
        let no_commits = commits
            .as_ref()
            .err()
            .map(|why| format!("Codex's sandbox lets this session edit but not commit: {why}"));
        let limits: Vec<String> = hooks
            .as_ref()
            .err()
            .cloned()
            .flatten()
            .into_iter()
            .chain(no_commits)
            .collect();
        self.note_limits(&record.id, (!limits.is_empty()).then(|| limits.join("\n")));
        argv.extend(cli::launch_args(&cli::Wiring {
            report: wiring.report,
            hub_url: wiring.hub_url,
            hooks: hooks.as_ref().ok(),
            trusted: wiring.login.map(|l| &l.trusted_hooks),
            theirs: theirs.as_deref(),
            artifacts: wiring.artifacts,
            lead: wiring.lead,
        }));
        let mut options = options_of(record);
        if let Ok(Some(files)) = commits {
            argv.extend(commit_access::args(files, home, wiring.artifacts));
            options.sandbox = None;
        } else if let Some(dir) = wiring.artifacts {
            argv.extend(cli::writable_root_args(home, dir));
        }
        if record.labels.contains_key("loop")
            && let (Some(home), Some(worktree)) = (home, &record.worktree)
            && cli::trusts(home, &worktree.repo)
        {
            argv.extend(cli::trust_args(&worktree.path));
        }
        argv.extend(cli::compact_args(home));
        if wiring.spec_author {
            argv.extend(cli::NO_SKILLS_ARGS.map(str::to_owned));
        }
        argv.extend(options.args(record.kind));
        if let Some(thread) = record.agent_session_id.as_deref().filter(|_| wiring.resume) {
            argv.extend(cli::resume_args(thread));
        }
        wiring.resume
    }

    fn codex_commits(
        &self,
        record: &SessionRecord,
        cut: Option<&WorktreeRef>,
        program: Option<&str>,
    ) -> Result<Option<commit_access::Access>, String> {
        let home = self.options.codex_home.as_deref();
        let Some(worktree) = cut.filter(|w| {
            record.cwd.starts_with(&w.path)
                && commit_access::writes_workspace(&options_of(record), home, &w.path)
        }) else {
            return Ok(None);
        };
        let version = program
            .and_then(agent::which_agent)
            .and_then(|path| hooks::installed_version(&path));
        if !commit_access::supported(version) {
            return Ok(None);
        }
        commit_access::access(&worktree.path, &worktree.branch).map(Some)
    }

    pub(in crate::hub) fn codex_compacts_at(&self, window: u64) -> u64 {
        let limit = cli::user_compact_limit(self.options.codex_home.as_deref());
        cli::compacts_at(window, limit.unwrap_or(cli::COMPACT_LIMIT))
    }

    fn codex_hooks(
        &self,
        program: &str,
        report: &[String],
        home: Option<&Path>,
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
        let known = &mut *known;
        let trusts = known.trust.get_or_insert_with(|| {
            std::fs::read(&file)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default()
        });
        let home = home.filter(|h| h.is_dir());
        let at = home.map(Path::to_path_buf).unwrap_or_default();
        if let Some(trust) = trusts.get(&at).filter(|t| t.covers(version, report)) {
            return Ok(trust.clone());
        }
        if let Some((when, why)) = known.failed.get(&at)
            && when.elapsed() < LOOKUP_RETRY
        {
            return Err(Some(why.clone()));
        }
        match hooks::look_up(&path, home.map(Path::as_os_str), version, report) {
            Ok(trust) => {
                trusts.retain(|home, _| home.is_dir());
                trusts.insert(at.clone(), trust.clone());
                match serde_json::to_vec(&trusts) {
                    Ok(bytes) => {
                        if let Err(e) = crate::auth::write_private(&file, &bytes) {
                            eprintln!("fw hub: cannot save {}: {e}", file.display());
                        }
                    }
                    Err(e) => eprintln!("fw hub: cannot save Codex's hook hashes: {e}"),
                }
                known.failed.remove(&at);
                Ok(trust)
            }
            Err(e) => {
                let why = format!(
                    "the hub's Codex hooks are off: {e}. Status comes from the screen \
                     (`fw hub doctor` checks it)"
                );
                eprintln!("fw hub: {why}");
                known.failed.insert(at, (Instant::now(), why.clone()));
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
        let mut drafts = codex::hook(event, payload, now_ms());
        for draft in &mut drafts {
            if let What::SubagentStarted { kind, .. } = &mut draft.what
                && let Some(name) = subagent_name(payload)
            {
                *kind = Some(name);
            }
        }
        if drafts.is_empty() {
            return;
        }
        if drafts
            .iter()
            .any(|d| matches!(d.what, What::TurnFinished { .. }))
        {
            let mut left = self.codex_left_running(session);
            left.append(&mut drafts);
            drafts = left;
        }
        self.record_hook(session, SessionKind::Codex, event, payload, drafts);
    }

    fn codex_left_running(&self, session: &str) -> Vec<Draft> {
        let record = self.store().session(session).cloned();
        if let Ok(record) = record {
            self.refresh_commands(&record);
        }
        let running = self.codex_calls_running(session);
        self.telemetry
            .left_running(session, codex::COMMAND_TOOL)
            .into_iter()
            .filter(|(task, _)| running.contains(task))
            .map(|(task, summary)| {
                Draft::new(
                    now_ms(),
                    What::BackgroundStarted {
                        task,
                        tool: codex::COMMAND_TOOL.to_owned(),
                        summary,
                        timeout_ms: None,
                    },
                )
            })
            .collect()
    }

    fn codex_calls_running(&self, session: &str) -> HashSet<String> {
        let leader = self
            .live_session(session)
            .filter(|pty| pty.exit_info().is_none())
            .and_then(|pty| pty.pid());
        leader
            .map(descendants)
            .unwrap_or_default()
            .into_iter()
            .filter_map(call_of)
            .collect()
    }

    pub(crate) fn end_lost_codex_commands(&self, record: &SessionRecord) {
        if record.kind != SessionKind::Codex {
            return;
        }
        let shown = self
            .telemetry
            .shells_running(&record.id, codex::COMMAND_TOOL);
        let running = if shown.is_empty() {
            HashSet::new()
        } else {
            self.codex_calls_running(&record.id)
        };
        let mut missed = self
            .capture
            .codex_missed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = missed.remove(&record.id).unwrap_or_default();
        let (lost, once): (HashSet<String>, HashSet<String>) = shown
            .into_iter()
            .filter(|task| !running.contains(task))
            .partition(|task| before.contains(task));
        if !once.is_empty() {
            missed.insert(record.id.clone(), once);
        }
        drop(missed);
        if lost.is_empty() {
            return;
        }
        let ends = lost
            .into_iter()
            .map(|task| {
                Draft::new(
                    now_ms(),
                    What::BackgroundFinished {
                        task,
                        status: BACKGROUND_LOST.to_owned(),
                        queued: false,
                    },
                )
            })
            .collect();
        self.telemetry.record(&record.id, ends);
    }

    pub(super) fn codex_lost_end(
        &self,
        record: &SessionRecord,
        read: &[Draft],
        open: bool,
        at_once: bool,
    ) -> Vec<Report> {
        let mut ends = self
            .capture
            .codex_ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let turn = self
            .telemetry
            .snapshot(&record.id)
            .and_then(|snap| snap.turn_started)
            .filter(|_| open);
        let ends_open_turn = |end: &Draft| turn.is_some_and(|started| started <= end.ts);
        let mut at_once = at_once;
        for draft in read {
            if matches!(draft.what, What::TurnStarted { .. }) {
                if ends.get(&record.id).is_some_and(ends_open_turn) {
                    at_once = true;
                } else {
                    ends.remove(&record.id);
                }
            } else if matches!(draft.what, What::TurnFinished { .. }) {
                ends.insert(record.id.clone(), draft.clone());
            }
        }
        let Some(end) = ends.get(&record.id) else {
            return Vec::new();
        };
        let still_open = ends_open_turn(end);
        if still_open && !at_once && now_ms() - end.ts < LOST_AFTER.as_millis() as i64 {
            return Vec::new();
        }
        let Some(end) = ends.remove(&record.id).filter(|_| still_open) else {
            return Vec::new();
        };
        let What::TurnFinished { ending, .. } = end.what else {
            return Vec::new();
        };
        let event = if ending.is_some() {
            "Stop"
        } else {
            "Interrupt"
        };
        vec![Report {
            session: record.id.clone(),
            secret: String::new(),
            source: record.kind.as_str().to_owned(),
            event: event.to_owned(),
            detail: None,
            payload: Some(serde_json::json!({
                "session_id": record.agent_session_id,
                "last_assistant_message": ending,
            })),
        }]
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

fn call_of(pid: u32) -> Option<String> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|b| *b == 0)
        .find_map(|var| var.strip_prefix(CALL_ENV))
        .map(|id| String::from_utf8_lossy(id).into_owned())
}

fn subagent_name(payload: &serde_json::Value) -> Option<String> {
    let file = std::fs::File::open(cli::subagent_rollout(payload)?).ok()?;
    let mut first = Vec::new();
    BufReader::new(file.take(MAX_META_BYTES))
        .read_until(b'\n', &mut first)
        .ok()?;
    let line: serde_json::Value = serde_json::from_slice(&first).ok()?;
    let meta = line
        .get("payload")
        .filter(|_| line["type"] == "session_meta")?;
    let path = meta["agent_path"].as_str().unwrap_or("");
    let name = path.rsplit('/').next().unwrap_or("").trim();
    let name = Some(name)
        .filter(|n| !n.is_empty())
        .or_else(|| meta["agent_nickname"].as_str())?;
    Some(crate::telemetry::summary::text(name)).filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "01a29f6a-4b94-7c12-a556-9d5bd8264667";

    fn started(dir: &Path, meta: &serde_json::Value) -> serde_json::Value {
        let path = dir.join(format!("rollout-2026-12-22T15-21-13-{THREAD}.jsonl"));
        let line = serde_json::json!({"type": "session_meta", "payload": meta});
        std::fs::write(&path, format!("{line}\n{{\"type\":\"event_msg\"}}\n")).unwrap();
        serde_json::json!({
            "agent_id": THREAD, "agent_type": "default", "transcript_path": path
        })
    }

    #[test]
    fn a_subagent_is_named_as_codex_named_its_task() {
        let dir = tempfile::tempdir().unwrap();
        let named = |meta: serde_json::Value| subagent_name(&started(dir.path(), &meta));
        assert_eq!(
            named(serde_json::json!({
                "id": THREAD, "agent_path": "/root/read_readme", "agent_nickname": "Planck"
            }))
            .as_deref(),
            Some("read_readme")
        );
        assert_eq!(
            named(serde_json::json!({"id": THREAD, "agent_nickname": "Planck"})).as_deref(),
            Some("Planck")
        );
        assert_eq!(named(serde_json::json!({"id": THREAD})), None);
        let gone = serde_json::json!({
            "agent_id": THREAD, "transcript_path": dir.path().join("rollout-none.jsonl")
        });
        assert_eq!(subagent_name(&gone), None);
    }
}
