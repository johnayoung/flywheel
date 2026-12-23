use super::{TestHub, support};
use flywheel_hub::HubEvent;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::broadcast::Receiver;

const THREAD: &str = "01a07c85-9201-7123-8801-041350ceed6a";
const CONVERSATION: &str = "3e7043a5-65fe-47b0-beeb-e65c36376721";
const COLS: usize = 140;
const LOOK_EVERY: Duration = Duration::from_millis(50);
const SEEN: Duration = Duration::from_secs(1);

struct Drawn {
    hub: TestHub,
    workspace: String,
    events: Receiver<HubEvent>,
}

struct Agent {
    kind: &'static str,
    id: String,
    env: HashMap<String, String>,
}

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("detect/fixtures")
        .join(format!("{name}.txt"));
    let text = support::typed(&path);
    assert!(!text.is_empty(), "{} is empty", path.display());
    text
}

fn merged(mut into: Value, extra: &Value) -> Value {
    for (key, value) in extra.as_object().into_iter().flatten() {
        into[key] = value.clone();
    }
    into
}

fn gemini_line(text: &str) -> String {
    let rule = "─".repeat(COLS);
    let menu = match text {
        "/mcp" => "> /mcp  Manage MCP servers\n\n  ↑/↓ Navigate · enter Select · tab Complete\n",
        text if text.starts_with('/') => {
            "   No matches\n\n  ↑/↓ Navigate · enter Select · tab Complete\n"
        }
        _ => "",
    };
    format!("{rule}\n> {text}\n{rule}\n{menu}Gemini Hydrogen (Low) · ctx 2%\n")
}

impl Drawn {
    async fn start(screen: &str) -> Self {
        let hub = TestHub::start_new().await;
        let root = hub.dir.path();
        support::write(&root.join("screen"), screen);
        let script = format!(
            "#!/bin/sh\n\
             [ \"$1\" = login ] && exit 0\n\
             env -0 > \"{root}/$FLYWHEEL_HUB_SESSION.tmp\"\n\
             mv \"{root}/$FLYWHEEL_HUB_SESSION.tmp\" \"{root}/$FLYWHEEL_HUB_SESSION.env\"\n\
             stty -icanon -echo -icrnl -isig\n\
             (while now=$(cat '{root}/screen' 2>/dev/null); do\n\
             [ \"$now\" = \"$last\" ] || printf '\\033[H\\033[2J%s' \"$now\"\n\
             last=$now\n\
             sleep 0.05\n\
             done) &\n\
             exec cat >> '{root}/typed'\n",
            root = root.display()
        );
        for agent in ["codex", "gemini"] {
            support::write_script(&root.join(agent), &script);
        }
        let workspace = hub.workspace().await;
        let events = hub.hub.subscribe();
        Self {
            hub,
            workspace,
            events,
        }
    }

    fn draw(&self, screen: &str) {
        let at = self.hub.dir.path().join("screen");
        let next = at.with_extension("next");
        support::write(&next, screen);
        let shown = std::fs::rename(next, at);
        assert!(shown.is_ok(), "{shown:?}");
    }

    fn typed(&self) -> String {
        support::typed(&self.hub.dir.path().join("typed"))
    }

    async fn typed_is(&self, want: &str) {
        support::eventually_async("the keys", support::WAIT, async || {
            let typed = self.typed();
            if typed == want { Ok(()) } else { Err(typed) }
        })
        .await;
    }

    async fn env_of(&self, id: &str) -> HashMap<String, String> {
        let at = self.hub.dir.path().join(format!("{id}.env"));
        support::eventually_async("the launch", support::WAIT, async || {
            std::fs::read_to_string(&at).ok()
        })
        .await
        .split_terminator('\0')
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }

    async fn agent(&self, kind: &'static str) -> Agent {
        self.opened(kind, json!({})).await
    }

    async fn opened(&self, kind: &'static str, extra: Value) -> Agent {
        let body = merged(
            json!({"workspace_id": self.workspace, "kind": kind, "cols": COLS, "rows": 40}),
            &extra,
        );
        let session = self.hub.ok(Method::POST, "/api/sessions", Some(body)).await;
        let id = support::text(&session, "id").to_owned();
        let env = self.env_of(&id).await;
        Agent { kind, id, env }
    }

    async fn status_is(&self, agent: &Agent, want: &str) {
        let path = format!("/api/sessions/{}", agent.id);
        support::eventually_async(want, support::WAIT, async || {
            let session = self.hub.ok(Method::GET, &path, None).await;
            if session["agent"]["status"] == want {
                Ok(())
            } else {
                Err(session)
            }
        })
        .await;
    }

    async fn status_stays(&self, agent: &Agent, want: &str, lasting: Duration) {
        let path = format!("/api/sessions/{}", agent.id);
        let mut look = tokio::time::interval(LOOK_EVERY);
        let until = tokio::time::Instant::now() + lasting;
        while look.tick().await < until {
            let session = self.hub.ok(Method::GET, &path, None).await;
            assert_eq!(session["agent"]["status"], want, "{session}");
        }
    }

    async fn typed_stays(&self, want: &str, lasting: Duration) {
        let mut look = tokio::time::interval(LOOK_EVERY);
        let until = tokio::time::Instant::now() + lasting;
        while look.tick().await < until {
            assert_eq!(self.typed(), want);
        }
    }

    async fn turns(&self, agent: &Agent) -> Value {
        let path = format!("/api/telemetry/sessions/{}", agent.id);
        self.hub.ok(Method::GET, &path, None).await
    }

    fn finished(&mut self, agent: &Agent) -> usize {
        let mut finished = 0;
        while let Ok(event) = self.events.try_recv() {
            if event
                == (HubEvent::TurnFinished {
                    session_id: agent.id.clone(),
                })
            {
                finished += 1;
            }
        }
        finished
    }

    async fn finished_once(&mut self, agent: &Agent) {
        let mut finished = 0;
        support::eventually_async("a finished turn", support::WAIT, async || {
            finished += self.finished(agent);
            (finished > 0).then_some(())
        })
        .await;
        self.status_is(agent, "done").await;
        self.status_stays(agent, "done", flywheel_hub::report::LOST_AFTER)
            .await;
        assert_eq!(finished + self.finished(agent), 1);
    }
}

impl Agent {
    async fn says(&self, event: &str, extra: Value) {
        let payload = match self.kind {
            "codex" => json!({"session_id": THREAD, "hook_event_name": event}),
            _ => json!({"conversationId": CONVERSATION, "rootConversationId": CONVERSATION,
                        "conversation_id": CONVERSATION, "modelName": "gemini-4-hydrogen-low"}),
        };
        let payload = merged(payload, &extra);
        support::report(&self.env, self.kind, event, payload).await;
    }

    async fn prompted(&self, text: &str) {
        match self.kind {
            "codex" => self.says("UserPromptSubmit", json!({"prompt": text})).await,
            _ => {
                self.says(
                    "PreInvocation",
                    json!({"invocationNum": 0, "lastUserInput": text}),
                )
                .await;
            }
        }
    }
}

fn rollout(hub: &TestHub, payloads: &[Value]) {
    let path = hub.dir.path().join(format!(
        "codex-home/sessions/2026/11/02/rollout-2026-11-02T10-00-00-{THREAD}.jsonl"
    ));
    let now = chrono::Utc::now().to_rfc3339();
    let mut text = support::typed(&path);
    if text.is_empty() {
        let meta = json!({"timestamp": now, "type": "session_meta",
            "payload": {"id": THREAD, "cwd": hub.repo(), "timestamp": now}});
        text = format!("{meta}\n");
    }
    for payload in payloads {
        let line = json!({"timestamp": now, "type": "event_msg", "payload": payload});
        text.push_str(&format!("{line}\n"));
    }
    support::write(&path, &text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_that_drew_its_spinner_and_lost_its_stop_finishes_once() {
    let mut drawn = Drawn::start(&fixture("codex-idle")).await;
    rollout(&drawn.hub, &[]);
    let agent = drawn.agent("codex").await;
    agent
        .says("SessionStart", json!({"source": "startup"}))
        .await;
    agent.prompted("fix it").await;
    drawn.draw(&fixture("codex-working"));
    drawn.status_is(&agent, "working").await;
    drawn.status_stays(&agent, "working", SEEN).await;
    let end = json!({"type": "task_complete", "last_agent_message": "Fixed it."});
    rollout(&drawn.hub, &[end]);
    drawn.draw(&fixture("codex-idle"));
    drawn.finished_once(&agent).await;
    let turns = drawn.turns(&agent).await;
    assert_eq!(turns["session"]["turns"], 1, "{turns}");
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_sent_right_after_a_lost_codex_stop_still_finishes_the_turn_before_it() {
    let mut drawn = Drawn::start(&fixture("codex-idle")).await;
    rollout(&drawn.hub, &[]);
    let agent = drawn.agent("codex").await;
    agent
        .says("SessionStart", json!({"source": "startup"}))
        .await;
    agent.prompted("fix it").await;
    drawn.draw(&fixture("codex-working"));
    drawn.status_is(&agent, "working").await;
    drawn.status_stays(&agent, "working", SEEN).await;
    let end = json!({"type": "task_complete", "last_agent_message": "Fixed it."});
    rollout(&drawn.hub, &[end]);
    drawn.draw(&fixture("codex-idle"));
    drawn.status_is(&agent, "idle").await;
    agent.prompted("again").await;
    drawn.draw(&fixture("codex-working"));
    drawn.status_is(&agent, "working").await;
    let lost = flywheel_hub::report::LOST_AFTER + SEEN;
    drawn.status_stays(&agent, "working", lost).await;
    assert_eq!(drawn.finished(&agent), 1);
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_turn_that_drew_its_spinner_and_lost_its_stop_finishes_once() {
    let mut drawn = Drawn::start(&fixture("gemini-idle")).await;
    let agent = drawn.agent("gemini").await;
    agent.says("SessionStart", json!({})).await;
    agent.prompted("fix it").await;
    drawn.draw(&fixture("gemini-working"));
    drawn.status_is(&agent, "working").await;
    drawn.status_stays(&agent, "working", SEEN).await;
    drawn.draw(&fixture("gemini-idle"));
    agent
        .says("statusline", json!({"agent_state": "idle"}))
        .await;
    drawn.finished_once(&agent).await;
    let turns = drawn.turns(&agent).await;
    assert_eq!(turns["session"]["turns"], 1, "{turns}");
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_gemini_session_finishes_each_turn_once_though_agy_never_says_it_started() {
    let mut drawn = Drawn::start(&fixture("gemini-idle")).await;
    let transcript = drawn.hub.dir.path().join(format!(
        "gemini-home/brain/{CONVERSATION}/.system_generated/logs/transcript_full.jsonl"
    ));
    support::write(&transcript, "{}\n");
    let agent = drawn
        .opened("gemini", json!({"resume": CONVERSATION}))
        .await;

    agent.prompted("again").await;
    drawn.draw(&fixture("gemini-working"));
    drawn.status_is(&agent, "working").await;
    drawn.status_stays(&agent, "working", SEEN).await;
    drawn.draw(&fixture("gemini-idle"));
    agent
        .says("statusline", json!({"agent_state": "idle"}))
        .await;
    drawn.finished_once(&agent).await;
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn esc_in_a_gemini_turn_leaves_it_idle_and_not_finished() {
    let mut drawn = Drawn::start(&fixture("gemini-idle")).await;
    let agent = drawn.agent("gemini").await;
    agent.says("SessionStart", json!({})).await;
    agent.prompted("run it").await;
    drawn.draw(&fixture("gemini-working"));
    agent
        .says("statusline", json!({"agent_state": "working"}))
        .await;
    drawn.status_is(&agent, "working").await;
    drawn.draw(&fixture("gemini-interrupted"));
    drawn.status_stays(&agent, "working", SEEN).await;
    agent
        .says("statusline", json!({"agent_state": "idle"}))
        .await;
    drawn.status_is(&agent, "idle").await;
    let lost = flywheel_hub::report::LOST_AFTER + SEEN;
    drawn.status_stays(&agent, "idle", lost).await;
    assert_eq!(drawn.finished(&agent), 0);
    drawn.hub.stop().await;
}

async fn connecting() -> (Drawn, Agent) {
    let drawn = Drawn::start(&gemini_line("")).await;
    drawn
        .hub
        .hub
        .set_agent_url(format!("http://{}", drawn.hub.addr));
    let agent = drawn.agent("gemini").await;
    drawn.typed_is("/mcp").await;
    (drawn, agent)
}

const QUIET: Duration = Duration::from_secs(7);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_opens_and_closes_agys_tool_screen_when_no_one_types() {
    let (drawn, _agent) = connecting().await;
    drawn.draw(&gemini_line("/mcp"));
    drawn.typed_is("/mcp\r").await;
    drawn.draw(&fixture("gemini-mcp-screen").replace("fwA", "flywheel"));
    drawn.typed_is("/mcp\r\x1b").await;
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_takes_back_its_command_when_the_operator_is_typing() {
    let (drawn, _agent) = connecting().await;
    drawn.draw(&gemini_line("fix the parser/mcp"));
    drawn.typed_is("/mcp\x7f\x7f\x7f\x7f").await;
    drawn.typed_stays("/mcp\x7f\x7f\x7f\x7f", SEEN).await;
    drawn.hub.stop().await;

    let (drawn, _agent) = connecting().await;
    drawn.draw(&gemini_line("/mcpfix the parser"));
    let erased = "/mcp\x01\x1b[3~\x1b[3~\x1b[3~\x1b[3~\x05";
    drawn.typed_is(erased).await;
    drawn.typed_stays(erased, SEEN).await;
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_follows_when_a_dialog_covers_the_command_or_the_screen_is_closed() {
    let (drawn, _agent) = connecting().await;
    drawn.draw(&fixture("gemini-approval-command"));
    drawn.typed_stays("/mcp", QUIET).await;
    drawn.hub.stop().await;

    let (drawn, _agent) = connecting().await;
    drawn.draw(&gemini_line("/mcp"));
    drawn.typed_is("/mcp\r").await;
    drawn.draw(&fixture("gemini-mcp-screen"));
    drawn.typed_stays("/mcp\r", SEEN).await;
    drawn.draw(&fixture("gemini-approval-command"));
    drawn.typed_stays("/mcp\r", 3 * SEEN).await;
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_takes_back_its_command_when_a_prompt_was_taken_before_its_enter() {
    let (drawn, agent) = connecting().await;
    agent.prompted("fix the parser").await;
    drawn.draw(&format!("⣯ Running command... 4s\n{}", gemini_line("/mcp")));
    drawn.typed_is("/mcp\x7f\x7f\x7f\x7f").await;
    drawn.typed_stays("/mcp\x7f\x7f\x7f\x7f", SEEN).await;
    drawn.hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_prompt_within_the_settle_time_after_a_lost_stop_still_makes_two_turns() {
    for started_first in [false, true] {
        let mut drawn = Drawn::start(&fixture("codex-idle")).await;
        rollout(&drawn.hub, &[]);
        let agent = drawn.agent("codex").await;
        agent
            .says("SessionStart", json!({"source": "startup"}))
            .await;
        agent.prompted("fix it").await;
        drawn.draw(&fixture("codex-working"));
        drawn.status_is(&agent, "working").await;
        drawn.status_stays(&agent, "working", SEEN).await;
        let end = json!({"type": "task_complete", "last_agent_message": "Fixed it."});
        rollout(&drawn.hub, &[end]);
        drawn.draw(&fixture("codex-idle"));
        drawn.status_stays(&agent, "working", SEEN).await;
        let mut finished = 0;
        let started = json!({"type": "task_started"});
        if started_first {
            rollout(&drawn.hub, std::slice::from_ref(&started));
            support::eventually_async("the lost end", support::WAIT, async || {
                finished += drawn.finished(&agent);
                (finished > 0).then_some(())
            })
            .await;
        }
        agent.prompted("again").await;
        if !started_first {
            rollout(&drawn.hub, &[started]);
        }
        drawn.draw(&fixture("codex-working"));
        drawn.status_is(&agent, "working").await;
        let lost = flywheel_hub::report::LOST_AFTER + SEEN;
        drawn.status_stays(&agent, "working", lost).await;
        assert_eq!(finished + drawn.finished(&agent), 1, "{started_first}");
        agent
            .says("Stop", json!({"last_assistant_message": "Done again."}))
            .await;
        drawn.finished_once(&agent).await;
        let turns = drawn.turns(&agent).await;
        assert_eq!(turns["session"]["turns"], 2, "{turns}");
        drawn.hub.stop().await;
    }
}

impl Drawn {
    async fn background_is(&self, agent: &Agent, want: u64) {
        support::eventually_async("the background count", support::WAIT, async || {
            let session = self.turns(agent).await["session"].clone();
            if session["background"] == want {
                Ok(())
            } else {
                Err(session)
            }
        })
        .await;
    }
}

fn ran(id: &str, status: &str) -> Value {
    json!({"type": "item_completed", "item":
        {"type": "CommandExecution", "id": id, "status": status}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_command_left_running_at_the_end_of_a_turn_shows_until_its_rollout_says_it_ended() {
    let drawn = Drawn::start(&fixture("codex-idle")).await;
    rollout(&drawn.hub, &[]);
    let agent = drawn.agent("codex").await;
    agent
        .says("SessionStart", json!({"source": "startup"}))
        .await;
    agent.prompted("serve it").await;
    let call = |id: &str, command: &str| json!({"tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": command}});
    agent
        .says("PreToolUse", call("exec-1", "python3 -m http.server"))
        .await;
    agent.says("PreToolUse", call("exec-2", "sleep 1")).await;
    agent
        .says(
            "PreToolUse",
            merged(call("exec-3", "sleep 9"), &json!({"agent_id": "kid"})),
        )
        .await;
    rollout(&drawn.hub, &[ran("exec-2", "completed")]);
    agent
        .says("Stop", json!({"last_assistant_message": "Serving."}))
        .await;
    drawn.background_is(&agent, 1).await;
    let detail = drawn.turns(&agent).await;
    let shells: Vec<&Value> = detail["session"]["work"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["source"] == "shell")
        .collect();
    assert_eq!(shells.len(), 1, "{detail}");
    assert_eq!(shells[0]["title"], "python3 -m http.server");
    assert_eq!(shells[0]["status"], "active");
    drawn.status_is(&agent, "done").await;
    rollout(
        &drawn.hub,
        &[ran("exec-9", "completed"), ran("exec-1", "failed")],
    );
    drawn.background_is(&agent, 0).await;

    agent.prompted("try again").await;
    agent.says("PreToolUse", call("exec-4", "rm x")).await;
    rollout(&drawn.hub, &[ran("exec-4", "declined")]);
    agent.says("Interrupt", json!({})).await;
    drawn.background_is(&agent, 0).await;
    drawn.hub.stop().await;
}
