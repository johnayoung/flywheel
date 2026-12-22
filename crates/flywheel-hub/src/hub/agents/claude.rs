use super::super::telemetry::{CLAUDE_VERSION_FILE, assumed_window, mark_relayed, name_session};
use super::{Hub, Wiring, options_of};
use crate::agent::{self, SessionKind, claude as cli};
use crate::conversations::{self, Conversation};
use crate::hub::loops::UNTRUSTED;
use crate::queue::Submit;
use crate::report::{self, Report};
use crate::state::SessionRecord;
use crate::telemetry::{Draft, What, claude, now_ms};
use std::path::Path;
use std::sync::PoisonError;

impl Hub {
    pub(super) fn wire_claude(
        &self,
        record: &SessionRecord,
        wiring: &Wiring<'_>,
        argv: &mut Vec<String>,
        env: &mut Vec<(String, String)>,
    ) -> bool {
        if wiring.spec_author {
            env.push((cli::NO_AUTO_MEMORY_ENV.to_owned(), "1".to_owned()));
        }
        let mut resuming = wiring.resume;
        if let Some(conversation) = &record.agent_session_id {
            let exists = self.claude_transcript_exists(record, conversation);
            resuming |= exists;
            let theirs = cli::user_settings(self.options.claude_config_dir.as_deref(), &record.cwd);
            let version = argv
                .first()
                .and_then(|program| self.claude_version_of(program));
            let takes = |since| version.is_some_and(|v| v >= since);
            let http_hooks = wiring.hub_url.is_some()
                && !theirs.restricts_http_hooks
                && takes(cli::HTTP_HOOKS_SINCE);
            argv.extend(cli::launch_args(
                conversation,
                exists,
                &cli::Wiring {
                    report: wiring.report,
                    hub_url: wiring.hub_url,
                    http_hooks,
                    status_line: theirs.status_line.as_ref(),
                    autocompact: takes(cli::AUTOCOMPACT_SINCE).then_some(cli::AUTOCOMPACT_WINDOW),
                    artifacts: wiring.artifacts,
                    lead_instructions: wiring.lead,
                },
            ));
        }
        if wiring.spec_author {
            argv.push(cli::NO_SKILLS_FLAG.to_owned());
        }
        argv.extend(options_of(record).args(record.kind));
        resuming
    }

    pub(super) fn claude_transcript_exists(
        &self,
        record: &SessionRecord,
        conversation: &str,
    ) -> bool {
        self.options
            .claude_config_dir
            .as_deref()
            .and_then(|dir| cli::transcript(dir, &record.cwd, conversation))
            .is_some()
    }

    pub(super) fn claude_transcript_filed(&self, id: &str, cwd: &Path) -> bool {
        self.options
            .claude_config_dir
            .as_deref()
            .is_some_and(|dir| {
                dir.join("projects")
                    .join(cli::project_dir_name(cwd))
                    .join(format!("{id}.jsonl"))
                    .is_file()
            })
    }

    pub(super) fn claude_conversations(&self, folder: &Path, limit: usize) -> Vec<Conversation> {
        self.options
            .claude_config_dir
            .as_deref()
            .map(|dir| conversations::claude::list(dir, folder, limit))
            .unwrap_or_default()
    }

    pub(in crate::hub) fn claude_submits(
        &self,
        record: &SessionRecord,
        model: Option<&str>,
    ) -> (Option<Submit>, Option<Submit>) {
        let send_now = record
            .command
            .first()
            .and_then(|program| self.claude_version_of(program))
            .is_some_and(|v| v >= cli::SEND_NOW_SINCE)
            .then_some(Submit::SendNow);
        let haiku = model.is_some_and(|m| m.to_ascii_lowercase().contains("haiku"));
        (if haiku { send_now } else { Some(Submit::Enter) }, send_now)
    }

    fn claude_version_of(&self, program: &str) -> Option<(u32, u32, u32)> {
        agent::which_agent(program)
            .and_then(|path| cli::installed_version(&path))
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
            .and_then(agent::parse_version)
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

    pub(super) fn record_claude_report(
        &self,
        session: &str,
        event: &str,
        payload: &serde_json::Value,
    ) -> bool {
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
        self.record_hooks(SessionKind::Claude, session, event, payload);
        false
    }

    pub(super) fn record_hooks(
        &self,
        kind: SessionKind,
        session: &str,
        event: &str,
        payload: &serde_json::Value,
    ) {
        let relayed = event == "UserPromptSubmit"
            && payload
                .get("prompt")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|prompt| !self.note_prompt(session, prompt));
        let mut drafts = claude::hook(event, payload, now_ms());
        for draft in &mut drafts {
            if let What::SessionStarted { harness, .. } = &mut draft.what {
                kind.as_str().clone_into(harness);
            }
        }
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
            name_session(&mut drafts, kind, record);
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
    }

    pub(super) fn claude_usage_fallback(&self, record: &SessionRecord) {
        if self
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
}

pub(super) fn trust(config_dir: Option<&Path>, folder: &Path, dir: &Path) -> Result<(), String> {
    let Some(config_dir) = config_dir else {
        return Ok(());
    };
    let path = match (config_dir.file_name(), config_dir.parent()) {
        (Some(name), Some(home)) if name == ".claude" => home.join(".claude.json"),
        _ => config_dir.join(".claude.json"),
    };
    let Some(mut config) = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return Ok(());
    };
    if !crate::loops::claude_trusts(&config, folder) {
        return Err(format!(
            "{UNTRUSTED}: Claude Code has not trusted {} (accept its trust dialog once in a \
             session there, then start the loop)",
            folder.display()
        ));
    }
    let Some(key) = dir.to_str() else {
        return Ok(());
    };
    if !crate::loops::trust_in_claude(&mut config, key) {
        return Ok(());
    }
    let text = serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.fw-hub-{}", std::process::id()));
    let written = std::fs::write(&tmp, text)
        .and_then(|()| {
            let mode = std::fs::metadata(&path)?.permissions();
            std::fs::set_permissions(&tmp, mode)
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "trusting {} in {}: {e}",
            dir.display(),
            path.display()
        ));
    }
    Ok(())
}
