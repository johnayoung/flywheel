#![cfg(unix)]

use crate::script;
use crate::support::{wait_until, wait_until_or};

use chrono::Utc;
use flywheel::hub_flywheel::{AUTOPILOT_ACTIVITY, HubFlywheel};
use flywheel_core::lifecycle::{Attempt, Lifecycle, Outcome, Status};
use flywheel_core::store::{AttemptStore, LifecycleStore};
use flywheel_core::store_sqlite::SqliteStore;
use flywheel_hub::autopilot::{GateDecision, GateRefused};
use flywheel_hub::flywheel::FlywheelProvider;
use flywheel_orchestrator::home::{Home, resolve_project};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use script::write_script;

const WAIT: Duration = Duration::from_secs(90);

const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.0 (Claude Code)'; exit 0; fi
IFS= read -r first || first=""
case "$first" in
*"discovery dispatcher"*)
  echo "discovery $(date +%s.%N)" >> "$FAKE_STATE/claude.log"
  if [ -e "$FAKE_STATE/authored" ]; then
    J='```json\n{\"verdicts\": []}\n```'
  else
  J='```json\n{\"verdicts\": [{\"tier\": 6, \"relevant\": true, \"reason\": \"the parser has no tests\", \"findings\": [{\"id\": \"parser-tests\", \"title\": \"Cover the parser\", \"detail\": \"no tests\", \"evidence\": [\"src/parser.sh:1\"], \"urgency\": 4, \"importance\": 6, \"blocks\": 1, \"effort\": 2, \"ready\": true}]}, {\"tier\": 4, \"relevant\": true, \"reason\": \"a README was promised\", \"findings\": [{\"id\": \"readme\", \"title\": \"Write the promised README\", \"urgency\": 5, \"importance\": 5, \"effort\": 1}]}]}\n```'
  fi
  ;;
*"headless authoring agent"*"Cover the parser"*)
  echo "authoring cover-parser $(date +%s.%N)" >> "$FAKE_STATE/claude.log"
  : > "$FAKE_STATE/authored"
  J='```json\n{\"tasks\": [{\"task\": {\"id\": \"cover-parser\", \"goal\": \"Cover the parser with tests.\", \"graders\": [{\"type\": \"command\", \"name\": \"check\", \"run\": \"sh check.sh\"}, {\"type\": \"manual\", \"instruction\": \"Confirm the parser fixtures are realistic\"}], \"tags\": [], \"context\": {}}, \"authoritative_grader\": \"sh check.sh\", \"grader_source\": \"repo_command\", \"grader_target\": \"check.sh\", \"creates_files\": [\"tests/parser_test.sh\"], \"assumptions\": [\"shell tests are fine\"]}], \"dropped\": \"\"}\n```'
  ;;
*"headless authoring agent"*)
  echo "authoring readme $(date +%s.%N)" >> "$FAKE_STATE/claude.log"
  J='```json\n{\"tasks\": [], \"dropped\": \"no committed check can grade a README\"}\n```'
  ;;
*)
  echo "worker $(date +%s.%N)" >> "$FAKE_STATE/claude.log"
  id=$(basename "$PWD")
  date +%s%N > "work-$id.txt"
  git add -A >/dev/null 2>&1 && git commit -qm "work $id" >/dev/null 2>&1
  J='<!-- LOOP_STATUS -->\n{\"intent\":\"verify\",\"reason\":\"done\"}\n<!-- /LOOP_STATUS -->'
  ;;
esac
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-fake","model":"claude-fake-1"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"'"$J"'","num_turns":1,"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'
"#;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn adopted_repo(root: &Path, home: &Path) -> PathBuf {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("check.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(root.join("src/parser.sh"), "echo parse\n").unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(
        root,
        &["config", "user.email", "hub-autopilot@example.invalid"],
    );
    git(root, &["config", "user.name", "hub autopilot"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "adopt"]);
    let project = resolve_project(&Home::at(home), root).unwrap();
    project.paths.root().to_path_buf()
}

fn flywheel_home(dir: &Path) -> PathBuf {
    dir.join("flywheel-home")
}

struct Server {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn path_with_bin(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn start(dir: &Path) -> Server {
    start_in(dir, Some(&dir.join("state")))
}

fn start_in(dir: &Path, state: Option<&Path>) -> Server {
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let state_dir = state.map_or_else(|| flywheel_home(dir).join("hub"), Path::to_path_buf);
    let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
    command.args(["hub", "serve", "--port", "0"]);
    if let Some(state) = state {
        command.arg("--state-dir").arg(state);
    }
    let mut child = command
        .env("PATH", path_with_bin(dir))
        .env("SHELL", "/bin/sh")
        .env("HOME", &home)
        .env("FLYWHEEL_HOME", flywheel_home(dir))
        .env("FAKE_STATE", dir)
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
        .env("CODEX_HOME", dir.join("codex-home"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next().unwrap().unwrap();
    let port = first
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("unexpected banner {first:?}"));
    std::thread::spawn(move || for _ in lines {});
    let token = std::fs::read_to_string(state_dir.join("token"))
        .unwrap()
        .trim()
        .to_owned();
    Server { child, port, token }
}

fn http(server: &Server, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        server.port,
        server.token,
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let raw = String::from_utf8_lossy(&raw);
    let (head, payload) = raw.split_once("\r\n\r\n").unwrap();
    let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
    let payload = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(payload)
    } else {
        payload.to_owned()
    };
    (
        status,
        serde_json::from_str(&payload).unwrap_or(Value::Null),
    )
}

fn dechunk(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size, tail)) = rest.split_once("\r\n") {
        let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        out.push_str(&tail[..size]);
        rest = &tail[size + 2..];
    }
    out
}

fn query(path: &Path) -> String {
    path.to_string_lossy()
        .replace('%', "%25")
        .replace('/', "%2F")
}

fn screen_text(server: &Server, sid: &str) -> String {
    let (_, screen) = http(server, "GET", &format!("/api/sessions/{sid}/screen"), None);
    screen["lines"]
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn queued(db: &Path, run_id: &str) -> Vec<(String, Value)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT kind, payload_json FROM control_commands \
             WHERE run_id = ?1 AND claimed_at IS NULL ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([run_id], |row| {
            let kind: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((kind, serde_json::from_str(&payload).unwrap()))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn activity_kinds(server: &Server) -> Vec<String> {
    let (code, page) = http(server, "GET", "/api/activity?machines=none&limit=200", None);
    assert_eq!(code, 200, "{page}");
    page["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["kind"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn the_hub_starts_reads_pauses_gates_and_stops_the_real_autopilot() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    write_script(&dir.join("bin/claude"), FAKE_CLAUDE);
    let root = dir.join("repo");
    let project = adopted_repo(&root, &flywheel_home(&dir));
    let db = project.join("flywheel.sqlite");
    let server = start(&dir);
    let (code, workspace) = http(
        &server,
        "POST",
        "/api/workspaces",
        Some(json!({ "name": "pilot", "folders": [{"path": root}] })),
    );
    assert_eq!(code, 201, "{workspace}");
    let workspace_id = workspace["id"].as_str().unwrap().to_owned();
    let view = || {
        let (code, answer) = http(
            &server,
            "GET",
            &format!("/api/flywheel/autopilot?folder={}", query(&root)),
            None,
        );
        assert_eq!(code, 200, "{answer}");
        answer
    };

    wait_until("the monitor to watch the folder", WAIT, || {
        let (_, list) = http(&server, "GET", "/api/flywheel", None);
        (list["folders"][0]["folder"] == json!(root)).then_some(())
    });
    let before = view();
    assert_eq!(before["view"]["state"], "absent");
    assert_eq!(before["view"]["live"], false);
    assert_eq!(before["view"]["tiers"].as_array().unwrap().len(), 11);
    assert_eq!(before["view"]["config"]["landing"], "merge");

    let start_body = |confirm: bool| json!({ "folder": root, "workspace_id": workspace_id, "confirm": confirm, "cols": 120, "rows": 30 });
    let (code, refused) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/start",
        Some(start_body(false)),
    );
    assert_eq!(code, 400, "{refused}");
    let (code, session) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/start",
        Some(start_body(true)),
    );
    assert_eq!(code, 201, "{session}");
    assert_eq!(session["name"], "fw autopilot");
    let argv: Vec<&str> = session["command"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(argv[3], "fw-autopilot");
    assert_eq!(argv[5..], ["autopilot"], "the daemon, never --once");
    let sid = session["id"].as_str().unwrap().to_owned();

    let last_view = std::cell::RefCell::new(Value::Null);
    let decided = wait_until_or(
        "the first cycle's decision",
        WAIT,
        || {
            let answer = view();
            *last_view.borrow_mut() = answer.clone();
            let view = &answer["view"];
            (view["decision"]["emitted"] == 1 && view["candidates"][0]["state"] == "pending")
                .then_some(answer)
        },
        || {
            let (_, panel) = http(
                &server,
                "GET",
                &format!("/api/flywheel/panel?folder={}", query(&root)),
                None,
            );
            format!(
                "last view: {}\npanel problem: {}\ndaemon session:\n{}\nclaude calls:\n{}",
                last_view.borrow(),
                panel["problem"],
                screen_text(&server, &sid),
                std::fs::read_to_string(dir.join("claude.log")).unwrap_or_default()
            )
        },
    );
    let pilot = &decided["view"];
    assert_eq!(pilot["live"], true, "{pilot}");
    assert_eq!(decided["sessions"][0]["id"], json!(sid));
    let decision = &pilot["decision"];
    assert_eq!(decision["dropped"], 1);
    assert_eq!(decision["emitted_tasks"][0]["task_id"], "cover-parser");
    assert_eq!(
        decision["dropped_findings"][0]["reason"],
        "no committed check can grade a README"
    );
    assert_eq!(decision["dropped_findings"][0]["tier"], 4);
    let tier = |n: usize| pilot["tiers"][n - 1].clone();
    assert_eq!(tier(1)["verdict"], "prefiltered");
    assert_eq!(tier(1)["preemptive"], true);
    assert_eq!(tier(6)["verdict"], "relevant");
    assert_eq!(tier(6)["emitted"], 1);
    assert_eq!(tier(4)["verdict"], "relevant");
    assert_eq!(tier(4)["emitted"], 0);
    let candidate = &pilot["candidates"][0];
    assert_eq!(candidate["task_id"], "cover-parser");
    assert_eq!(candidate["tier"], 6);
    assert_eq!(candidate["score"], 90.0);
    assert_eq!(candidate["grader_source"], "repo_command");
    assert_eq!(candidate["assumptions"], json!(["shell tests are fine"]));
    assert_eq!(candidate["state"], "pending");

    wait_until("the started and decision rows", WAIT, || {
        let kinds = activity_kinds(&server);
        ["autopilot.started", "autopilot.decision"]
            .iter()
            .all(|k| kinds.iter().any(|seen| seen == k))
            .then_some(())
    });

    let (code, again) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/start",
        Some(start_body(true)),
    );
    assert_eq!(code, 409, "{again}");
    assert_eq!(again["running"]["id"], json!(sid));

    let marker = PathBuf::from(format!(
        "{}.paused",
        project
            .join("logs/autopilot")
            .join(AUTOPILOT_ACTIVITY)
            .display()
    ));
    let (code, paused) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/pause",
        Some(json!({ "folder": root })),
    );
    assert_eq!(code, 200, "{paused}");
    assert_eq!(paused, json!({ "paused": true, "changed": true }));
    assert!(marker.is_file());
    wait_until("the daemon to hold", WAIT, || {
        (view()["view"]["state"] == "paused").then_some(())
    });
    let (code, resumed) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/resume",
        Some(json!({ "folder": root })),
    );
    assert_eq!(code, 200, "{resumed}");
    assert!(!marker.exists());
    wait_until("the daemon to run cycles again", WAIT, || {
        let state = view()["view"]["state"].clone();
        (state == "idle" || state == "running").then_some(())
    });

    let (code, worker) = http(
        &server,
        "POST",
        "/api/flywheel/worker",
        Some(json!({ "folder": root, "workspace_id": workspace_id, "tasks": ["cover-parser"] })),
    );
    assert_eq!(code, 201, "{worker}");
    let worker_id = worker["id"].as_str().unwrap().to_owned();
    wait_until("the scoped worker to settle", WAIT, || {
        screen_text(&server, &worker_id)
            .contains("fw worker exited with status")
            .then_some(())
    });
    let gated = wait_until("the gate to show", WAIT, || {
        let answer = view();
        (!answer["view"]["gates"].as_array().unwrap().is_empty()).then_some(answer)
    });
    let gate = gated["view"]["gates"][0].clone();
    assert_eq!(gate["task_id"], "cover-parser");
    assert_eq!(gate["autopilot"], true);
    assert_eq!(
        gate["instruction"],
        "Confirm the parser fixtures are realistic"
    );
    let run_id = gate["run_id"].as_str().unwrap().to_owned();
    let ordinal = gate["gate"].as_u64().unwrap();
    assert_eq!(gate["attempt"], 1);
    assert_eq!(gate["pending"], Value::Null);
    wait_until("the summary to count the gate", WAIT, || {
        let (_, list) = http(&server, "GET", "/api/flywheel", None);
        (list["folders"][0]["autopilot_gates"] == 1).then_some(())
    });
    let (_, panel) = http(
        &server,
        "GET",
        &format!("/api/flywheel/panel?folder={}", query(&root)),
        None,
    );
    let alerts: Vec<&str> = panel["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["kind"].as_str())
        .collect();
    assert_eq!(alerts, ["awaiting"], "{panel}");
    let later = view();
    let kept = &later["view"]["last_decided"];
    assert_eq!(kept["cycle"], decision["cycle"], "{later}");
    assert_eq!(
        kept["dropped_findings"][0]["reason"],
        "no committed check can grade a README"
    );
    assert_eq!(later["view"]["tiers"][5]["verdict"], "relevant");
    assert_eq!(later["view"]["tiers"][3]["dropped"], 1);

    let decide = |body: Value| {
        http(
            &server,
            "POST",
            "/api/flywheel/autopilot/decide",
            Some(body),
        )
    };
    let (code, denied) = decide(json!({
        "folder": root, "run": run_id, "decision": "deny", "confirm": true,
        "gate": ordinal, "attempt": 1, "feedback": "use real parser samples",
    }));
    assert_eq!(code, 200, "{denied}");
    assert_eq!(denied["kind"], "reject");
    let pending = wait_until("the gate to show its queued decision", WAIT, || {
        let answer = view();
        let gate = answer["view"]["gates"][0].clone();
        (gate["pending"]["kind"] == "reject").then_some(gate)
    });
    assert_eq!(pending["pending"]["command_id"], denied["command_id"]);
    let (code, twice) = decide(json!({
        "folder": root, "run": run_id, "decision": "approve", "confirm": true,
        "gate": ordinal, "attempt": 1,
    }));
    assert_eq!(code, 409, "{twice}");
    assert_eq!(queued(&db, &run_id).len(), 1, "nothing more enqueued");
    let row = wait_until("the decision's activity row", WAIT, || {
        let (_, page) = http(
            &server,
            "GET",
            "/api/activity?machines=none&limit=200",
            None,
        );
        page["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["kind"] == "autopilot.denied")
            .cloned()
    });
    assert_eq!(
        row["data"]["run_id"],
        json!(run_id),
        "a run id is not a secret"
    );
    assert_eq!(row["data"]["who"], "hub");
    assert_eq!(row["data"]["gate"], json!(ordinal));
    assert_eq!(row["data"]["attempt"], 1);
    assert_eq!(row["data"]["feedback"], true);
    assert!(
        !row.to_string().contains("use real parser samples"),
        "the feedback stays in the store: {row}"
    );
    wait_until("Needs you to drop the decided gate", WAIT, || {
        let (_, list) = http(&server, "GET", "/api/flywheel", None);
        let folder = &list["folders"][0];
        let awaiting = folder["alerts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|a| a["kind"] == "awaiting");
        (folder["autopilot_gates"] == 0 && !awaiting).then_some(())
    });
    let kinds_of = |answer: &Value| -> Vec<String> {
        answer["view"]["history"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["kind"].as_str().map(str::to_owned))
            .collect()
    };
    let history = wait_until("the history to hold the deny", WAIT, || {
        let answer = view();
        let kinds = kinds_of(&answer);
        (kinds.first().map(String::as_str) == Some("autopilot.denied")).then_some(kinds)
    });
    assert!(
        history.iter().any(|k| k == "autopilot.decision"),
        "{history:?}"
    );

    let (code, worker) = http(
        &server,
        "POST",
        "/api/flywheel/worker",
        Some(json!({ "folder": root, "workspace_id": workspace_id, "tasks": ["cover-parser"] })),
    );
    assert_eq!(code, 201, "{worker}");
    let worker_id = worker["id"].as_str().unwrap().to_owned();
    wait_until("the retried task to settle", WAIT, || {
        screen_text(&server, &worker_id)
            .contains("fw worker exited with status")
            .then_some(())
    });
    let regated = wait_until("the retry's gate to show", WAIT, || {
        let answer = view();
        let gate = answer["view"]["gates"][0].clone();
        (gate["attempt"] == 2).then_some(gate)
    });
    assert_eq!(regated["run_id"], json!(run_id), "the same run, retried");
    assert_eq!(regated["pending"], Value::Null);
    let attempt = 2;

    let (code, _) = decide(json!({
        "folder": root, "run": run_id, "decision": "approve", "gate": ordinal, "attempt": attempt,
    }));
    assert_eq!(code, 400, "unconfirmed");
    let (code, stale) = decide(json!({
        "folder": root, "run": run_id, "decision": "approve", "confirm": true,
        "gate": ordinal, "attempt": 1,
    }));
    assert_eq!(code, 409, "{stale}");
    assert!(queued(&db, &run_id).is_empty());
    let (code, unknown) = decide(json!({
        "folder": root, "run": "run-nope", "decision": "approve", "confirm": true,
    }));
    assert_eq!(code, 404, "{unknown}");
    let (code, approved) = decide(json!({
        "folder": root, "run": run_id, "decision": "approve", "confirm": true,
        "gate": ordinal, "attempt": attempt,
    }));
    assert_eq!(code, 200, "{approved}");
    assert_eq!(approved["kind"], "approve");
    assert_eq!(approved["task_id"], "cover-parser");
    assert_eq!(
        queued(&db, &run_id),
        vec![(
            "approve".to_owned(),
            json!({ "awaiting_ordinal": ordinal, "attempt_number": attempt })
        )],
        "exactly what `fw approve --gate --attempt` enqueues"
    );

    wait_until("the approve row", WAIT, || {
        kinds_of(&view())
            .first()
            .is_some_and(|k| k == "autopilot.approved")
            .then_some(())
    });

    let kinds = wait_until("the approval row", WAIT, || {
        let kinds = activity_kinds(&server);
        kinds
            .iter()
            .any(|k| k == "autopilot.approval_needed")
            .then_some(kinds)
    });
    assert!(!kinds.iter().any(|k| k == "autopilot.stopped"), "{kinds:?}");
    let decisions = |kinds: &[String]| kinds.iter().filter(|k| *k == "autopilot.decision").count();
    let announced = decisions(&kinds);
    assert!((1..=2).contains(&announced), "{kinds:?}");

    let (code, stopping) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/stop",
        Some(json!({ "folder": root })),
    );
    assert_eq!(code, 202, "{stopping}");
    assert_eq!(stopping["stopping"][0]["id"], json!(sid));
    let screen = wait_until("the daemon to exit", WAIT, || {
        let text = screen_text(&server, &sid);
        text.contains("fw autopilot exited with status")
            .then_some(text)
    });
    assert!(screen.contains("daemon stopped after"), "{screen}");
    wait_until("the view to say stopped", WAIT, || {
        let answer = view();
        (answer["view"]["state"] == "stopped" && answer["view"]["live"] == false).then_some(())
    });
    let kinds = wait_until("the stopped event", WAIT, || {
        let kinds = activity_kinds(&server);
        kinds
            .iter()
            .any(|k| k == "autopilot.stopped")
            .then_some(kinds)
    });
    assert_eq!(decisions(&kinds), announced, "{kinds:?}");
    let (code, _) = http(
        &server,
        "POST",
        "/api/flywheel/autopilot/stop",
        Some(json!({ "folder": root })),
    );
    assert_eq!(code, 409, "nothing runs now");

    let (code, worker) = http(
        &server,
        "POST",
        "/api/flywheel/worker",
        Some(json!({ "folder": root, "workspace_id": workspace_id, "tasks": ["cover-parser"] })),
    );
    assert_eq!(code, 201, "{worker}");
    let worker_id = worker["id"].as_str().unwrap().to_owned();
    let screen = wait_until("the approved task to land", WAIT, || {
        let text = screen_text(&server, &worker_id);
        text.contains("fw worker exited with status")
            .then_some(text)
    });
    assert!(screen.contains("cover-parser verified"), "{screen}");
    let landed = wait_until("the view to show it verified and archived", WAIT, || {
        let answer = view();
        let candidate = &answer["view"]["candidates"][0];
        (candidate["state"] == "verified" && candidate["archived"] == true).then_some(answer)
    });
    assert!(landed["view"]["gates"].as_array().unwrap().is_empty());

    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_fw"))
            .args(["hub", "autopilot"])
            .arg(&root)
            .args(args)
            .arg("--state-dir")
            .arg(dir.join("state"))
            .env("HOME", dir.join("home"))
            .env("FLYWHEEL_HOME", flywheel_home(&dir))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let status = cli(&["status"]);
    let text = String::from_utf8_lossy(&status.stdout);
    assert_eq!(status.status.code(), Some(0), "{text}");
    assert!(text.starts_with("autopilot: stopped"), "{text}");
    assert!(
        text.contains("config: target depth 5, landing merge, every 300.0s"),
        "{text}"
    );
    assert!(text.contains("emitted 1, dropped 1"), "{text}");
    assert!(
        text.contains("(tier 4): no committed check can grade a README"),
        "{text}"
    );
    assert!(
        text.contains("verified   tier  6 score     90.0  cover-parser  (run run-"),
        "{text}"
    );
    let history = text.split("decisions (newest first):").nth(1).unwrap_or("");
    let approved = history.find("approved gate").expect(&text);
    let denied = history.find("denied gate").expect(&text);
    let cycle = history.find("emitted 1, dropped 1").expect(&text);
    assert!(approved < denied && denied < cycle, "{text}");
    let unconfirmed = cli(&["start"]);
    assert_eq!(unconfirmed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unconfirmed.stderr).contains("not started"));
    let paused = cli(&["pause", "--json"]);
    let answer: Value = serde_json::from_slice(&paused.stdout).unwrap();
    assert_eq!(answer, json!({ "paused": true, "changed": true }));
    assert!(marker.is_file());
    assert_eq!(cli(&["resume"]).status.code(), Some(0));
    assert!(!marker.exists());
    let porcelain = Command::new("git")
        .args(["status", "--porcelain", "--ignored"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&porcelain.stdout), "");
}

fn seed_parked(db: &Path, project_id: &str, task_id: &str, run_id: &str) {
    let store = SqliteStore::open_partition(db, project_id).unwrap();
    let now = Utc::now();
    let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
    for status in [
        Status::Ready,
        Status::Running,
        Status::Validating,
        Status::AwaitingApproval,
    ] {
        lc.transition_to(status, "", Some(now)).unwrap();
    }
    lc.awaiting_manual_ordinal = Some(2);
    store.create_lifecycle(&lc).unwrap();
    let mut attempt = Attempt::new(1, now, run_id);
    attempt.outcome = Some(Outcome::Succeeded);
    store.save_attempt(run_id, &attempt, None).unwrap();
}

#[test]
fn a_deny_carries_feedback_and_binds_to_the_parked_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let root = dir.join("repo");
    let home = flywheel_home(&dir);
    let project = adopted_repo(&root, &home);
    let db = project.join("flywheel.sqlite");
    let project_id = project.file_name().unwrap().to_str().unwrap().to_owned();
    seed_parked(&db, &project_id, "gated", "run-gated");
    let provider = HubFlywheel::new("/usr/bin/false").with_home(&home);

    let deny = |gate: Option<u32>, attempt: Option<u32>| {
        provider.decide_gate(
            &root,
            &GateDecision {
                run_id: "run-gated".into(),
                approve: false,
                feedback: Some("fixtures are synthetic".into()),
                gate,
                attempt,
            },
        )
    };
    match deny(Some(1), None) {
        Err(GateRefused::NotThatGate(message)) => {
            assert!(message.contains("awaiting_ordinal=2"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(queued(&db, "run-gated").is_empty());
    let denied = deny(Some(2), Some(1)).unwrap();
    assert_eq!(denied.kind, "reject");
    assert_eq!((denied.gate, denied.attempt), (2, 1));
    assert_eq!(denied.task_id, "gated");
    assert_eq!(
        queued(&db, "run-gated"),
        vec![(
            "reject".to_owned(),
            json!({ "feedback": "fixtures are synthetic", "awaiting_ordinal": 2, "attempt_number": 1 })
        )]
    );
    assert!(matches!(
        provider.decide_gate(
            &root,
            &GateDecision {
                run_id: "run-missing".into(),
                approve: true,
                feedback: None,
                gate: None,
                attempt: None,
            }
        ),
        Err(GateRefused::UnknownRun(_))
    ));

    assert!(provider.set_autopilot_paused(&root, true).unwrap());
    assert!(
        project
            .join("logs/autopilot")
            .join(format!("{AUTOPILOT_ACTIVITY}.paused"))
            .is_file(),
        "the marker is the project's, never in the repo"
    );
    let view = provider.panel(&root).intake.unwrap();
    assert!(view.paused);
    assert_eq!(view.state.as_str(), "absent");
    assert_eq!(view.gates.len(), 0, "the gated task is not listed");
    assert!(provider.set_autopilot_paused(&root, false).unwrap());
}

fn session_count(server: &Server) -> usize {
    let (code, list) = http(server, "GET", "/api/sessions", None);
    assert_eq!(code, 200, "{list}");
    list["sessions"].as_array().unwrap().len()
}

fn worker_argv(session: &Value) -> Vec<String> {
    let command: Vec<String> = session["command"]
        .as_array()
        .unwrap_or_else(|| panic!("no command in {session}"))
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect();
    let at = command.iter().position(|a| a == "fw-worker").unwrap();
    command[at + 1..].to_vec()
}

fn account_hub(dir: &Path, state: Option<&Path>) -> (Server, PathBuf, String) {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    write_script(&dir.join("bin/claude"), FAKE_CLAUDE);
    let root = dir.join("repo");
    adopted_repo(&root, &flywheel_home(dir));
    let server = start_in(dir, state);
    let (code, added) = http(
        &server,
        "POST",
        "/api/claude-accounts",
        Some(json!({ "name": "work", "token": ACCOUNT_TOKEN })),
    );
    assert_eq!(code, 201, "{added}");
    let (code, workspace) = http(
        &server,
        "POST",
        "/api/workspaces",
        Some(json!({ "name": "acct", "folders": [{"path": root}] })),
    );
    assert_eq!(code, 201, "{workspace}");
    let id = workspace["id"].as_str().unwrap().to_owned();
    wait_until("the monitor to watch the folder", WAIT, || {
        let (_, list) = http(&server, "GET", "/api/flywheel", None);
        (list["folders"][0]["folder"] == json!(root)).then_some(())
    });
    (server, root, id)
}

const ACCOUNT_TOKEN: &str = "sk-ant-oat01-hub-worker-account-secret";

#[test]
fn hub_worker_account_starts_fw_worker_under_the_named_account() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let (server, root, workspace_id) = account_hub(&dir, None);
    let start = |body: Value| http(&server, "POST", "/api/flywheel/worker", Some(body));

    let before = session_count(&server);
    for bad in ["nope", "Not A Name", "--once"] {
        let (code, refused) = start(json!({
            "folder": root, "workspace_id": workspace_id, "account": bad,
        }));
        assert_eq!(code, 400, "{bad:?}: {refused}");
        assert!(refused["error"].is_string(), "{refused}");
        assert_eq!(session_count(&server), before, "{bad:?} created a session");
    }

    let (code, worker) = start(json!({
        "folder": root, "workspace_id": workspace_id, "account": "work", "tasks": ["t-1"],
    }));
    assert_eq!(code, 201, "{worker}");
    assert_eq!(session_count(&server), before + 1);
    let argv = worker_argv(&worker);
    assert_eq!(
        argv[1..],
        ["worker", "--task=t-1", "--account", "work"],
        "{argv:?}"
    );
    assert!(!worker.to_string().contains(ACCOUNT_TOKEN), "{worker}");
    let (_, sessions) = http(&server, "GET", "/api/sessions", None);
    assert!(!sessions.to_string().contains(ACCOUNT_TOKEN));
    let (_, panel) = http(
        &server,
        "GET",
        &format!("/api/flywheel/panel?folder={}", query(&root)),
        None,
    );
    assert!(!panel.to_string().contains(ACCOUNT_TOKEN));

    for body in [
        json!({ "folder": root, "workspace_id": workspace_id, "another": true }),
        json!({ "folder": root, "workspace_id": workspace_id, "another": true, "account": " " }),
    ] {
        let (code, plain) = start(body);
        assert_eq!(code, 201, "{plain}");
        assert_eq!(worker_argv(&plain)[1..], ["worker"]);
    }
}

#[test]
fn a_hub_worker_starts_on_a_codex_login_and_never_on_another_agents_account() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    write_script(
        &dir.join("bin/codex"),
        "#!/bin/sh\n[ \"$1 $2\" = 'login status' ] && [ -e \"$CODEX_HOME/signed-in\" ]\n",
    );
    let (server, root, workspace_id) = account_hub(&dir, None);
    let (code, added) = http(
        &server,
        "POST",
        "/api/accounts/codex",
        Some(json!({ "name": "team" })),
    );
    assert_eq!(code, 201, "{added}");
    let start = |agent: &str, account: &str| {
        let body = json!({
            "folder": root, "workspace_id": workspace_id, "agent": agent, "account": account,
        });
        http(&server, "POST", "/api/flywheel/worker", Some(body))
    };
    for (agent, account, why) in [
        ("codex", "team", "not signed in"),
        ("codex", "work", "no Codex login"),
        ("claude", "team", "no Claude account"),
    ] {
        let (code, refused) = start(agent, account);
        assert_eq!(code, 400, "{refused}");
        assert!(
            refused["error"].as_str().unwrap().contains(why),
            "{refused}"
        );
    }
    let home = flywheel_home(&dir).join("hub/codex-accounts/team");
    std::fs::write(home.join("signed-in"), "").unwrap();
    let (code, worker) = start("codex", "team");
    assert_eq!(code, 201, "{worker}");
    assert_eq!(
        worker_argv(&worker)[1..],
        ["worker", "--agent", "codex", "--account", "team"]
    );
}

#[test]
fn hub_worker_account_refused_off_the_default_state_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (server, root, workspace_id) = account_hub(&dir, Some(&state));
    let before = session_count(&server);
    let (code, refused) = http(
        &server,
        "POST",
        "/api/flywheel/worker",
        Some(json!({ "folder": root, "workspace_id": workspace_id, "account": "work" })),
    );
    assert_eq!(code, 400, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("FLYWHEEL_HOME/hub"),
        "{refused}"
    );
    assert_eq!(session_count(&server), before);
    let (code, worker) = http(
        &server,
        "POST",
        "/api/flywheel/worker",
        Some(json!({ "folder": root, "workspace_id": workspace_id })),
    );
    assert_eq!(code, 201, "{worker}");
    assert_eq!(worker_argv(&worker)[1..], ["worker"]);
}

const FAKE_CODEX: &str = r#"#!/bin/sh
case "$1 $2" in
'login status') [ -e "$CODEX_HOME/signed-in" ]; exit $? ;;
'--version '*) echo 'codex-cli 0.160.0'; exit 0 ;;
esac
emit() { printf '%s\n' "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([^,]*\),.*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
  initialized) ;;
  initialize) emit '{"id":'"$id"',"result":{}}' ;;
  config/read) emit '{"id":'"$id"',"result":{"config":{}}}' ;;
  thread/start) emit '{"id":'"$id"',"result":{"thread":{"id":"thr"},"model":"gpt-fake"}}' ;;
  turn/start) emit '{"id":'"$id"',"result":{"turn":{"id":"t1"}}}'; break ;;
  *) emit '{"id":'"$id"',"error":{"code":-32600,"message":"unexpected"}}' ;;
  esac
done
case "$line" in
*"discovery agent for the repository"*)
  did=discovery
  text='```json\n{\"verdicts\": [{\"tier\": 6, \"relevant\": true, \"reason\": \"the parser has no tests\", \"findings\": [{\"id\": \"parser-tests\", \"title\": \"Cover the parser\", \"detail\": \"no tests\", \"evidence\": [\"src/parser.sh:1\"], \"urgency\": 4, \"importance\": 6, \"blocks\": 1, \"effort\": 2, \"ready\": true}]}, {\"tier\": 4, \"relevant\": true, \"reason\": \"a README was promised\", \"findings\": [{\"id\": \"readme\", \"title\": \"Write the promised README\", \"urgency\": 5, \"importance\": 5, \"effort\": 1}]}]}\n```'
  ;;
*"headless authoring agent"*"Cover the parser"*)
  did=authoring
  : > "$FAKE_STATE/authored"
  text='```json\n{\"tasks\": [{\"task\": {\"id\": \"cover-parser\", \"goal\": \"Cover the parser with tests.\", \"graders\": [{\"type\": \"command\", \"name\": \"check\", \"run\": \"sh check.sh\"}], \"tags\": [], \"context\": {}}, \"authoritative_grader\": \"sh check.sh\", \"grader_source\": \"repo_command\", \"grader_target\": \"check.sh\", \"creates_files\": [\"tests/parser_test.sh\"], \"assumptions\": []}], \"dropped\": \"\"}\n```'
  ;;
*"headless authoring agent"*)
  did=authoring
  text='```json\n{\"tasks\": [], \"dropped\": \"no committed check can grade a README\"}\n```'
  ;;
*)
  did=worker
  mkdir -p tests && echo ok > tests/parser_test.sh
  git add -A >/dev/null 2>&1 && git commit -qm "test: cover the parser" >/dev/null 2>&1
  text='<!-- LOOP_STATUS -->\n{\"intent\":\"verify\",\"reason\":\"done\"}\n<!-- /LOOP_STATUS -->'
  ;;
esac
echo "$did|$CODEX_HOME|${OPENAI_API_KEY-unset}" >> "$FAKE_STATE/codex.log"
at='"threadId":"thr","turnId":"t1"'
emit '{"method":"turn/started","params":{'"$at"',"turn":{"id":"t1","status":"inProgress"}}}'
emit '{"method":"item/completed","params":{'"$at"',"item":{"type":"agentMessage","id":"m1","text":"'"$text"'"}}}'
emit '{"method":"turn/completed","params":{'"$at"',"turn":{"id":"t1","status":"completed","error":null}}}'
"#;

#[test]
fn a_full_autopilot_run_authors_and_works_on_the_chosen_codex_login() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    write_script(&dir.join("bin/claude"), FAKE_CLAUDE);
    write_script(&dir.join("bin/codex"), FAKE_CODEX);
    let root = dir.join("repo");
    adopted_repo(&root, &flywheel_home(&dir));
    let state = flywheel_home(&dir).join("hub");
    let shared = dir.join("codex-home");
    std::fs::create_dir_all(&shared).unwrap();
    flywheel_hub::accounts::codex::add(&state, "work", Some(&shared)).unwrap();
    let login = flywheel_hub::accounts::codex::home(&state, "work");
    std::fs::write(login.join("signed-in"), "").unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_fw"))
            .args(args)
            .args(["--agent", "codex", "--account", "work"])
            .current_dir(&root)
            .env("PATH", path_with_bin(&dir))
            .env("HOME", dir.join("home"))
            .env("FLYWHEEL_HOME", flywheel_home(&dir))
            .env("FAKE_STATE", &dir)
            .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
            .env("CODEX_HOME", &shared)
            .env("OPENAI_API_KEY", "decoy")
            .env_remove("FLYWHEEL_PG_DSN")
            .env_remove("DATABASE_URL")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(0), "{args:?}: {said}");
        said
    };
    let log = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();

    let authored = run(&["autopilot", "--once"]);
    let on_login = |did: &str| format!("{did}|{}|unset", login.display());
    let calls = log("codex.log");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            on_login("discovery"),
            on_login("authoring"),
            on_login("authoring")
        ],
        "{authored}"
    );
    assert_eq!(log("claude.log"), "", "nothing falls back to Claude");

    let worked = run(&["worker", "--once"]);
    let calls = log("codex.log");
    assert!(
        calls.lines().skip(3).all(|call| call == on_login("worker")) && calls.lines().count() > 3,
        "{calls}\n{worked}"
    );
    assert!(
        root.join("tests/parser_test.sh").exists(),
        "landed: {worked}"
    );
}
