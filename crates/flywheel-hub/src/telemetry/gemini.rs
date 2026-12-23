use super::event::{AskKind, AskQuestion, Draft, QuestionType, What};
use super::summary;
use crate::report::LOST_AFTER;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const RESUMED: &str = "TurnResumed";
pub const INTERRUPT: &str = "Interrupt";
pub const BACKGROUND: &str = "BackgroundStarted";
pub const BACKGROUND_END: &str = "BackgroundFinished";

const MCP_CALL: &str = "call_mcp_tool";
const MCP_NAME: &str = "mcp_";
const SPAWN: &str = "invoke_subagent";
const QUESTION: &str = "ask_question";
const MAX_CHOICES: usize = 8;
const COMMAND: &str = "run_command";
const EDITS: [&str; 3] = [
    "replace_file_content",
    "multi_replace_file_content",
    "edit_file",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub event: &'static str,
    pub payload: Value,
}

#[derive(Debug, Clone)]
struct Child {
    id: String,
    running: bool,
}

#[derive(Debug, Clone)]
struct Open {
    id: String,
    agent: Option<String>,
    name: String,
    input: Value,
    passed: bool,
}

#[derive(Debug, Clone, Copy)]
struct Idle {
    since: Instant,
    cut: bool,
}

#[derive(Clone, Copy)]
pub struct Screen<'a> {
    pub cut: bool,
    pub asks: &'a dyn Fn(&str, &Value) -> bool,
}

impl Screen<'_> {
    pub const BLANK: Self = Self {
        cut: false,
        asks: &|_, _| false,
    };
}

#[derive(Debug, Clone, Default)]
pub struct Track {
    root: Option<String>,
    prompt: Option<String>,
    turn: bool,
    running: bool,
    worked: bool,
    may_wake: bool,
    waiting: bool,
    children: Vec<Child>,
    open: Vec<Open>,
    background: Vec<String>,
    compaction: Option<(PathBuf, u64)>,
    idle: Option<Idle>,
    ended: Option<&'static str>,
    declined: bool,
    continues: bool,
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub fn call(name: &str, args: &Value) -> (String, Value) {
    let text = |keys: &[&str]| keys.iter().find_map(|k| str_of(args, k));
    let path = || {
        text(&[
            "Path",
            "TargetFile",
            "AbsolutePath",
            "DirectoryPath",
            "SearchDirectory",
            "SearchPath",
            "FilePath",
        ])
    };
    match name {
        COMMAND => (
            "Bash".to_owned(),
            json!({ "command": text(&["CommandLine"]), "description": text(&["toolSummary"]) }),
        ),
        MCP_CALL => {
            let server = str_of(args, "ServerName").unwrap_or("mcp");
            let tool = str_of(args, "ToolName").unwrap_or("tool");
            let input = args.get("Arguments").cloned().unwrap_or(Value::Null);
            (format!("mcp__{server}__{tool}"), input)
        }
        SPAWN => (
            "Agent".to_owned(),
            json!({
                "description": text(&["Role"]),
                "prompt": text(&["Prompt"]),
                "subagent_type": text(&["TypeName"]),
            }),
        ),
        QUESTION => ("AskUserQuestion".to_owned(), questions(args)),
        "write_file" | "write_to_file" | "create_file" => {
            ("Write".to_owned(), json!({ "file_path": path() }))
        }
        name if EDITS.contains(&name) => ("Edit".to_owned(), json!({ "file_path": path() })),
        "read_file" | "view_file" => ("Read".to_owned(), json!({ "file_path": path() })),
        "list_dir" => ("LS".to_owned(), json!({ "path": path() })),
        "grep_search" => (
            "Grep".to_owned(),
            json!({ "pattern": text(&["Query", "query"]), "path": path() }),
        ),
        "read_url_content" => (
            "WebFetch".to_owned(),
            json!({ "url": text(&["Url", "url"]) }),
        ),
        "search_web" => (
            "WebSearch".to_owned(),
            json!({ "query": text(&["query", "Query"]) }),
        ),
        other => match other.strip_prefix(MCP_NAME).and_then(|t| t.split_once('_')) {
            Some((server, tool)) => (format!("mcp__{server}__{tool}"), args.clone()),
            None => (other.to_owned(), args.clone()),
        },
    }
}

fn questions(args: &Value) -> Value {
    let asked = match args.get("questions") {
        Some(Value::Array(list)) => list.clone(),
        _ => vec![args.clone()],
    };
    let asked: Vec<Value> = asked
        .iter()
        .filter_map(|q| {
            let options: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|o| {
                    if let Some(label) = o.as_str() {
                        return Some(json!({ "label": label }));
                    }
                    Some(json!({
                        "label": str_of(o, "label").or_else(|| str_of(o, "text"))?,
                        "description": str_of(o, "description").unwrap_or_default(),
                    }))
                })
                .collect();
            let multi = q.get("is_multi_select").and_then(Value::as_bool);
            Some(json!({
                "question": str_of(q, "question")?,
                "options": options,
                "multiSelect": multi.unwrap_or(false),
            }))
        })
        .collect();
    json!({ "questions": asked })
}

pub fn exit_code(result: &str) -> Option<i64> {
    let rest = result
        .trim_start()
        .strip_prefix("Command exited with code ")?;
    rest.split(['.', '\n']).next()?.trim().parse().ok()
}

fn spawned(result: &str) -> Option<String> {
    let from = result.find('{')?;
    let to = result.rfind('}')?;
    let value: Value = serde_json::from_str(result.get(from..=to)?).ok()?;
    str_of(&value, "conversationId").map(str::to_owned)
}

impl Track {
    pub fn resuming(transcript: Option<&Path>) -> Self {
        let mut track = Self {
            continues: true,
            ..Self::default()
        };
        if let Some(path) = transcript {
            track.compacted(path);
        }
        track
    }

    pub fn take_resume(&mut self) -> bool {
        self.root.is_some() && std::mem::take(&mut self.continues)
    }

    pub fn root(&self) -> Option<&str> {
        self.root.as_deref()
    }

    pub fn children(&self) -> impl Iterator<Item = &str> {
        self.children.iter().map(|c| c.id.as_str())
    }

    fn child_running(&self) -> bool {
        self.children.iter().any(|c| c.running)
    }

    fn payload(&self, agent: Option<&str>, extra: Value) -> Value {
        let mut payload = extra;
        payload["session_id"] = json!(self.root);
        if let Some(agent) = agent {
            payload["agent_id"] = json!(agent);
        }
        payload
    }

    fn step(&self, event: &'static str, agent: Option<&str>, extra: Value) -> Step {
        Step {
            event,
            payload: self.payload(agent, extra),
        }
    }

    fn child(&mut self, id: &str, running: bool, kind: Option<&str>) -> Option<Step> {
        if let Some(child) = self.children.iter_mut().find(|c| c.id == id) {
            child.running = running;
            return None;
        }
        self.children.push(Child {
            id: id.to_owned(),
            running,
        });
        Some(self.step("SubagentStart", Some(id), json!({ "agent_type": kind })))
    }

    pub fn lost_end(&mut self, now: Instant, cut: bool) -> Vec<Step> {
        let idle = self
            .idle
            .filter(|idle| now.saturating_duration_since(idle.since) >= LOST_AFTER);
        let Some(idle) = idle else {
            return Vec::new();
        };
        vec![self.end_unsaid(idle.cut || cut)]
    }

    fn end_unsaid(&mut self, cut: bool) -> Step {
        self.end_root(if cut { INTERRUPT } else { "Stop" })
    }

    fn end_root(&mut self, event: &'static str) -> Step {
        self.running = false;
        self.open.retain(|o| o.agent.is_some());
        self.end_turn(event, json!({}))
    }

    fn end_turn(&mut self, event: &'static str, extra: Value) -> Step {
        self.turn = false;
        self.waiting = false;
        self.declined = false;
        self.idle = None;
        self.ended = Some(event);
        self.step(event, None, extra)
    }

    fn open_turn(&mut self) {
        self.turn = true;
        self.ended = None;
    }

    pub fn hook(&mut self, event: &str, payload: &Value) -> Vec<Step> {
        let Some(conversation) = str_of(payload, "conversationId").map(str::to_owned) else {
            return Vec::new();
        };
        let root = str_of(payload, "rootConversationId").unwrap_or(&conversation);
        if self.root.as_deref() != Some(root) {
            *self = Self {
                root: Some(root.to_owned()),
                compaction: self.compaction.take(),
                continues: self.continues,
                ..Self::default()
            };
        }
        let settled = self.idle.take();
        let agent = (conversation != root).then_some(conversation.as_str());
        match event {
            "SessionStart" => match agent {
                Some(id) => self.child(id, true, None).into_iter().collect(),
                None => vec![self.step("SessionStart", None, json!({ "source": "startup" }))],
            },
            "PreInvocation" => self.invocation(agent, payload, settled),
            "PreToolUse" => self.tool_started(agent, payload),
            "PostToolUse" => self.tool_finished(agent, payload),
            "Stop" => self.stopped(agent, payload),
            _ => Vec::new(),
        }
    }

    fn invocation(
        &mut self,
        agent: Option<&str>,
        payload: &Value,
        settled: Option<Idle>,
    ) -> Vec<Step> {
        for open in &mut self.open {
            open.passed |= open.agent.as_deref() == agent;
        }
        if let Some(id) = agent {
            return self.child(id, true, None).into_iter().collect();
        }
        let first = payload.get("invocationNum").and_then(Value::as_u64) == Some(0);
        let prompt = str_of(payload, "lastUserInput").unwrap_or_default();
        let same = self.prompt.as_deref() == Some(prompt);
        let woken = first && same && std::mem::take(&mut self.may_wake);
        let mut steps = Vec::new();
        if let Some(idle) = settled.filter(|_| first && !woken && self.turn) {
            steps.push(self.end_unsaid(idle.cut));
        }
        self.worked = self.worked && self.running && !first;
        self.running = true;
        self.declined = false;
        if (first && !woken) || !same {
            self.prompt = Some(prompt.to_owned());
            self.open_turn();
            self.may_wake = false;
            steps.push(self.step("UserPromptSubmit", None, json!({ "prompt": prompt })));
            return steps;
        }
        if woken || !self.turn {
            self.open_turn();
            return vec![self.step(RESUMED, None, json!({}))];
        }
        Vec::new()
    }

    fn tool_started(&mut self, agent: Option<&str>, payload: &Value) -> Vec<Step> {
        let tool = payload.get("toolCall").unwrap_or(&Value::Null);
        let args = tool.get("args").unwrap_or(&Value::Null);
        let raw = str_of(tool, "name").unwrap_or("tool");
        let (name, input) = call(raw, args);
        let id = call_id(payload, tool, raw);
        self.open.retain(|o| o.id != id);
        self.open.push(Open {
            id: id.clone(),
            agent: agent.map(str::to_owned),
            name: name.clone(),
            input: input.clone(),
            passed: false,
        });
        let body = json!({ "tool_name": name, "tool_use_id": id, "tool_input": input });
        let mut steps = vec![self.step("PreToolUse", agent, body.clone())];
        if raw == QUESTION {
            steps.push(self.step("PermissionRequest", agent, body));
        }
        steps
    }

    fn tool_finished(&mut self, agent: Option<&str>, payload: &Value) -> Vec<Step> {
        let tool = payload.get("toolCall").unwrap_or(&Value::Null);
        let args = tool.get("args").unwrap_or(&Value::Null);
        let raw = str_of(tool, "name").unwrap_or("tool");
        let (name, input) = call(raw, args);
        let id = call_id(payload, tool, raw);
        self.open.retain(|o| o.id != id);
        self.waiting = false;
        let result = str_of(payload, "result").unwrap_or_default();
        let error = str_of(payload, "error");
        let mut steps = Vec::new();
        if raw == SPAWN
            && error.is_none()
            && let Some(child) = spawned(result)
        {
            steps.extend(self.child(&child, true, str_of(args, "TypeName")));
        }
        let failed = exit_code(result)
            .filter(|code| *code != 0)
            .map(|code| format!("exit code {code}"));
        let mut body = json!({ "tool_name": name, "tool_use_id": id, "tool_input": input });
        let event = match error.map(str::to_owned).or(failed) {
            Some(why) if why.contains("denied permission") || why.contains("User declined") => {
                self.declined |= agent.is_none();
                body["reason"] = json!(why);
                "PermissionDenied"
            }
            Some(why) => {
                body["error"] = json!(why);
                "PostToolUseFailure"
            }
            None => "PostToolUse",
        };
        if let Some(at) = self.background.iter().position(|b| *b == id) {
            self.background.remove(at);
            let status = if event == "PostToolUse" {
                "completed"
            } else {
                "failed"
            };
            steps.push(self.step(
                BACKGROUND_END,
                agent,
                json!({ "task": id, "status": status }),
            ));
        }
        if agent.is_some() || self.ended.is_none() {
            steps.push(self.step(event, agent, body));
        }
        steps
    }

    fn left_running(&mut self) -> Vec<Step> {
        let left: Vec<Open> = self
            .open
            .iter()
            .filter(|o| o.agent.is_none() && o.name == "Bash")
            .cloned()
            .collect();
        self.background.extend(left.iter().map(|o| o.id.clone()));
        left.into_iter()
            .map(|o| {
                let body = json!({ "task": o.id, "tool": o.name, "summary": o.input["command"] });
                self.step(BACKGROUND, None, body)
            })
            .collect()
    }

    fn stopped(&mut self, agent: Option<&str>, payload: &Value) -> Vec<Step> {
        if let Some(id) = agent {
            let mut steps: Vec<Step> = self.child(id, false, None).into_iter().collect();
            steps.push(self.step("SubagentStop", Some(id), json!({})));
            if self.turn && !self.running && !self.child_running() {
                steps.push(self.end_turn("Stop", json!({})));
            }
            return steps;
        }
        self.running = false;
        let mut steps = self.left_running();
        self.open.retain(|o| o.agent.is_some());
        self.may_wake = self.child_running() || !self.background.is_empty();
        let reason = str_of(payload, "terminationReason").unwrap_or_default();
        if let Some(error) = str_of(payload, "error").or((reason == "ERROR").then_some("error")) {
            let limited = ["RESOURCE_EXHAUSTED", "429", "quota"]
                .iter()
                .any(|word| error.contains(word));
            let body = json!({
                "error": if limited { "rate_limit" } else { "error" },
                "error_details": error,
            });
            steps.push(self.end_turn("StopFailure", body));
            return steps;
        }
        if !self.child_running() && self.ended != Some("Stop") {
            steps.push(self.end_turn("Stop", json!({})));
        }
        steps
    }

    pub fn status(&mut self, payload: &Value, screen: Screen<'_>) -> Vec<Step> {
        let state = str_of(payload, "agent_state").unwrap_or_default();
        let conversation = str_of(payload, "conversation_id");
        if conversation.is_none() || conversation != self.root.as_deref() {
            return Vec::new();
        }
        if matches!(state, "working" | "tool_use") && self.running {
            self.worked = true;
        }
        if is_pending(payload) {
            self.idle = None;
            if std::mem::replace(&mut self.waiting, true) {
                return Vec::new();
            }
            return vec![self.asks(state, screen)];
        }
        let resting = payload
            .get("subagents")
            .and_then(Value::as_array)
            .is_none_or(|all| {
                all.iter()
                    .all(|s| !matches!(str_of(s, "status"), Some("running" | "waiting")))
            });
        if state == "idle" && resting {
            self.children.iter_mut().for_each(|c| c.running = false);
        }
        let refused = self.waiting || self.declined;
        if state == "idle" && self.turn && self.running && (refused || (self.worked && screen.cut))
        {
            return vec![self.end_root(INTERRUPT)];
        }
        if state == "idle" && self.turn && !self.running && !self.child_running() {
            return vec![self.end_turn("Stop", json!({}))];
        }
        let settling = state == "idle" && self.turn && !self.child_running();
        self.idle = settling.then(|| Idle {
            since: self.idle.map_or_else(Instant::now, |idle| idle.since),
            cut: screen.cut || self.idle.is_some_and(|idle| idle.cut),
        });
        if std::mem::take(&mut self.waiting) {
            return vec![self.step(RESUMED, None, json!({}))];
        }
        Vec::new()
    }

    pub fn asks_one_of_several(&self, payload: &Value) -> bool {
        !self.waiting && is_pending(payload) && self.askable().count() > 1
    }

    fn askable(&self) -> impl Iterator<Item = &Open> {
        let ours = format!("mcp__{}__", super::mcp::SERVER_NAME);
        self.open
            .iter()
            .filter(move |o| o.name != "AskUserQuestion" && !o.name.starts_with(&ours))
    }

    fn asks(&mut self, state: &str, screen: Screen<'_>) -> Step {
        let own_first = state == "tool_use";
        let asked = self
            .askable()
            .min_by_key(|o| {
                (
                    !(screen.asks)(&o.name, &o.input),
                    o.passed,
                    o.agent.is_none() != own_first,
                )
            })
            .cloned();
        let Some(asked) = asked else {
            return self.step(
                "PermissionRequest",
                None,
                json!({ "tool_name": "tool", "tool_input": {} }),
            );
        };
        for open in &mut self.open {
            open.passed |= open.id == asked.id;
        }
        self.step(
            "PermissionRequest",
            asked.agent.as_deref(),
            json!({
                "tool_name": asked.name,
                "tool_use_id": asked.id,
                "tool_input": asked.input,
            }),
        )
    }

    pub fn compacted(&mut self, transcript: &Path) -> bool {
        let Ok(len) = std::fs::metadata(transcript).map(|m| m.len()) else {
            return false;
        };
        let from = match &self.compaction {
            Some((path, at)) if path == transcript && *at <= len => *at,
            _ => {
                self.compaction = Some((transcript.to_path_buf(), len));
                return false;
            }
        };
        let (seen, end) = checkpoints_after(transcript, from);
        self.compaction = Some((transcript.to_path_buf(), end));
        seen
    }
}

fn checkpoints_after(path: &Path, from: u64) -> (bool, u64) {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return (false, from);
    };
    if file.seek(SeekFrom::Start(from)).is_err() {
        return (false, from);
    }
    let mut reader = BufReader::new(file);
    let (mut seen, mut at, mut line) = (false, from, Vec::new());
    while let Ok(n) = reader.read_until(b'\n', &mut line) {
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        at += n as u64;
        seen |= is_checkpoint(&line);
        line.clear();
    }
    (seen, at)
}

pub fn is_checkpoint(line: &[u8]) -> bool {
    let marked = line
        .windows(b"\"CHECKPOINT\"".len())
        .any(|w| w == b"\"CHECKPOINT\"");
    marked
        && serde_json::from_slice::<Value>(line)
            .is_ok_and(|row| str_of(&row, "type") == Some("CHECKPOINT"))
}

fn call_id(payload: &Value, tool: &Value, name: &str) -> String {
    str_of(tool, "id").map_or_else(
        || {
            let step = payload.get("stepIdx").and_then(Value::as_u64).unwrap_or(0);
            format!("{name}@{step}")
        },
        str::to_owned,
    )
}

pub fn drafts(event: &str, payload: &Value, ts: i64) -> Vec<Draft> {
    if event == INTERRUPT {
        return vec![Draft::new(
            ts,
            What::TurnFinished {
                ending: None,
                quiet_for: None,
            },
        )];
    }
    let mut drafts = Vec::new();
    if event == "PermissionRequest"
        && payload["tool_name"] == "AskUserQuestion"
        && payload.get("agent_id").is_none()
    {
        drafts.extend(asked(&payload["tool_input"]).map(|what| Draft::new(ts, what)));
    }
    drafts.extend(super::claude::hook_of("gemini", event, payload, ts));
    drafts
}

fn asked(input: &Value) -> Option<What> {
    let list = input.get("questions").and_then(Value::as_array)?;
    if list.len() > super::ask::MAX_QUESTIONS {
        return None;
    }
    let questions = list
        .iter()
        .map(|q| {
            let options = q.get("options").and_then(Value::as_array)?;
            let known: Vec<_> = options.iter().filter_map(super::ask::choice).collect();
            let typable = known.len() == options.len() && (2..=MAX_CHOICES).contains(&known.len());
            typable.then_some(AskQuestion {
                text: summary::capped(str_of(q, "question")?, summary::QUESTION_CAP),
                kind: if q["multiSelect"] == true {
                    QuestionType::Multi
                } else {
                    QuestionType::Choice
                },
                options: known,
                ..AskQuestion::default()
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let text = match questions.as_slice() {
        [] => return None,
        [only] => only.text.clone(),
        many => format!("Gemini asks {} questions", many.len()),
    };
    Some(What::Asked {
        kind: AskKind::Answer,
        text,
        command: None,
        options: Vec::new(),
        questions,
        prompt: None,
        hold: None,
        cause: None,
        recommendation: None,
        context: None,
        about: None,
        dialog: true,
        live: false,
    })
}

fn is_pending(payload: &Value) -> bool {
    payload
        .get("tool_confirmation_pending")
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn is_idle(payload: &Value) -> bool {
    str_of(payload, "agent_state") == Some("idle")
}

pub fn background(step: &Step) -> Option<Draft> {
    let text = |key: &str| str_of(&step.payload, key).map(str::to_owned);
    let task = text("task")?;
    let what = if step.event == BACKGROUND {
        What::BackgroundStarted {
            task,
            tool: text("tool")?,
            summary: text("summary").map(|s| summary::text(&s)),
            timeout_ms: None,
        }
    } else {
        What::BackgroundFinished {
            task,
            status: text("status")?,
            queued: false,
        }
    };
    Some(Draft::new(super::now_ms(), what))
}

pub fn without_account(mut payload: Value) -> Value {
    if let Some(fields) = payload.as_object_mut() {
        fields.remove("email");
    }
    payload
}

fn window_name(bucket: &str) -> String {
    match bucket {
        "gemini-5h" => "five_hour".to_owned(),
        "gemini-weekly" => "seven_day".to_owned(),
        other => summary::text(other),
    }
}

pub fn spends(model: &str, window: &str) -> bool {
    let third_party = !model.is_empty()
        && !model.starts_with("Gemini")
        && !model.starts_with("gemini")
        && !model.starts_with("Orchestrator");
    window.starts_with("3p-") == third_party
}

pub fn status_line(payload: &Value, ts: i64) -> Vec<Draft> {
    let num = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
    };
    let mut drafts = Vec::new();
    let window = payload.get("context_window").unwrap_or(&Value::Null);
    if let (Some(pct), Some(size)) = (
        num(window, "used_percentage").filter(|p| *p > 0.0),
        num(window, "context_window_size").filter(|s| *s > 0.0),
    ) {
        let share = pct.clamp(0.0, 100.0) / 100.0;
        let (used, window) = num(window, "total_input_tokens")
            .filter(|used| *used > 0.0 && *used <= size)
            .map_or((share * size, size), |used| (used, used / share));
        drafts.push(Draft::new(
            ts,
            What::ContextUsage {
                used: used.round() as u64,
                window: window.round() as u64,
                exact: true,
            },
        ));
    }
    let model = payload
        .get("model")
        .and_then(|m| str_of(m, "id"))
        .unwrap_or_default();
    if let Some(Value::Object(quota)) = payload.get("quota") {
        for (bucket, reading) in quota {
            if !spends(model, bucket) {
                continue;
            }
            let Some(left) = num(reading, "remaining_fraction") else {
                continue;
            };
            drafts.push(Draft::new(
                ts,
                What::RateLimit {
                    window: window_name(bucket),
                    used_pct: ((1.0 - left.clamp(0.0, 1.0)) * 1000.0).round() / 10.0,
                    resets_at: str_of(reading, "reset_time")
                        .and_then(super::ms_of)
                        .map(|ms| ms / 1000),
                },
            ));
        }
    }
    drafts
}

#[cfg(test)]
mod tests;
