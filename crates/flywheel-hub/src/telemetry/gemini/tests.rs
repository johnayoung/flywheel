use super::*;

const ROOT: &str = "3e7043a5-65fe-47b0-beeb-e65c36376721";
const CHILD: &str = "1fe2ab24-bf1d-4bfe-87fa-f29b54d74745";

fn rows(name: &str) -> Vec<Value> {
    let path = format!("{}/tests/fixtures/agy/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn feed(track: &mut Track, row: &Value) -> Vec<Step> {
    let event = row["event"].as_str().unwrap();
    if event == "statusLine" {
        track.status(&row["payload"], Screen::BLANK)
    } else {
        track.hook(event, &row["payload"])
    }
}

fn names(steps: &[Step]) -> Vec<&'static str> {
    steps.iter().map(|s| s.event).collect()
}

fn hook(event: &str, id: &str, extra: Value) -> Value {
    let mut payload = json!({ "conversationId": id, "rootConversationId": ROOT });
    for (key, value) in extra.as_object().unwrap() {
        payload[key] = value.clone();
    }
    json!({ "event": event, "payload": payload })
}

fn status(state: &str, pending: bool) -> Value {
    json!({ "event": "statusLine", "payload": {
        "agent_state": state, "conversation_id": ROOT, "tool_confirmation_pending": pending,
    }})
}

fn prompted(track: &mut Track, text: &str) -> Vec<Step> {
    feed(
        track,
        &hook(
            "PreInvocation",
            ROOT,
            json!({ "invocationNum": 0, "lastUserInput": text }),
        ),
    )
}

fn started(track: &mut Track, id: &str, tool: &str, args: Value) -> Vec<Step> {
    feed(
        track,
        &hook(
            "PreToolUse",
            id,
            json!({ "toolCall": { "name": tool, "args": args } }),
        ),
    )
}

#[test]
fn a_captured_turn_with_a_subagent_is_one_turn_that_ends_once_after_the_child() {
    let mut all = rows("tui-subagent.jsonl");
    all.extend(rows("statusline.jsonl"));
    all.sort_by(|a, b| {
        a["t"]
            .as_f64()
            .unwrap()
            .total_cmp(&b["t"].as_f64().unwrap())
    });
    let mut track = Track::default();
    let steps: Vec<Step> = all.iter().flat_map(|row| feed(&mut track, row)).collect();
    let events = names(&steps);
    let count = |name: &str| events.iter().filter(|e| **e == name).count();
    assert_eq!(count("UserPromptSubmit"), 1, "{events:?}");
    assert_eq!(count("Stop"), 1, "{events:?}");
    assert_eq!(count("SubagentStart"), 1, "{events:?}");
    assert_eq!(count("SubagentStop"), 1, "{events:?}");
    assert_eq!(events.last(), Some(&"Stop"), "{events:?}");
    let asked = steps
        .iter()
        .find(|s| s.event == "PermissionRequest")
        .unwrap();
    assert_eq!(asked.payload["agent_id"], CHILD);
    assert_eq!(asked.payload["tool_name"], "Bash");
    assert_eq!(asked.payload["tool_input"]["command"], "touch sub.txt");
}

#[test]
fn a_turn_without_the_tui_gives_the_tools_under_the_names_the_hub_knows() {
    let mut track = Track::default();
    let steps: Vec<Step> = rows("print-auto-approve.jsonl")
        .iter()
        .flat_map(|row| feed(&mut track, row))
        .collect();
    let tools: Vec<(&str, &str)> = steps
        .iter()
        .filter_map(|s| Some((s.event, s.payload["tool_name"].as_str()?)))
        .collect();
    assert_eq!(
        tools,
        [
            ("PreToolUse", "mcp__fwB__hub_ping"),
            ("PostToolUse", "mcp__fwB__hub_ping"),
            ("PreToolUse", "Bash"),
            ("PostToolUse", "Bash"),
        ]
    );
    assert_eq!(names(&steps).last(), Some(&"Stop"));
}

fn cut(track: &mut Track) -> Vec<Step> {
    let screen = Screen {
        cut: true,
        ..Screen::BLANK
    };
    track.status(&status("idle", false)["payload"], screen)
}

#[test]
fn esc_interrupts_the_turn_once_the_status_line_said_it_worked() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    assert!(cut(&mut track).is_empty(), "a line from before the prompt");
    assert!(feed(&mut track, &status("working", false)).is_empty());
    let steps = cut(&mut track);
    assert_eq!(names(&steps), [INTERRUPT]);
    let drafts = drafts(steps[0].event, &steps[0].payload, 1);
    assert!(matches!(
        drafts[..],
        [Draft {
            what: What::TurnFinished { ending: None, .. },
            ..
        }]
    ));
    assert!(cut(&mut track).is_empty(), "once");
    assert_eq!(names(&prompted(&mut track, "go")), ["UserPromptSubmit"]);
}

#[test]
fn a_no_that_ends_the_turn_is_an_interrupt() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    let call = json!({ "id": "c1", "name": "write_file", "args": { "Path": "/r/a" } });
    feed(
        &mut track,
        &hook("PreToolUse", ROOT, json!({ "toolCall": call })),
    );
    feed(&mut track, &status("tool_use", true));
    let mut dismissed = track.clone();
    assert_eq!(
        names(&feed(&mut dismissed, &status("idle", false))),
        [INTERRUPT]
    );
    let declined = json!({ "toolCall": call, "error": "User declined the tool call" });
    feed(&mut track, &hook("PostToolUse", ROOT, declined));
    assert_eq!(
        names(&feed(&mut track, &status("idle", false))),
        [INTERRUPT]
    );
}

#[test]
fn a_worked_turn_whose_stop_was_lost_is_finished_and_not_interrupted() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    feed(&mut track, &status("working", false));
    assert!(feed(&mut track, &status("idle", false)).is_empty());
    let late = Instant::now() + LOST_AFTER;
    assert_eq!(
        names(&track.clone().lost_end(late, true)),
        [INTERRUPT],
        "the screen drew it late"
    );
    let mut next = track.clone();
    assert_eq!(
        names(&prompted(&mut next, "more")),
        ["Stop", "UserPromptSubmit"]
    );
    assert_eq!(names(&track.lost_end(late, false)), ["Stop"]);
    let stop = hook("Stop", ROOT, json!({}));
    assert!(feed(&mut track, &stop).is_empty(), "a late report");
}

#[test]
fn a_resumed_conversation_says_so_once_and_sees_its_first_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript_full.jsonl");
    let before = "{\"type\":\"USER_INPUT\"}\n";
    std::fs::write(&path, before).unwrap();
    let mut track = Track::resuming(Some(&path));
    assert!(!track.take_resume(), "no hook has spoken");
    std::fs::write(&path, format!("{before}{{\"type\":\"CHECKPOINT\"}}\n")).unwrap();
    assert!(track.compacted(&path));
    assert!(!track.compacted(&path));
    prompted(&mut track, "go");
    assert!(track.take_resume());
    assert!(!track.take_resume());
    std::fs::write(
        &path,
        format!("{before}{{\"type\":\"CHECKPOINT\"}}\n{{\"type\":\"CHECKPOINT\"}}\n"),
    )
    .unwrap();
    assert!(track.compacted(&path), "the first hook keeps the place");
}

#[test]
fn an_approval_is_asked_once_and_its_answer_resumes_the_turn() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    started(
        &mut track,
        ROOT,
        "write_file",
        json!({ "Path": "/r/a.txt" }),
    );
    let asked = feed(&mut track, &status("tool_use", true));
    assert_eq!(names(&asked), ["PermissionRequest"]);
    assert_eq!(asked[0].payload["tool_name"], "Write");
    assert_eq!(asked[0].payload["tool_input"]["file_path"], "/r/a.txt");
    assert!(feed(&mut track, &status("tool_use", true)).is_empty());
    assert_eq!(
        names(&feed(&mut track, &status("working", false))),
        [RESUMED]
    );
}

#[test]
fn an_approval_names_the_call_that_waits_and_not_one_already_running() {
    let start = |track: &mut Track, id: &str, command: &str| {
        let call = json!({ "id": id, "name": "run_command", "args": { "CommandLine": command } });
        feed(
            track,
            &hook("PreToolUse", ROOT, json!({ "toolCall": call })),
        );
    };
    let asked = |steps: &[Step]| steps[0].payload["tool_input"]["command"].clone();
    let mut track = Track::default();
    prompted(&mut track, "go");
    start(&mut track, "c1", "npm run dev");
    let mut together = track.clone();
    let next = json!({ "invocationNum": 1, "lastUserInput": "go" });
    feed(&mut track, &hook("PreInvocation", ROOT, next));
    start(&mut track, "c2", "rm -rf build");
    let pending = status("tool_use", true);
    assert_eq!(asked(&feed(&mut track, &pending)), "rm -rf build");

    start(&mut together, "c2", "rm -rf build");
    assert!(together.asks_one_of_several(&pending["payload"]));
    let mut in_turn = together.clone();
    let shown = |_: &str, input: &Value| input["command"] == "rm -rf build";
    let screen = Screen {
        asks: &shown,
        ..Screen::BLANK
    };
    let steps = together.status(&pending["payload"], screen);
    assert_eq!(asked(&steps), "rm -rf build", "the dialog names it");

    assert_eq!(asked(&feed(&mut in_turn, &pending)), "npm run dev");
    feed(&mut in_turn, &status("tool_use", false));
    let steps = feed(&mut in_turn, &pending);
    assert_eq!(asked(&steps), "rm -rf build", "the first was answered");
}

#[test]
fn a_declined_tool_is_a_denial_and_a_failing_command_a_failure() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    let done = |extra: Value| {
        let mut body =
            json!({ "toolCall": { "name": "run_command", "args": { "CommandLine": "x" } } });
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        hook("PostToolUse", ROOT, body)
    };
    let denied = feed(
        &mut track,
        &done(json!({ "error": "user denied permission for command(x)" })),
    );
    assert_eq!(names(&denied), ["PermissionDenied"]);
    let failed = feed(
        &mut track,
        &done(json!({ "result": "Command exited with code 2.\n\nno" })),
    );
    assert_eq!(names(&failed), ["PostToolUseFailure"]);
    assert_eq!(failed[0].payload["error"], "exit code 2");
}

#[test]
fn a_question_is_seen_when_the_tool_starts() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    let steps = started(
        &mut track,
        ROOT,
        QUESTION,
        json!({ "questions": [{ "question": "tea or coffee?", "options": ["Tea", "Coffee"] }] }),
    );
    assert_eq!(names(&steps), ["PreToolUse", "PermissionRequest"]);
    assert_eq!(steps[1].payload["tool_name"], "AskUserQuestion");
    assert_eq!(
        steps[1].payload["tool_input"]["questions"][0]["options"][1]["label"],
        "Coffee"
    );
}

#[test]
fn the_account_email_never_leaves_the_status_line() {
    for row in rows("statusline.jsonl") {
        let clean = without_account(row["payload"].clone());
        assert!(!clean.to_string().contains("user@example.invalid"));
    }
}

#[test]
fn the_status_line_gives_context_and_only_the_quota_the_model_spends() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy/confirmation-pending.json"
    );
    let mut payload: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let read = |payload: &Value| -> Vec<What> {
        status_line(payload, 5)
            .into_iter()
            .map(|d| d.what)
            .collect()
    };
    let windows = |all: &[What]| -> Vec<(String, f64)> {
        all.iter()
            .filter_map(|w| {
                let What::RateLimit {
                    window, used_pct, ..
                } = w
                else {
                    return None;
                };
                Some((window.clone(), *used_pct))
            })
            .collect()
    };
    let seen = read(&payload);
    assert!(seen.iter().any(|w| matches!(
        w,
        What::ContextUsage {
            used: 53_639,
            window: 1_048_576,
            exact: true
        }
    )));
    assert_eq!(
        windows(&seen),
        [("five_hour".to_owned(), 7.3), ("seven_day".to_owned(), 3.6)]
    );
    payload["model"]["id"] = json!("Claude Sonnet 5.5 (Low)");
    assert_eq!(
        windows(&read(&payload)),
        [("3p-5h".to_owned(), 0.0), ("3p-weekly".to_owned(), 0.0)]
    );
}

#[test]
fn a_checkpoint_row_added_since_the_last_look_is_a_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript_full.jsonl");
    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy/tools-resume-compact.full.jsonl"
    );
    let text = std::fs::read_to_string(source).unwrap();
    let last = text.trim_end().rfind('\n').unwrap() + 1;
    std::fs::write(&path, &text[..last]).unwrap();
    let mut track = Track::default();
    assert!(!track.compacted(&path));
    assert!(!track.compacted(&path));
    std::fs::write(&path, &text).unwrap();
    assert!(track.compacted(&path));
    assert!(!track.compacted(&path));
}

#[test]
fn a_command_still_running_at_the_stop_is_background_work_until_it_ends() {
    let mut track = Track::default();
    prompted(&mut track, "go");
    let call = json!({ "id": "c1", "name": "run_command", "args": { "CommandLine": "sleep 12" } });
    feed(
        &mut track,
        &hook("PreToolUse", ROOT, json!({ "toolCall": call })),
    );
    let steps = feed(&mut track, &hook("Stop", ROOT, json!({})));
    assert_eq!(names(&steps), [BACKGROUND, "Stop"]);
    let draft = background(&steps[0]).unwrap();
    assert!(
        matches!(&draft.what, What::BackgroundStarted { task, summary, .. }
            if task == "c1" && summary.as_deref() == Some("sleep 12")),
    );
    let done = json!({ "toolCall": call, "result": "Command exited with code 0." });
    let steps = feed(&mut track, &hook("PostToolUse", ROOT, done));
    assert_eq!(names(&steps), [BACKGROUND_END], "the turn is over");
    assert_eq!(names(&prompted(&mut track, "go")), [RESUMED]);
}

#[test]
fn agys_tool_names_become_the_ones_the_hub_groups_by() {
    for (raw, args, name) in [
        ("read_file", json!({ "Path": "/r/a" }), "Read"),
        (
            "write_file",
            json!({ "Path": "/r/a", "Content": "x" }),
            "Write",
        ),
        (
            "edit_file",
            json!({ "Path": "/r/a", "Target": "x" }),
            "Edit",
        ),
        (
            "replace_file_content",
            json!({ "TargetFile": "/r/a" }),
            "Edit",
        ),
    ] {
        let (named, input) = call(raw, &args);
        assert_eq!(
            (named.as_str(), &input["file_path"]),
            (name, &json!("/r/a"))
        );
    }
    assert_eq!(
        call("mcp_flywheel_ask_operator", &json!({})).0,
        "mcp__flywheel__ask_operator"
    );
    assert_eq!(call("send_message", &json!({})).0, "send_message");
}

#[test]
fn an_idle_line_no_stop_follows_ends_the_turn_and_newer_work_does_not() {
    let mut track = Track::default();
    prompted(&mut track, "fix it");
    assert!(feed(&mut track, &status("idle", false)).is_empty());
    let late = Instant::now() + LOST_AFTER;
    assert!(track.clone().lost_end(Instant::now(), false).is_empty());
    assert_eq!(names(&track.clone().lost_end(late, false)), ["Stop"]);

    let mut working = track.clone();
    feed(&mut working, &status("working", false));
    assert!(working.lost_end(late, false).is_empty());
    let mut asking = track.clone();
    feed(&mut asking, &status("idle", true));
    assert!(asking.lost_end(late, false).is_empty());
    let mut stopped = track.clone();
    feed(&mut stopped, &hook("Stop", ROOT, json!({})));
    assert!(stopped.lost_end(late, false).is_empty());

    assert_eq!(names(&track.lost_end(late, false)), ["Stop"]);
    assert!(track.lost_end(late, false).is_empty(), "once");
}

#[test]
fn esc_before_the_first_working_line_is_an_interrupt_when_the_next_prompt_comes() {
    let cut = Screen {
        cut: true,
        ..Screen::BLANK
    };
    let mut track = Track::default();
    prompted(&mut track, "first");
    let idle = status("idle", false);
    assert!(track.status(&idle["payload"], cut).is_empty());
    let late = Instant::now() + LOST_AFTER;
    assert_eq!(names(&track.clone().lost_end(late, false)), [INTERRUPT]);
    assert!(track.status(&idle["payload"], Screen::BLANK).is_empty());
    assert_eq!(
        names(&prompted(&mut track, "second")),
        [INTERRUPT, "UserPromptSubmit"]
    );

    let mut track = Track::default();
    prompted(&mut track, "first");
    track.status(&idle["payload"], cut);
    feed(&mut track, &status("working", false));
    track.status(&idle["payload"], Screen::BLANK);
    assert_eq!(
        names(&prompted(&mut track, "second")),
        ["Stop", "UserPromptSubmit"],
        "a line left from the turn before does not count once this one worked"
    );
}

#[test]
fn agys_question_is_an_ask_the_hub_can_type_into_its_dialog() {
    let asked = |id: &str, questions: Value| {
        let mut track = Track::default();
        prompted(&mut track, "go");
        let call =
            json!({ "id": "q1", "name": "ask_question", "args": { "questions": questions } });
        feed(
            &mut track,
            &hook("PreToolUse", id, json!({ "toolCall": call })),
        )
        .iter()
        .flat_map(|step| drafts(step.event, &step.payload, 1))
        .map(|draft| draft.what)
        .collect::<Vec<_>>()
    };
    let two = json!([
        { "question": "Which drink?", "options": ["Tea", "Coffee"], "is_multi_select": false },
        { "question": "Which snacks?", "options": ["Nuts", "Cake"], "is_multi_select": true },
    ]);
    let seen = asked(ROOT, two.clone());
    let at = seen
        .iter()
        .position(|w| matches!(w, What::Asked { .. }))
        .unwrap();
    assert!(matches!(seen[at + 1], What::WaitStarted { .. }));
    let What::Asked {
        questions, dialog, ..
    } = &seen[at]
    else {
        unreachable!()
    };
    assert!(dialog);
    let kinds: Vec<_> = questions.iter().map(|q| q.kind).collect();
    assert_eq!(kinds, [QuestionType::Choice, QuestionType::Multi]);
    let untyped = |seen: Vec<What>| !seen.iter().any(|w| matches!(w, What::Asked { .. }));
    assert!(untyped(asked(CHILD, two)), "a subagent's");
    let many: Vec<String> = (0..9).map(|n| format!("option {n}")).collect();
    let many = json!([{ "question": "Which?", "options": many }]);
    assert!(untyped(asked(ROOT, many)), "more options than digits");
}
