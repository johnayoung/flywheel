use crate::agent::{self, SessionKind, claude, codex};
use crate::review::runner::{self, EnvChange, RunError, Spec};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

const FRESH_FOR: Duration = Duration::from_secs(60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const MAX_MODELS: usize = 200;
const MAX_LABEL_CHARS: usize = 80;

const CLAUDE_ASK: &str = concat!(
    r#"{"type":"control_request","request_id":"1","request":{"subtype":"initialize"}}"#,
    "\n"
);
const CLAUDE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--strict-mcp-config",
    "--setting-sources",
    "",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Model {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Listed {
    pub models: Vec<Model>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub refreshing: bool,
}

impl Listed {
    pub fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    program: PathBuf,
    modified: Option<SystemTime>,
    bytes: u64,
    version: Option<(u32, u32, u32)>,
}

impl Stamp {
    pub fn of(kind: SessionKind, program: &Path) -> Self {
        let real = crate::util::canonical(program).unwrap_or_else(|_| program.to_owned());
        let meta = std::fs::metadata(&real).ok();
        Self {
            modified: meta.as_ref().and_then(|m| m.modified().ok()),
            bytes: meta.map_or(0, |m| m.len()),
            version: match kind {
                SessionKind::Claude => claude::installed_version(program),
                SessionKind::Codex => codex::hooks::installed_version(program),
                SessionKind::Gemini | SessionKind::Shell => None,
            },
            program: real,
        }
    }
}

pub type Key = (SessionKind, Option<String>);

struct Good {
    models: Vec<Model>,
    stamp: Stamp,
    at: Instant,
    fetched_at: DateTime<Utc>,
}

struct Failure {
    error: String,
    stamp: Stamp,
    at: Instant,
}

#[derive(Default)]
struct Entry {
    good: Option<Good>,
    failure: Option<Failure>,
    running: bool,
}

impl Entry {
    fn view(&self) -> Listed {
        Listed {
            models: self
                .good
                .as_ref()
                .map(|g| g.models.clone())
                .unwrap_or_default(),
            fetched_at: self.good.as_ref().map(|g| g.fetched_at),
            error: self.failure.as_ref().map(|f| f.error.clone()),
            refreshing: self.running,
        }
    }
}

pub struct Catalog {
    entries: Mutex<HashMap<Key, Entry>>,
    settled: Condvar,
    fresh_for: Duration,
    retry_after: Duration,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::with_times(FRESH_FOR, RETRY_AFTER)
    }
}

struct Running {
    catalog: Arc<Catalog>,
    key: Key,
    stamp: Stamp,
    result: Result<Vec<Model>, String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let result = std::mem::replace(&mut self.result, Ok(Vec::new()));
        let mut entries = self.catalog.lock();
        let entry = entries.entry(self.key.clone()).or_default();
        entry.running = false;
        let stamp = self.stamp.clone();
        match result {
            Ok(models) => {
                entry.failure = None;
                entry.good = Some(Good {
                    models,
                    stamp,
                    at: Instant::now(),
                    fetched_at: Utc::now(),
                });
            }
            Err(error) => {
                entry.failure = Some(Failure {
                    error,
                    stamp,
                    at: Instant::now(),
                });
            }
        }
        self.catalog.settled.notify_all();
    }
}

impl Catalog {
    fn with_times(fresh_for: Duration, retry_after: Duration) -> Self {
        Self {
            entries: Mutex::default(),
            settled: Condvar::new(),
            fresh_for,
            retry_after,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(
        self: &Arc<Self>,
        key: Key,
        stamp: Stamp,
        look_up: impl FnOnce() -> Result<Vec<Model>, String> + Send + 'static,
    ) -> Listed {
        let mut entries = self.lock();
        let entry = entries.entry(key.clone()).or_default();
        let have = entry.good.is_some();
        let current = entry
            .good
            .as_ref()
            .is_some_and(|g| g.stamp == stamp && g.at.elapsed() < self.fresh_for);
        let just_failed = entry
            .failure
            .as_ref()
            .is_some_and(|f| f.stamp == stamp && f.at.elapsed() < self.retry_after);
        if entry.running {
            if have {
                return entry.view();
            }
            let settled = self
                .settled
                .wait_while(entries, |all| all.get(&key).is_some_and(|e| e.running))
                .unwrap_or_else(PoisonError::into_inner);
            return settled.get(&key).map(Entry::view).unwrap_or_default();
        }
        if current || just_failed {
            return entry.view();
        }
        entry.running = true;
        let view = entry.view();
        drop(entries);
        let mut running = Running {
            catalog: Arc::clone(self),
            key: key.clone(),
            stamp,
            result: Err("the lookup stopped before it answered".into()),
        };
        if !have {
            running.result = look_up();
            drop(running);
            return self.lock().get(&key).map(Entry::view).unwrap_or_default();
        }
        let spawned = std::thread::Builder::new()
            .name("fw-hub-models".into())
            .spawn(move || running.result = look_up());
        if let Err(e) = spawned {
            eprintln!("fw hub: cannot refresh the model list: {e}");
        }
        view
    }
}

pub fn look_up(kind: SessionKind, program: &Path, env: &EnvChange) -> Result<Vec<Model>, String> {
    let (args, stdin): (&[&str], Option<&str>) = match kind {
        SessionKind::Claude => (CLAUDE_ARGS, Some(CLAUDE_ASK)),
        SessionKind::Codex => (&["debug", "models"], None),
        SessionKind::Gemini => (&["models"], None),
        SessionKind::Shell => return Err("a shell has no models".into()),
    };
    let name = kind.traits().label;
    let out = runner::run_with_env(
        &Spec {
            program: &program.to_string_lossy(),
            dir: Path::new("/"),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            stdin: stdin.map(|s| s.as_bytes().to_vec()),
            timeout: TIMEOUT,
            limit: OUTPUT_LIMIT,
        },
        env,
    )
    .map_err(|e| match e {
        RunError::Busy => "the hub is busy running other commands; try again shortly".to_owned(),
        RunError::NotFound(_) | RunError::Io(_) => e.to_string(),
    })?;
    if out.timed_out {
        return Err(format!(
            "{name} did not list its models within {} s",
            TIMEOUT.as_secs()
        ));
    }
    if !out.success() {
        return Err(match out.code {
            Some(code) => format!("{name} did not list its models (exit code {code})"),
            None => format!("{name} did not list its models (killed by a signal)"),
        });
    }
    parse(kind, &out.stdout_text())
}

fn parse(kind: SessionKind, text: &str) -> Result<Vec<Model>, String> {
    let found = match kind {
        SessionKind::Claude => parse_claude(text),
        SessionKind::Codex => parse_codex(text),
        SessionKind::Gemini => Some(parse_gemini(text)),
        SessionKind::Shell => None,
    };
    let mut seen = HashSet::new();
    let models: Vec<Model> = found
        .into_iter()
        .flatten()
        .filter(|m| agent::validate_model(&m.id).is_ok() && seen.insert(m.id.clone()))
        .take(MAX_MODELS)
        .collect();
    if models.is_empty() {
        return Err(format!(
            "{} answered without a model list this hub can read",
            kind.traits().label
        ));
    }
    Ok(models)
}

fn model(id: &str, label: Option<&str>, efforts: Option<Vec<String>>) -> Model {
    let label: String = label
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect();
    let label = label.trim();
    Model {
        id: id.to_owned(),
        label: if label.is_empty() { id } else { label }.to_owned(),
        efforts,
    }
}

fn accepted<'a>(levels: impl Iterator<Item = &'a str>, hub: &[&str]) -> Vec<String> {
    levels
        .filter(|level| hub.contains(level))
        .map(str::to_owned)
        .collect()
}

fn parse_claude(text: &str) -> Option<Vec<Model>> {
    let answer = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["type"] == "control_response")?;
    let listed = answer["response"]["response"]["models"].as_array()?;
    Some(
        listed
            .iter()
            .filter_map(|m| {
                let id = m["value"].as_str().filter(|id| *id != "default")?;
                let versioned = m["description"]
                    .as_str()
                    .and_then(|d| d.split_once(" · "))
                    .map(|(name, _)| name)
                    .filter(|name| name.contains(|c: char| c.is_ascii_digit()));
                let efforts = match m["supportedEffortLevels"].as_array() {
                    Some(levels) => Some(accepted(
                        levels.iter().filter_map(Value::as_str),
                        claude::EFFORTS,
                    )),
                    None => (m["supportsEffort"] == false).then(Vec::new),
                };
                Some(model(id, versioned.or(m["displayName"].as_str()), efforts))
            })
            .collect(),
    )
}

fn parse_codex(text: &str) -> Option<Vec<Model>> {
    let answer: Value = serde_json::from_str(text).ok()?;
    let mut listed: Vec<&Value> = answer["models"]
        .as_array()?
        .iter()
        .filter(|m| m["visibility"] == "list")
        .collect();
    listed.sort_by_key(|m| m["priority"].as_i64().unwrap_or(i64::MAX));
    Some(
        listed
            .into_iter()
            .filter_map(|m| {
                let efforts = m["supported_reasoning_levels"].as_array().map(|levels| {
                    accepted(
                        levels.iter().filter_map(|l| l["effort"].as_str()),
                        codex::EFFORTS,
                    )
                });
                Some(model(
                    m["slug"].as_str()?,
                    m["display_name"].as_str(),
                    efforts,
                ))
            })
            .collect(),
    )
}

fn parse_gemini(text: &str) -> Vec<Model> {
    text.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, label)| model(id.trim(), Some(label), None))
        .collect()
}

#[cfg(test)]
#[path = "models/tests.rs"]
mod tests;
