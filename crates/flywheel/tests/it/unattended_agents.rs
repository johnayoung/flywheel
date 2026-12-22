#![cfg(target_os = "linux")]

use crate::script;
use crate::support::{
    confine, descendants_of, git, project_id_of, project_repo, signal, wait_for, wait_until_or,
};
use flywheel_core::lifecycle::{Lifecycle, Status, StopReason};
use flywheel_core::store::{LifecycleFilter, LifecycleStore};
use flywheel_core::store_sqlite::SqliteStore;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const WITHIN: Duration = Duration::from_secs(60);

const COMMON: &str = r#"
CONTROL="$HOME/control"
emit() { printf '%s\n' "$1"; }
ok() { emit '{"jsonrpc":"2.0","id":'"$ID"',"result":'"$1"'}'; }
next() {
  IFS= read -r LINE || exit 0
  printf '%s\n' "$LINE" >> "$CONTROL/received.jsonl"
  ID=$(printf '%s' "$LINE" | sed -n 's/.*"id":\([0-9]*\)[,}].*/\1/p')
  METHOD=$(printf '%s' "$LINE" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
}
reset_at() {
  [ -f "$CONTROL/reset" ] || echo $(($(date +%s) + 4)) > "$CONTROL/reset"
  cat "$CONTROL/reset"
}
WANTED=$(cat "$CONTROL/scenario")
[ -f "$CONTROL/stopped" ] && WANTED=work
stop_once() { : > "$CONTROL/stopped"; }
work() {
  echo done > done.txt
  git add done.txt && git commit -qm "feat: add done"
}
SAY='<!-- LOOP_STATUS -->\n{\"intent\": \"verify\", \"reason\": \"done\"}\n<!-- /LOOP_STATUS -->'
"#;

const CODEX: &str = r#"
[ "$1" = --version ] && { echo 'codex-cli 0.999.0'; exit 0; }
limits() {
  if [ -f "$CONTROL/stopped" ] && [ "$(cat "$CONTROL/scenario")" = limit ] && [ "$(date +%s)" -lt "$(reset_at)" ]; then
    ok '{"rateLimits":{"limitId":"codex","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":'"$(reset_at)"'},"secondary":null}}'
  else
    ok '{"rateLimits":{"limitId":"codex","primary":{"usedPercent":40,"windowDurationMins":300,"resetsAt":1},"secondary":null}}'
  fi
}
ended() { emit '{"method":"turn/completed","params":{"threadId":"talk-1","turn":{"id":"tu-1","status":"'"$1"'","error":'"$2"'}}}'; }
while :; do
  next
  case "$METHOD" in
  initialize) ok '{}' ;;
  account/rateLimits/read) limits ;;
  thread/start | thread/resume) ok '{"thread":{"id":"talk-1"},"model":"gpt-fake"}' ;;
  turn/start)
    ok '{"turn":{"id":"tu-1"}}'
    case "$WANTED" in
    limit | limit_unknown)
      stop_once
      ended failed '{"message":"You have hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}' ;;
    hang) stop_once; exec sleep 300 ;;
    work)
      work
      emit '{"method":"item/completed","params":{"threadId":"talk-1","turnId":"tu-1","item":{"type":"agentMessage","id":"m-1","text":"'"$SAY"'"}}}'
      ended completed null ;;
    esac ;;
  esac
done
"#;

const AGY: &str = r#"
[ "$1" = --version ] && { echo '9.9.9'; exit 0; }
if [ "$1" = usage ]; then
  [ "$(cat "$CONTROL/scenario")" = limit ] || exit 1
  emit '{"command":{"data":{"groups":[{"buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0,"reset_time":"'"$(date -u -d "@$(reset_at)" +%Y-%m-%dT%H:%M:%SZ)"'"}]}]}}}'
  exit 0
fi
OPENED='{"sessionId":"talk-1","models":{"availableModels":[{"modelId":"gemini-fake","name":"M"}],"currentModelId":"gemini-fake"}}'
say() { emit '{"method":"session/update","params":{"sessionId":"talk-1","update":{"sessionUpdate":"agent_message_chunk","messageId":"step-1","content":{"type":"text","text":"'"$1"'"}}}}'; }
while :; do
  next
  case "$METHOD" in
  initialize) ok '{"protocolVersion":1,"agentCapabilities":{"_meta":{"antigravity":{"systemPrompt":{"append":true}}},"sessionCapabilities":{"resume":{}}}}' ;;
  session/new | session/resume) ok "$OPENED" ;;
  session/prompt)
    case "$WANTED" in
    limit | limit_unknown) stop_once; say '\n\u26a0 Model quota reached (RESOURCE_EXHAUSTED)\n' ;;
    hang) stop_once; exec sleep 300 ;;
    work) work; say "$SAY" ;;
    esac
    ok '{"stopReason":"end_turn"}' ;;
  *) ok '{}' ;;
  esac
done
"#;

#[derive(Clone, Copy)]
struct Agent {
    id: &'static str,
    program: &'static str,
    body: &'static str,
    open: &'static str,
    resume: &'static str,
}

const AGENTS: [Agent; 2] = [
    Agent {
        id: "codex",
        program: "codex",
        body: CODEX,
        open: "thread/start",
        resume: "thread/resume",
    },
    Agent {
        id: "gemini",
        program: "agy",
        body: AGY,
        open: "session/new",
        resume: "session/resume",
    },
];

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
    project: PathBuf,
    agent: Agent,
    workers: Vec<Child>,
}

impl Env {
    fn new(agent: Agent, scenario: &str) -> std::io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        for sub in ["bin", "control"] {
            std::fs::create_dir_all(home.join(sub))?;
        }
        std::fs::write(home.join("control/scenario"), scenario)?;
        std::fs::write(
            home.join(".gitconfig"),
            "[user]\nname = unattended\nemail = unattended@example.invalid\n",
        )?;
        script::write_script(
            &home.join("bin").join(agent.program),
            &format!("#!/bin/sh\n{COMMON}\n{}", agent.body),
        );
        let repo = home.join("repo");
        let project = project_repo(&repo, &home, &home.join("flywheel-home"));
        let phase = project.join("tasks/active/01-unattended");
        std::fs::create_dir_all(&phase)?;
        std::fs::write(
            phase.join("work.json"),
            r#"{"id": "work", "goal": "Add done.txt.", "graders": [{"type": "command", "name": "unit", "run": "test -f done.txt"}]}"#,
        )?;
        Ok(Self {
            _dir: dir,
            home,
            repo,
            project,
            agent,
            workers: Vec::new(),
        })
    }

    fn start(&mut self) -> std::io::Result<u32> {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.home.join("worker.log"))?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .args(["worker", "--agent", self.agent.id, "--effort", "low"])
            .args(["--poll-interval", "1", "--heartbeat", "1"])
            .args(["--lease-seconds", "3", "--reconcile-seconds", "1"])
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        confine(
            &mut command,
            &self.home,
            &self.home.join("flywheel-home"),
            &[&self.home.join("bin")],
        );
        let worker = command.spawn()?;
        let id = worker.id();
        self.workers.push(worker);
        Ok(id)
    }

    fn stop(&mut self) {
        for mut worker in self.workers.drain(..) {
            let pids = descendants_of(worker.id());
            signal(worker.id(), libc::SIGKILL);
            for pid in pids {
                signal(pid, libc::SIGKILL);
            }
            drop(worker.wait());
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("worker.log")).unwrap_or_default()
    }

    fn run(&self) -> Option<Lifecycle> {
        let db = self.project.join("flywheel.sqlite");
        let store = SqliteStore::open_partition(db, &project_id_of(&self.project)).ok()?;
        let runs = store.list_lifecycles(&LifecycleFilter::default()).ok()?;
        assert!(runs.len() <= 1, "one run, continued: {runs:?}");
        runs.into_iter().next()
    }

    fn wait_status(&self, status: Status) -> Lifecycle {
        wait_until_or(
            &format!("{} to be {status:?}", self.agent.id),
            WITHIN,
            || self.run().filter(|run| run.status == status),
            || {
                format!(
                    "{:?}\n{}\n{}",
                    self.run(),
                    self.log(),
                    std::fs::read_to_string(self.home.join("control/received.jsonl"))
                        .unwrap_or_default()
                )
            },
        )
    }

    fn received(&self, method: &str) -> Vec<Value> {
        std::fs::read_to_string(self.home.join("control/received.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|message| message["method"] == method)
            .collect()
    }

    fn assert_continued_and_landed(&self) -> Lifecycle {
        let run = self.wait_status(Status::Done);
        assert_eq!(run.session_id, "talk-1");
        assert_eq!(run.attempts.len(), 2, "{run:?}");
        assert_eq!(run.attempts[1].stop_reason, Some(StopReason::Verified));
        let opened = self.received(self.agent.open);
        assert_eq!(opened.len(), 1, "{}", self.log());
        assert!(
            opened[0]["params"]
                .to_string()
                .contains("uncommitted changes are never landed"),
            "{opened:?}"
        );
        let resumed = self.received(self.agent.resume);
        assert_eq!(resumed.len(), 1, "{}", self.log());
        assert!(resumed[0]["params"].to_string().contains("talk-1"));
        wait_for("the work to land", WITHIN, || {
            git(&self.repo, &["ls-tree", "--name-only", "main"]).contains("done.txt")
        });
        run
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop();
    }
}

fn on_each_agent(check: fn(Agent) -> std::io::Result<()>) {
    std::thread::scope(|scope| {
        for agent in AGENTS {
            scope.spawn(move || {
                if let Err(failure) = check(agent) {
                    panic!("{}: {failure}", agent.id);
                }
            });
        }
    });
}

#[test]
fn a_usage_limit_parks_until_the_reset_and_continues_the_same_conversation() {
    on_each_agent(|agent| {
        let mut env = Env::new(agent, "limit")?;
        env.start()?;
        let run = env.assert_continued_and_landed();
        let reset: i64 = std::fs::read_to_string(env.home.join("control/reset"))?
            .trim()
            .parse()
            .map_err(std::io::Error::other)?;
        assert_eq!(
            run.attempts[0].stop_reason,
            Some(StopReason::ProviderRateLimited)
        );
        assert!(
            run.attempts[1].started_at.timestamp() >= reset,
            "{}: resumed before the reset",
            agent.id
        );
        assert!(env.log().contains("session limit reached"), "{}", env.log());
        Ok(())
    });
}

#[test]
fn a_limit_nobody_can_date_waits_a_bounded_time_and_says_so() {
    on_each_agent(|agent| {
        let mut env = Env::new(agent, "limit_unknown")?;
        env.start()?;
        let run = env.wait_status(Status::Interrupted);
        assert_eq!(
            run.attempts[0].stop_reason,
            Some(StopReason::ProviderRateLimited)
        );
        assert!(
            run.attempts[0].error.contains("gave no reset time"),
            "{run:?}"
        );
        wait_for("the pause to be reported", WITHIN, || {
            env.log().contains("pausing pool-wide claiming until")
        });
        assert!(env.received(agent.resume).is_empty());
        Ok(())
    });
}

#[test]
fn a_killed_worker_continues_the_same_conversation_when_restarted() {
    on_each_agent(|agent| {
        let mut env = Env::new(agent, "hang")?;
        env.start()?;
        wait_for("the agent to be working", WITHIN, || {
            env.home.join("control/stopped").exists()
                && env.run().is_some_and(|run| run.session_id == "talk-1")
        });
        env.stop();
        env.start()?;
        env.assert_continued_and_landed();
        Ok(())
    });
}
