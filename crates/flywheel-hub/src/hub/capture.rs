use super::Hub;
use crate::auth;
use crate::telemetry::{Draft, SessionLinks, What, claude, now_ms, summary};
use crate::usage::{self, SessionUsage};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

pub const CAPTURE_TOKEN_FILE: &str = "capture-token";
const TOKEN_BYTES: usize = 32;
pub const CAPTURED_PREFIX: &str = "cc-";
const BATCH_MAX_CHARS: usize = 80;
const TRANSCRIPT_MAX_BYTES: u64 = 256 * 1024 * 1024;
const SUBAGENTS_MAX: usize = 256;

#[derive(Debug, Default, Clone)]
pub struct CaptureFrom {
    pub parent: Option<String>,
    pub batch: Option<String>,
    pub budget: Option<String>,
}

impl Hub {
    pub fn capture_token(&self) -> Result<String, String> {
        let mut held = self
            .capture
            .token
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = held.as_ref() {
            return Ok(token.clone());
        }
        let path = self.options.state_dir.join(CAPTURE_TOKEN_FILE);
        let token = match std::fs::read_to_string(&path) {
            Ok(text)
                if text.trim().len() == TOKEN_BYTES * 2
                    && text.trim().bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                text.trim().to_ascii_lowercase()
            }
            Ok(_) | Err(_) => {
                let token = auth::random_hex(TOKEN_BYTES).map_err(|e| e.to_string())?;
                auth::write_private(&path, format!("{token}\n").as_bytes())
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                token
            }
        };
        *held = Some(token.clone());
        Ok(token)
    }

    pub fn capture_hooks(&self) -> Result<serde_json::Value, String> {
        let url = self
            .agent_url()
            .ok_or("the hub is not listening yet: try again in a moment")?;
        Ok(crate::agent::claude::capture_settings(
            &url,
            &self.capture_token()?,
        ))
    }

    pub fn capture_report(
        &self,
        token: &str,
        from: CaptureFrom,
        payload: serde_json::Value,
    ) -> Result<(), CaptureRefused> {
        let expected = self.capture_token().map_err(CaptureRefused::Hub)?;
        if !auth::Token::from_secret(expected).matches(token) {
            return Err(CaptureRefused::Token);
        }
        let str_of = |key: &str| {
            payload
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let event = str_of("hook_event_name")
            .ok_or(CaptureRefused::Payload("names no hook_event_name"))?
            .to_owned();
        let conversation = str_of("session_id")
            .filter(|id| {
                id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .ok_or(CaptureRefused::Payload(
                "names no session_id (letters, digits, and dashes)",
            ))?
            .to_owned();
        let parent = from
            .parent
            .filter(|session| !session.starts_with('$') && self.store().session(session).is_ok());
        if let Some(parent) = &parent
            && self.is_own_conversation(parent, &conversation)
        {
            return Ok(());
        }
        let id = format!("{CAPTURED_PREFIX}{conversation}");
        let now = now_ms();
        let mut drafts = claude::hook(&event, &payload, now);
        if self
            .telemetry
            .snapshot(&id)
            .is_none_or(|s| s.harness.is_none())
        {
            if let Some(run) = from
                .batch
                .as_deref()
                .and_then(crate::labels::eval_run_of_batch)
            {
                let set = [(crate::labels::EVAL_RUN.to_owned(), Some(run.to_owned()))].into();
                drafts.insert(
                    0,
                    Draft::new(
                        now,
                        What::LabelsChanged {
                            set,
                            before: crate::labels::Change::new(),
                        },
                    ),
                );
            }
            let cwd = str_of("cwd");
            let links = SessionLinks {
                opened_by: parent,
                captured: true,
                batch: from.batch.as_deref().and_then(batch_label),
                budget_usd: from.budget.as_deref().and_then(budget_of),
                ..SessionLinks::default()
            };
            drafts.insert(
                0,
                Draft::new(
                    now,
                    What::SessionStarted {
                        harness: "claude".to_owned(),
                        conversation: Some(conversation.clone()),
                        model: None,
                        label: Some(summary::text(
                            &cwd.map(Path::new)
                                .and_then(Path::file_name)
                                .and_then(|n| n.to_str())
                                .map_or_else(|| "claude".to_owned(), str::to_owned),
                        )),
                        dir: cwd.map(summary::text),
                        links: Some(links),
                        source: None,
                    },
                ),
            );
        }
        if matches!(event.as_str(), "Stop" | "StopFailure" | "SessionEnd")
            && let Some(path) = str_of("transcript_path").and_then(transcript_of)
        {
            let at = usize::from(matches!(
                drafts.first().map(|d| &d.what),
                Some(What::SessionStarted { links: Some(_), .. })
            ));
            let totals = priced(&path, &conversation, now);
            drafts.splice(at..at, totals);
        }
        self.telemetry.record(&id, drafts);
        Ok(())
    }

    fn is_own_conversation(&self, session: &str, conversation: &str) -> bool {
        let started = self
            .store()
            .session(session)
            .ok()
            .and_then(|r| r.agent_session_id.clone());
        started.as_deref() == Some(conversation)
            || self
                .telemetry
                .snapshot(session)
                .and_then(|s| s.conversation)
                .as_deref()
                == Some(conversation)
    }
}

#[derive(Debug)]
pub enum CaptureRefused {
    Token,
    Payload(&'static str),
    Hub(String),
}

fn batch_label(raw: &str) -> Option<String> {
    let line: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(BATCH_MAX_CHARS)
        .collect();
    (!line.is_empty() && !line.starts_with('$')).then(|| summary::text(&line))
}

fn budget_of(raw: &str) -> Option<f64> {
    raw.trim()
        .trim_start_matches('$')
        .parse::<f64>()
        .ok()
        .filter(|b| b.is_finite() && *b > 0.0)
}

fn transcript_of(raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    let fits = path.is_absolute()
        && path.extension().is_some_and(|e| e == "jsonl")
        && path.components().any(|c| c.as_os_str() == "projects")
        && path.is_file();
    fits.then_some(path)
}

fn priced(main: &Path, conversation: &str, now: i64) -> Vec<Draft> {
    let mut usage = SessionUsage::default();
    read_usage(main, &mut usage);
    let main_last = usage.view(chrono::Local::now().date_naive()).last_turn;
    let subagents = main.with_file_name(conversation).join("subagents");
    if let Ok(entries) = std::fs::read_dir(&subagents) {
        for entry in entries.flatten().take(SUBAGENTS_MAX) {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                read_usage(&path, &mut usage);
            }
        }
    }
    if usage.is_empty() {
        return Vec::new();
    }
    let view = usage.view(chrono::Local::now().date_naive());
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
    if let Some(last) = main_last {
        let t = &last.tokens;
        let used = t.input + t.cache_read + t.cache_write_5m + t.cache_write_1h;
        drafts.push(Draft::new(
            now,
            What::SessionStarted {
                harness: "claude".to_owned(),
                conversation: None,
                model: Some(last.model.clone()),
                label: None,
                dir: None,
                links: None,
                source: None,
            },
        ));
        drafts.push(Draft::new(
            now,
            What::ContextUsage {
                used,
                window: super::telemetry::assumed_window(used),
                exact: false,
            },
        ));
    }
    drafts
}

fn read_usage(path: &Path, usage: &mut SessionUsage) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    if file
        .metadata()
        .is_ok_and(|m| m.len() > TRANSCRIPT_MAX_BYTES)
    {
        return;
    }
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains("\"usage\"") {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
            && let Some(turn) = usage::claude_turn(&value)
        {
            usage.observe(&turn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_labels_and_budgets_are_read_leniently() {
        assert_eq!(
            batch_label("  post-trade \n analyst "),
            Some("post-trade analyst".into())
        );
        assert_eq!(batch_label("$FLYWHEEL_BATCH"), None);
        assert_eq!(batch_label("   "), None);
        assert_eq!(
            batch_label(&"x".repeat(500)).unwrap().chars().count(),
            BATCH_MAX_CHARS
        );
        assert_eq!(budget_of("$20"), Some(20.0));
        assert_eq!(crate::labels::eval_run_of_batch("eval:r7:t3"), Some("r7"));
        assert_eq!(crate::labels::eval_run_of_batch("eval:r7"), Some("r7"));
        assert_eq!(crate::labels::eval_run_of_batch("eval::t3"), None);
        assert_eq!(
            crate::labels::eval_run_of_batch("post-trade analysts"),
            None
        );
        assert_eq!(budget_of("2.5"), Some(2.5));
        assert_eq!(budget_of("-1"), None);
        assert_eq!(budget_of("NaN"), None);
        assert_eq!(budget_of("$FLYWHEEL_BATCH_BUDGET"), None);
    }

    #[test]
    fn only_a_claude_transcript_is_priced() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects").join("p");
        std::fs::create_dir_all(&projects).unwrap();
        let ok = projects.join("a.jsonl");
        std::fs::write(&ok, "").unwrap();
        assert_eq!(transcript_of(ok.to_str().unwrap()), Some(ok.clone()));
        let other = dir.path().join("a.jsonl");
        std::fs::write(&other, "").unwrap();
        assert_eq!(transcript_of(other.to_str().unwrap()), None);
        assert_eq!(transcript_of("relative/projects/a.jsonl"), None);
        assert_eq!(
            transcript_of(projects.join("missing.jsonl").to_str().unwrap()),
            None
        );
    }
}
