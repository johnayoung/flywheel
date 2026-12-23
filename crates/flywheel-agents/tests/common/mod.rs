#![allow(dead_code)]

use flywheel_agents::{AgentConfiguration, AuthenticationPolicy, PermissionPolicy, RunRequest};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub fn process_dead(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only probes for existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .and_then(|rest| rest.split_whitespace().next())
            .is_some_and(|state| matches!(state, "Z" | "X" | "x")),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(unix)]
pub async fn wait_dead(pid: i32, within: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + within;
    loop {
        if process_dead(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

pub async fn read_pid_file(path: &Path, within: std::time::Duration) -> i32 {
    let deadline = std::time::Instant::now() + within;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no pid written to {}",
            path.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

pub fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write fixture script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fixture");
    }
    path
}

pub const FAKE_CLAUDE: &str = r#"#!/bin/sh
IFS= read -r FIRST_LINE || true
emit() { printf '%s\n' "$1"; }
init() { emit '{"type":"system","subtype":"init","session_id":"sess-1","model":"claude-fake-1"}'; }
text() { emit '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$1"'"}],"stop_reason":"end_turn"}}'; }
result() { emit '{"type":"result","subtype":"'"$1"'","is_error":'"$2"',"result":"'"$3"'","num_turns":3,"total_cost_usd":0.0125}'; }
extract() { printf '%s' "$1" | sed -n 's/.*"'"$2"'":"\([^"]*\)".*/\1/p'; }
case "${FAKE_AGENT_SCENARIO:-happy}" in
happy)
  init
  emit '{"type":"assistant","message":{"content":[{"type":"text","text":"Hello, "}],"stop_reason":"end_turn","usage":{"input_tokens":11,"output_tokens":4,"cache_creation_input_tokens":1,"cache_read_input_tokens":2}}}'
  emit '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"echo hi"}}],"stop_reason":"tool_use"}}'
  emit '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"hi","is_error":false}]}}'
  text "world."
  emit '{"type":"result","subtype":"success","is_error":false,"result":"Hello, world.","num_turns":3,"total_cost_usd":0.0125,"usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":7,"cache_read_input_tokens":3}}'
  ;;
tool_error)
  init
  emit '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tool-err","name":"Bash","input":{"command":"false"}}],"stop_reason":"tool_use"}}'
  emit '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-err","content":"command failed","is_error":true}]}}'
  result success false "tool failed"
  ;;
malformed)
  init
  text "before garbage "
  emit 'this line is not json'
  emit '{not json'
  emit '[1,2,3]'
  emit '{"type":"mystery","x":1}'
  text "after garbage"
  result success false "survived"
  ;;
crash)
  init
  text "about to crash"
  echo "fake-agent: fatal explosion" >&2
  exit 3
  ;;
hang)
  init
  sleep 300
  ;;
grandchild)
  init
  (trap '' TERM; exec sleep 300) &
  echo $! > grandchild.pid
  text "spawned"
  sleep 300
  ;;
stderr)
  echo "FAKE-AGENT-STDERR-MARKER" >&2
  init
  text "quiet run"
  result success false "quiet run"
  ;;
cwd)
  init
  text "$(pwd)"
  result success false "cwd reported"
  ;;
env)
  init
  text "marker=${TEST_MARKER:-}; api_key=${ANTHROPIC_API_KEY-unset}"
  result success false "environment reported"
  ;;
usage_limit)
  init
  text "Claude AI usage limit reached|1751990400"
  result error_during_execution true "Claude AI usage limit reached|1751990400"
  ;;
no_result)
  init
  text "partial work"
  ;;
rate_limit)
  init
  emit '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1751990400,"rateLimitType":"five_hour"},"uuid":"u-1","session_id":"sess-1"}'
  text "throttled but fine"
  result success false "throttled but fine"
  ;;
interrupt)
  init
  text "working"
  IFS= read -r CONTROL || true
  REQ=$(extract "$CONTROL" request_id)
  SUB=$(extract "$CONTROL" subtype)
  emit '{"type":"control_response","response":{"subtype":"success","request_id":"'"$REQ"'","response":{"ok":true}}}'
  text "control:$SUB"
  result success false "acknowledged"
  ;;
control_error)
  init
  text "working"
  IFS= read -r CONTROL || true
  REQ=$(extract "$CONTROL" request_id)
  emit '{"type":"control_response","response":{"subtype":"error","request_id":"'"$REQ"'","error":"not now"}}'
  text "rejected"
  result success false "rejected"
  ;;
approval)
  init
  # The real CLI sends can_use_tool only under --permission-prompt-tool
  # stdio; otherwise it decides the prompt itself.
  case " $* " in
    *" --permission-prompt-tool stdio "*) ;;
    *) result success false "approval:not-routed"; exit 0 ;;
  esac
  emit '{"type":"control_request","request_id":"creq-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf build"},"tool_use_id":"tu-9"}}'
  IFS= read -r ANSWER || true
  BEHAVIOR=$(extract "$ANSWER" behavior)
  result success false "approval:$BEHAVIOR"
  ;;
inject)
  init
  text "ready"
  IFS= read -r SECOND || true
  text "$(extract "$SECOND" content)"
  result success false "injected"
  ;;
first_line)
  init
  text "$(extract "$FIRST_LINE" content)"
  result success false "echoed"
  ;;
control_echo)
  init
  text "working"
  IFS= read -r CONTROL || true
  REQ=$(extract "$CONTROL" request_id)
  emit '{"type":"control_response","response":{"subtype":"success","request_id":"'"$REQ"'","response":{}}}'
  text "$(extract "$CONTROL" subtype):$(extract "$CONTROL" mode)"
  result success false "echoed"
  ;;
control_silent)
  init
  text "working"
  IFS= read -r CONTROL || true
  sleep 300
  ;;
control_exit)
  init
  text "working"
  IFS= read -r CONTROL || true
  exit 0
  ;;
approval_echo)
  init
  emit '{"type":"control_request","request_id":"creq-2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf build"},"tool_use_id":"tu-9"}}'
  IFS= read -r ANSWER || true
  case "$ANSWER" in *'"interrupt":true'*) INT=interrupt ;; *) INT=no-interrupt ;; esac
  result success false "approval:$(extract "$ANSWER" behavior):$INT:$(extract "$ANSWER" command)"
  ;;
approval_after_result)
  init
  result success false "done"
  sleep 0.5
  emit '{"type":"control_request","request_id":"creq-4","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{},"tool_use_id":"tu-1"}}'
  ;;
unsupported_control)
  init
  emit '{"type":"control_request","request_id":"creq-3","request":{"subtype":"hook_callback","callback_id":"cb-1"}}'
  IFS= read -r ANSWER || true
  result success false "control:$(extract "$ANSWER" subtype):$(extract "$ANSWER" request_id)"
  ;;
wait_stdin_eof)
  init
  text "done"
  result success false "done"
  cat >/dev/null
  ;;
linger)
  init
  text "done"
  result success false "done"
  exec >/dev/null 2>&1
  sleep 300
  ;;
*)
  echo "fake_agent: unknown scenario ${FAKE_AGENT_SCENARIO}" >&2
  exit 64
  ;;
esac
"#;

pub const FAKE_CODEX: &str = r#"#!/bin/sh
case " $* " in
*" app-server "*) . "$(dirname "$0")/fake_codex_app_server.sh"; exit ;;
esac
cat >/dev/null
emit() { printf '%s\n' "$1"; }
thread() { emit '{"type":"thread.started","thread_id":"codex-1"}'; }
msg() { emit '{"type":"item.completed","item":{"type":"agent_message","id":"'"$1"'","text":"'"$2"'"}}'; }
USAGE='"usage":{"input_tokens":11,"cached_input_tokens":4,"output_tokens":3}'
case "${FAKE_CODEX_SCENARIO:-happy}" in
happy)
  thread
  emit '{"type":"turn.started"}'
  msg msg-1 "Hello from codex. "
  emit '{"type":"item.started","item":{"type":"command_execution","id":"cmd-1","command":"echo hi"}}'
  emit '{"type":"item.completed","item":{"type":"command_execution","id":"cmd-1","command":"echo hi","aggregated_output":"hi\n","exit_code":0,"status":"completed"}}'
  emit '{"type":"item.completed","item":{"type":"file_change","id":"fc-1","status":"completed","changes":[{"path":"src/app.py","kind":"update"}]}}'
  emit '{"type":"item.completed","item":{"type":"todo_list","id":"todo-1","items":[{"text":"ship it","completed":true}]}}'
  msg msg-2 "All done."
  emit '{"type":"turn.completed",'"$USAGE"'}'
  ;;
tool_error)
  thread
  emit '{"type":"turn.started"}'
  emit '{"type":"item.started","item":{"type":"command_execution","id":"cmd-err","command":"false"}}'
  emit '{"type":"item.completed","item":{"type":"command_execution","id":"cmd-err","command":"false","aggregated_output":"boom","exit_code":2,"status":"failed"}}'
  emit '{"type":"turn.completed"}'
  ;;
turn_failed)
  thread
  emit '{"type":"turn.started"}'
  msg msg-1 "partial answer"
  emit '{"type":"turn.failed","error":{"message":"model stream disconnected"}}'
  ;;
malformed)
  thread
  msg msg-1 "before garbage "
  emit 'this line is not json'
  emit '{not json'
  emit '[1,2,3]'
  emit '{"type":"mystery","x":1}'
  emit '{"type":"item.completed","item":{"type":"quantum_flux","id":"q-1"}}'
  msg msg-2 "after garbage"
  emit '{"type":"turn.completed",'"$USAGE"'}'
  ;;
crash)
  thread
  echo "fake-codex: fatal explosion" >&2
  exit 3
  ;;
quiet_exit)
  thread
  msg msg-1 "half an answer"
  ;;
grandchild)
  thread
  (trap '' TERM; exec sleep 300) &
  echo $! > grandchild.pid
  sleep 300
  ;;
usage_limit)
  thread
  emit '{"type":"turn.failed","error":{"message":"You'"'"'ve hit your usage limit. Upgrade to Pro or try again in 2 hours 5 minutes."}}'
  ;;
argv)
  thread
  printf '%s\n' "$@" > argv.txt
  msg msg-1 "ran"
  emit '{"type":"turn.completed",'"$USAGE"'}'
  ;;
envelope)
  thread
  emit '{"type":"item.completed","item":{"type":"agent_message","id":"msg-1","text":"Work is committed and ready for grading.\n<!-- LOOP_STATUS -->\n{\"intent\": \"verify\", \"reason\": \"implementation complete\"}\n<!-- /LOOP_STATUS -->"}}'
  emit '{"type":"turn.completed",'"$USAGE"'}'
  ;;
cwd)
  thread
  msg msg-1 "$(pwd)"
  emit '{"type":"turn.completed"}'
  ;;
env)
  thread
  msg msg-1 "marker=${TEST_MARKER:-}; api_key=${OPENAI_API_KEY-unset}"
  emit '{"type":"turn.completed"}'
  ;;
*)
  echo "fake_codex: unknown scenario ${FAKE_CODEX_SCENARIO}" >&2
  exit 64
  ;;
esac
"#;

pub const FAKE_CODEX_APP_SERVER: &str = r#"
SCENARIO="${FAKE_CODEX_SCENARIO:-happy}"
THREAD=codex-1
TURN=turn-1
emit() { printf '%s\n' "$1"; }
next() {
  IFS= read -r LINE || exit 0
  printf '%s\n' "$LINE" >> received.jsonl
  ID=$(printf '%s' "$LINE" | sed -n 's/^{"id":\([^,]*\),.*/\1/p')
  METHOD=$(printf '%s' "$LINE" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
}
field() { printf '%s' "$LINE" | sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p'; }
ok() { emit '{"id":'"$ID"',"result":'"$1"'}'; }
refuse() { emit '{"id":'"$ID"',"error":{"code":-32600,"message":"'"$1"'"}}'; }
note() { emit '{"method":"'"$1"'","params":{"threadId":"'"$THREAD"'","turnId":"'"$TURN"'",'"$2"'}}'; }
item() { note "item/$1" '"item":'"$2"; }
msg() { item completed '{"type":"agentMessage","id":"'"$1"'","text":"'"$2"'"}'; }
counts() { echo '{"totalTokens":'"$(($1 + $3))"',"inputTokens":'"$1"',"cachedInputTokens":'"$2"',"outputTokens":'"$3"',"reasoningOutputTokens":0}'; }
usage() { note thread/tokenUsage/updated '"tokenUsage":{"total":'"$1"',"last":'"$2"',"modelContextWindow":1000}'; }
one_response() { usage "$(counts 11 4 3)" "$(counts 11 4 3)"; }
ended() { note turn/completed '"turn":{"id":"'"$TURN"'","status":"'"$1"'","error":'"${2:-null}"'}'; }
by_id() { echo '{"rateLimits":'"$1"',"rateLimitsByLimitId":{"codex":'"$1"',"codex_spark":'"$2"'}}'; }
window() { echo '{"limitId":"'"$1"'","limitName":'"$2"',"primary":{"usedPercent":'"$3"',"windowDurationMins":300,"resetsAt":'"$4"'},"secondary":null,"rateLimitReachedType":null}'; }
limits() { echo '{"rateLimits":{"limitId":"codex","primary":{"usedPercent":'"$1"',"windowDurationMins":300,"resetsAt":1751990400},"secondary":{"usedPercent":10,"windowDurationMins":10080,"resetsAt":1752990400},"rateLimitReachedType":null}}'; }

if [ "$SCENARIO" = models ]; then
  next; ok '{}'
  next
  next; ok '{"data":[{"id":"m-a","model":"m-a","displayName":"Model A","hidden":false,"supportedReasoningEfforts":[{"reasoningEffort":"low","description":""},{"reasoningEffort":"high","description":""}]},{"id":"m-h","model":"m-h","displayName":"Hidden","hidden":true,"supportedReasoningEfforts":[]}],"nextCursor":"p2"}'
  next; ok '{"data":[{"id":"m-b","model":"m-b","displayName":"Model B","hidden":false,"supportedReasoningEfforts":[]}],"nextCursor":null}'
  next
fi

while :; do
  next
  case "$METHOD" in
  initialize)
    [ "$SCENARIO" = bad_start ] && { refuse "no such client"; exit 0; }
    [ "$SCENARIO" = no_result ] && { emit '{"id":'"$ID"'}'; continue; }
    [ "$SCENARIO" = silent ] && continue
    ok '{}'
    ;;
  initialized) ;;
  account/rateLimits/read)
    case "$SCENARIO" in
    rate_limits) ok "$(limits 34)" ;;
    other_limit) ok "$(by_id "$(window codex null 40 1751990400)" "$(window codex_spark '"GPT Spark"' 100 1999990400)")" ;;
    own_limit) ok "$(by_id "$(window codex null 100 1999990400)" "$(window codex_spark '"GPT Fake"' 100 1751990400)")" ;;
    *) refuse "no login" ;;
    esac
    ;;
  config/read) ok '{"config":{"mcp_servers":{"stray":{"command":"x"},"wanted":{"command":"y"}}}}' ;;
  thread/start | thread/resume | thread/fork)
    [ "$SCENARIO" = unknown_thread ] && { refuse "no rollout found for thread id gone"; continue; }
    [ "$METHOD" = thread/fork ] && THREAD=codex-fork
    ok '{"thread":{"id":"'"$THREAD"'"},"model":"gpt-fake"}'
    if [ "$METHOD" != thread/start ]; then
      TURN=turn-0
      usage "$(counts 500 100 50)" "$(counts 50 10 5)"
      TURN=turn-1
    fi
    ;;
  turn/start) ok '{"turn":{"id":"'"$TURN"'"}}'; break ;;
  *) refuse "unexpected $METHOD" ;;
  esac
done
note turn/started '"turn":{"id":"'"$TURN"'","status":"inProgress"}'

case "$SCENARIO" in
happy)
  item completed '{"type":"userMessage","id":"u-1","content":[{"type":"text","text":"go"}]}'
  msg msg-1 "Hello from codex. "
  item started '{"type":"commandExecution","id":"cmd-1","command":"echo hi","status":"inProgress"}'
  item completed '{"type":"commandExecution","id":"cmd-1","command":"echo hi","aggregatedOutput":"hi\n","exitCode":0,"status":"completed"}'
  item completed '{"type":"fileChange","id":"fc-1","status":"completed","changes":[{"path":"src/app.py","kind":{"type":"update","move_path":null},"diff":""}]}'
  note turn/plan/updated '"plan":[{"step":"ship it","status":"completed"}]'
  msg msg-2 "All done."
  one_response
  ended completed
  ;;
resumed)
  msg msg-1 "resumed"
  usage "$(counts 511 104 53)" "$(counts 11 4 3)"
  ended completed
  ;;
rate_limits | argv)
  emit '{"method":"account/rateLimits/updated","params":'"$(limits 35)"'}'
  msg msg-1 "ran"
  ended completed
  ;;
tool_error)
  item started '{"type":"commandExecution","id":"cmd-err","command":"false","status":"inProgress"}'
  item completed '{"type":"commandExecution","id":"cmd-err","command":"false","aggregatedOutput":"boom","exitCode":2,"status":"failed"}'
  ended completed
  ;;
turn_failed)
  msg msg-1 "partial answer"
  note error '"willRetry":true,"error":{"message":"reconnecting 1/5","codexErrorInfo":null}'
  note error '"willRetry":false,"error":{"message":"model stream disconnected","codexErrorInfo":"other"}'
  ended failed '{"message":"model stream disconnected","codexErrorInfo":"other"}'
  ;;
usage_limit)
  ended failed '{"message":"You'"'"'ve hit your usage limit. Upgrade to Pro or try again in 2 hours 5 minutes.","codexErrorInfo":"usageLimitExceeded"}'
  ;;
other_limit)
  ended failed '{"message":"You have hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}'
  next
  ok "$(by_id "$(window codex null 40 1751990400)" "$(window codex_spark '"GPT Spark"' 100 1999990400)")"
  ;;
own_limit)
  ended failed '{"message":"You have hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}'
  ;;
limit_reread | limit_undated)
  ended failed '{"message":"You have hit your usage limit.","codexErrorInfo":"usageLimitExceeded"}'
  next
  [ "$METHOD" = account/rateLimits/read ] || exit 9
  note thread/name/updated '"name":"arrived first"'
  if [ "$SCENARIO" = limit_reread ]; then ok "$(limits 100)"; else refuse "no login"; fi
  ;;
unauthorized)
  ended failed '{"message":"unexpected status 401 Unauthorized","codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":401}}}'
  ;;
malformed)
  msg msg-1 "before garbage "
  emit 'this line is not json'
  emit '{not json'
  emit '[1,2,3]'
  emit '{"id":99,"result":{}}'
  emit '{"method":"mystery","params":{"x":1}}'
  item completed '{"type":"quantumFlux","id":"q-1"}'
  msg msg-2 "after garbage"
  ended completed
  ;;
crash)
  echo "fake-codex: fatal explosion" >&2
  exit 3
  ;;
quiet_exit) msg msg-1 "half an answer"; exit 0 ;;
truncated_end)
  emit '{"method":"turn/completed","params":{"threadId":"child-1","turn":{"id":"child-turn","sta'
  msg msg-1 "half an answer"
  emit '{"method":"turn/completed","params":{"threadId":"codex-1","turn":{"id":"turn-1","sta'
  ;;
late_failure)
  note error '"willRetry":true,"error":{"message":"reconnecting 1/5","codexErrorInfo":null}'
  ended failed '{"message":"the model is overloaded","codexErrorInfo":"serverOverloaded"}'
  ;;
grandchild)
  (trap '' TERM; exec sleep 300) &
  echo $! > grandchild.pid
  sleep 300
  ;;
envelope)
  msg msg-1 'Work is committed and ready for grading.\n<!-- LOOP_STATUS -->\n{\"intent\": \"verify\", \"reason\": \"implementation complete\"}\n<!-- /LOOP_STATUS -->'
  one_response
  ended completed
  ;;
cwd) msg msg-1 "$(pwd)"; ended completed ;;
env) msg msg-1 "marker=${TEST_MARKER:-}; api_key=${OPENAI_API_KEY-unset}"; ended completed ;;
interrupt)
  one_response
  msg msg-1 "working"
  next; ok '{}'
  ended interrupted
  ;;
control)
  one_response
  msg msg-1 "working"
  next
  case "$METHOD" in
  turn/steer) SAID="$(field text)"; ok '{"turnId":"'"$TURN"'"}' ;;
  turn/settings/update) SAID="$(field model)"; ok '{"status":"applied"}' ;;
  esac
  msg msg-2 " $METHOD:$SAID"
  ended completed
  ;;
model_change)
  one_response
  msg msg-1 "working"
  next; ok '{"status":"applied"}'
  usage "$(counts 22 8 6)" "$(counts 11 4 3)"
  ended completed
  ;;
steer_refused)
  msg msg-1 "working"
  next; refuse "no active turn to steer"
  ended completed
  ;;
approval)
  emit '{"id":0,"method":"item/commandExecution/requestApproval","params":{"threadId":"codex-1","turnId":"turn-1","itemId":"cmd-1","command":"git push","cwd":"/x","reason":"network"}}'
  next
  msg msg-1 "approval:$(field decision)"
  ended completed
  ;;
unsupported)
  emit '{"id":7,"method":"item/tool/call","params":{"threadId":"codex-1","turnId":"turn-1"}}'
  next
  case "$LINE" in *'"code":-32601'*) msg msg-1 "refused" ;; esac
  ended completed
  ;;
subagent)
  one_response
  THREAD=child-1; TURN=child-turn
  msg child-msg "child text"
  usage "$(counts 107 0 5)" "$(counts 7 0 5)"
  ended completed
  THREAD=codex-1; TURN=turn-1
  msg msg-1 "parent text"
  ended completed
  ;;
max_turns)
  N=0
  while [ $N -lt 2 ]; do
    N=$((N + 1))
    item started '{"type":"agentMessage","id":"m-'"$N"'","text":""}'
    msg "m-$N" "r$N "
    usage "$(counts $((N * 10)) 0 $N)" "$(counts 10 0 1)"
  done
  item started '{"type":"agentMessage","id":"m-3","text":""}'
  next
  [ "$METHOD" = turn/interrupt ] || exit 9
  ok '{}'
  ended interrupted
  ;;
plan)
  item started '{"type":"plan","id":"p-1","text":""}'
  item completed '{"type":"plan","id":"p-1","text":"1. do it"}'
  ended completed
  ;;
deltas)
  note item/agentMessage/delta '"itemId":"msg-1","delta":"par"'
  msg msg-1 "partial"
  ended completed
  ;;
linger) msg msg-1 "done"; ended completed; exec sleep 300 ;;
*)
  echo "fake_codex: unknown scenario $SCENARIO" >&2
  exit 64
  ;;
esac
while :; do next; done
"#;

pub const FAKE_AGY: &str = r#"#!/bin/sh
SCENARIO="${FAKE_AGY_SCENARIO:-happy}"
SESSION=agy-1
LEFT="${FAKE_AGY_LEFT:-0.9}"
emit() { printf '%s\n' "$1"; }
case "$1" in
models)
  [ "$SCENARIO" = signed_out ] && { echo "Authentication required" >&2; exit 1; }
  emit 'Fetching available models...'
  printf 'gemini-4-hydrogen-high\tGemini Hydrogen (High)\ngemini-4-hydrogen-low\tGemini Hydrogen (Low)\ngemini-pro-orchestrator\tOrchestrator (Carbon)\n'
  exit ;;
usage)
  echo usage >> usage.txt
  [ "$SCENARIO" = quota_unread ] && exit 1
  emit '{"command":{"data":{"groups":[{"buckets":[{"id":"gemini-weekly","name":"Weekly","window":"weekly","remaining_fraction":0.8,"reset_time":"2099-01-07T00:00:00Z"},{"id":"gemini-5h","name":"5-hour","window":"5h","remaining_fraction":'"$LEFT"',"reset_time":"2099-01-01T00:00:00Z"}]}]}}}'
  exit ;;
acp) printf '%s\n' "$@" > argv.txt ;;
*) echo "fake_agy: unknown verb $1" >&2; exit 64 ;;
esac

next() {
  IFS= read -r LINE || exit 0
  printf '%s\n' "$LINE" >> received.jsonl
  ID=$(printf '%s' "$LINE" | sed -n 's/^{"id":\([^,]*\),.*/\1/p')
  METHOD=$(printf '%s' "$LINE" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
}
field() { printf '%s' "$LINE" | sed -n 's/.*"'"$1"'":"\([^"]*\)".*/\1/p'; }
ok() { emit '{"jsonrpc":"2.0","result":'"$1"',"id":'"$ID"'}'; }
refuse() { emit '{"jsonrpc":"2.0","error":{"code":'"$1"',"message":"'"$2"'"},"id":'"$ID"'}'; }
update() { emit '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"'"$SESSION"'","update":{"sessionUpdate":'"$1"'}}}'; }
say() { update '"agent_message_chunk","content":{"type":"text","text":"'"$2"'"},"messageId":"step-'"$1"'"'; }
notice() { update '"agent_message_chunk","content":{"type":"text","text":"\n\u26a0 '"$1"'\n"},"messageId":"step-9"'; }
counts() { echo '{"inputTokens":'"$1"',"outputTokens":'"$2"',"cachedReadTokens":'"$3"',"cachedWriteTokens":0,"thoughtTokens":0,"totalTokens":'"$(($1 + $2 + $3))"'}'; }
used() { update '"usage_update","used":'"$(($1 + $2 + $3))"',"size":1000,"_meta":{"antigravity":{"turnUsage":'"$(counts "$1" "$2" "$3")"'}}'; }
run_command() { update '"'"$1"'","toolCallId":"'"$2"'","name":"run_command","title":"run_command","kind":"execute","args":{"CommandLine":"echo hi","toolSummary":"Say hi"},"rawInput":{"CommandLine":"echo hi","toolSummary":"Say hi"},'"$3"; }
ended() {
  WAS=$ID; ID=${PROMPT_ID}
  if [ -n "$2" ]; then ok '{"stopReason":"'"$1"'","usage":'"$2"'}'; else ok '{"stopReason":"'"$1"'"}'; fi
  ID=$WAS
}
done_with() { say 1 "$1"; used 7 3 4; ended end_turn "$(counts 7 3 4)"; }
ask() { emit '{"jsonrpc":"2.0","method":"session/request_permission","id":"perm-1","params":{"sessionId":"agy-1","toolCall":{"toolCallId":"cmd-1","name":"run_command","title":"run_command","kind":"execute","status":"pending","args":{"CommandLine":"git push"},"rawInput":{"CommandLine":"git push"}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}}'; }

MODE=default
[ "$SCENARIO" = plan_default ] && MODE=plan
MODELS='"models":{"availableModels":[{"modelId":"gemini-4-hydrogen-low","name":"Gemini Hydrogen (Low)"},{"modelId":"gemini-4-hydrogen-high","name":"Gemini Hydrogen (High)"}],"currentModelId":"gemini-4-hydrogen-high"},'
[ "$SCENARIO" = no_models ] && MODELS=
CAPS='"_meta":{"antigravity":{"systemPrompt":{"append":true},"turnUsage":true}},"mcpCapabilities":{"http":true},"sessionCapabilities":{"resume":{},"fork":{},"additionalDirectories":{}}'
[ "$SCENARIO" = old_agy ] && CAPS='"sessionCapabilities":{}'

while :; do
  next
  case "$METHOD" in
  initialize)
    [ "$SCENARIO" = no_result ] && { emit '{"jsonrpc":"2.0","id":'"$ID"'}'; continue; }
    [ "$SCENARIO" = silent ] && continue
    ok '{"protocolVersion":1,"agentCapabilities":{'"$CAPS"'}}' ;;
  session/new | session/resume | session/fork)
    [ "$SCENARIO" = signed_out ] && { refuse -32000 "Authentication required"; continue; }
    case "$SCENARIO" in unknown_session | unread_session | unread_but_there) refuse -32603 "Failed to read session gone; retry, or load it with session/load"; continue ;; esac
    [ "$METHOD" = session/fork ] && SESSION=agy-fork
    ok '{"sessionId":"'"$SESSION"'",'"$MODELS"'"modes":{"currentModeId":"'"$MODE"'"},"configOptions":[{"id":"model","currentValue":"gemini-4-hydrogen","options":[{"value":"gemini-4-hydrogen","name":"Gemini Hydrogen"}]},{"id":"thought_level","currentValue":"high","options":[]}]}'
    ;;
  session/load)
    case "$SCENARIO" in
    unknown_session) refuse -32002 "Session not found: gone" ;;
    unread_session) refuse -32603 "disk I/O error" ;;
    *) say 1 "an old answer"; ok '{}' ;;
    esac ;;
  session/set_model)
    case "$LINE" in *no-such-model*) refuse -32602 "Unknown model ID: no-such-model"; continue ;; esac
    ok '{}' ;;
  session/set_config_option | session/set_mode) ok '{}' ;;
  session/prompt) PROMPT_ID=$ID; break ;;
  *) refuse -32601 "unexpected $METHOD" ;;
  esac
done
update '"usage_update","used":0,"size":1000'

case "$SCENARIO" in
happy)
  update '"agent_thought_chunk","content":{"type":"text","text":"hm"},"messageId":"step-1"'
  say 1 "Hello from "; say 1 "gemini. "
  used 10 2 0
  run_command tool_call cmd-1 '"status":"in_progress"'
  run_command tool_call_update cmd-1 '"status":"completed","rawOutput":{"output":"hi\n","exit_code":0}'
  used 20 4 5
  update '"tool_call","toolCallId":"edit-1","name":"edit_file","title":"edit_file","kind":"edit","status":"in_progress","args":{"TargetFile":"src/app.py"}'
  update '"tool_call_update","toolCallId":"edit-1","name":"edit_file","title":"edit_file","kind":"edit","status":"completed","args":{"TargetFile":"src/app.py"},"rawOutput":{},"content":[{"type":"diff","path":"src/app.py","oldText":"a","newText":"b"}]'
  update '"tool_call","toolCallId":"mcp-1","name":"call_mcp_tool","title":"call_mcp_tool","kind":"other","status":"in_progress","args":{"ServerName":"srv","ToolName":"look","Arguments":{"q":1}}'
  update '"tool_call_update","toolCallId":"mcp-1","name":"call_mcp_tool","title":"call_mcp_tool","kind":"other","status":"completed","args":{"ServerName":"srv","ToolName":"look","Arguments":{"q":1}},"rawOutput":"found"'
  say 3 "All done."
  used 30 6 9
  ended end_turn "$(counts 30 6 9)"
  ;;
backgrounded)
  run_command tool_call cmd-1 '"status":"in_progress"'
  say 1 "Waiting for it."
  used 10 2 0
  run_command tool_call_update cmd-1 '"status":"completed","rawOutput":{"output":"hi","exit_code":0}'
  say 2 "All done."
  used 20 4 5
  ended end_turn "$(counts 20 4 5)"
  ;;
tool_error)
  run_command tool_call cmd-err '"status":"in_progress"'
  run_command tool_call_update cmd-err '"status":"completed","rawOutput":{"output":"boom","exit_code":2}'
  done_with "it failed"
  ;;
resumed | plan_default | no_models | argv) done_with "ran" ;;
cwd) done_with "$(pwd)" ;;
env) done_with "marker=${TEST_MARKER:-}; api_key=${GEMINI_API_KEY-unset}; update=${AGY_CLI_DISABLE_AUTO_UPDATE:-}" ;;
envelope) done_with 'Work is committed and ready for grading.\n<!-- LOOP_STATUS -->\n{\"intent\": \"verify\", \"reason\": \"implementation complete\"}\n<!-- /LOOP_STATUS -->' ;;
malformed)
  say 1 "before garbage "
  emit 'this line is not json'
  emit '{not json'
  emit '[1,2,3]'
  emit '{"jsonrpc":"2.0","id":99,"result":{}}'
  emit '{"jsonrpc":"2.0","method":"mystery","params":{"x":1}}'
  update '"quantum_flux","x":1'
  say 1 "after garbage"
  ended end_turn
  ;;
crash)
  say 1 "partial"
  echo "fake-agy: fatal explosion" >&2
  exit 3
  ;;
crash_limit)
  echo 'AGY_ERROR: {"short_error":"x","status":"RESOURCE_EXHAUSTED","error_code":429,"retryable":false}' >&2
  exit 3
  ;;
grandchild)
  (trap '' TERM; exec sleep 300) &
  echo $! > grandchild.pid
  sleep 300
  ;;
quiet_exit) say 1 "half an answer"; exit 0 ;;
prompt_no_result) say 1 "half an answer"; emit '{"jsonrpc":"2.0","id":'"$PROMPT_ID"'}' ;;
truncated_end)
  emit '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-1","upd'
  say 1 "half an answer"
  emit '{"jsonrpc":"2.0","result":{"stopReason":"end_tu'
  ;;
network) notice "There was a network issue connecting to the server, please try again."; ended end_turn ;;
retried) notice "Retrying."; done_with "recovered" ;;
warns_in_text) notice "Mind the gap."; used 7 3 4; ended end_turn "$(counts 7 3 4)" ;;
quota | quota_unread) notice "Model quota reached (RESOURCE_EXHAUSTED)"; ended end_turn ;;
unclear) notice "Something went wrong."; ended end_turn ;;
prompt_error) ID=$PROMPT_ID; refuse -32603 "rpc error: UNAVAILABLE" ;;
empty) used 7 3 4; ended end_turn "$(counts 7 3 4)" ;;
question)
  update '"agent_message_chunk","content":{"type":"text","text":"Which one?"}'
  update '"tool_call","toolCallId":"ask-1","name":"ask_question","title":"ask_question","kind":"other","status":"pending","args":{}'
  ended end_turn
  ;;
interrupt)
  say 1 "working"; used 7 3 4
  run_command tool_call cmd-1 '"status":"in_progress"'
  next
  [ "$METHOD" = session/cancel ] || exit 9
  run_command tool_call_update cmd-1 '"status":"failed"'
  ended cancelled "$(counts 7 3 4)"
  ;;
steer)
  say 1 "working"; used 7 3 4
  next
  [ "$METHOD" = session/prompt ] || exit 9
  ended end_turn "$(counts 7 3 4)"
  PROMPT_ID=$ID
  say 2 " steered:$(field text)"; used 10 1 0
  ended end_turn "$(counts 10 1 0)"
  ;;
approval)
  say 1 "Pushing. "; used 7 3 4
  ask; next
  case "$LINE" in
  *'"optionId":"allow"'*) say 2 "pushed"; ended end_turn ;;
  *)
    update '"tool_call_update","toolCallId":"cmd-1","name":"run_command","kind":"execute","status":"failed","args":{"CommandLine":"git push"}'
    ended end_turn "$(counts 7 3 4)" ;;
  esac
  ;;
denied_then_spoke)
  ask; next
  say 2 "carried on"; ended end_turn
  ;;
unsupported)
  emit '{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{}}'
  next
  case "$LINE" in *'"code":-32601'*) done_with "refused" ;; esac
  ;;
max_turns)
  for N in 1 2; do
    say $N "r$N "; used $((N * 10)) $N 0
    run_command tool_call "cmd-$N" '"status":"in_progress"'
    run_command tool_call_update "cmd-$N" '"status":"completed","rawOutput":{"output":"","exit_code":0}'
  done
  say 3 "r3"
  next
  [ "$METHOD" = session/cancel ] || exit 9
  ended cancelled "$(counts 20 2 0)"
  ;;
linger) done_with "done"; exec sleep 300 ;;
*) echo "fake_agy: unknown scenario $SCENARIO" >&2; exit 64 ;;
esac
while :; do next; done
"#;

pub fn fake_claude(dir: &Path) -> PathBuf {
    write_script(dir, "fake_claude.sh", FAKE_CLAUDE)
}

pub fn fake_codex(dir: &Path) -> PathBuf {
    write_script(dir, "fake_codex_app_server.sh", FAKE_CODEX_APP_SERVER);
    write_script(dir, "fake_codex.sh", FAKE_CODEX)
}

pub fn fake_agy(dir: &Path) -> PathBuf {
    write_script(dir, "fake_agy.sh", FAKE_AGY)
}

pub struct ScenarioBuilder {
    pub agent_id: String,
    pub script: PathBuf,
    pub scenario_var: String,
    pub scenario: String,
    pub working_directory: PathBuf,
    pub environment: BTreeMap<String, String>,
    pub timeout_seconds: Option<f64>,
    pub authentication_policy: AuthenticationPolicy,
    pub permission_policy: PermissionPolicy,
    pub adapter_options: BTreeMap<String, Value>,
    pub max_turns: Option<u32>,
}

impl ScenarioBuilder {
    pub fn claude(script: PathBuf, scenario: &str, working_directory: PathBuf) -> Self {
        Self::new(
            "claude-code",
            script,
            "FAKE_AGENT_SCENARIO",
            scenario,
            working_directory,
        )
    }

    pub fn codex(script: PathBuf, scenario: &str, working_directory: PathBuf) -> Self {
        Self::new(
            "codex",
            script,
            "FAKE_CODEX_SCENARIO",
            scenario,
            working_directory,
        )
    }

    pub fn gemini(script: PathBuf, scenario: &str, working_directory: PathBuf) -> Self {
        Self::new(
            "gemini",
            script,
            "FAKE_AGY_SCENARIO",
            scenario,
            working_directory,
        )
    }

    fn new(
        agent_id: &str,
        script: PathBuf,
        scenario_var: &str,
        scenario: &str,
        working_directory: PathBuf,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            script,
            scenario_var: scenario_var.into(),
            scenario: scenario.into(),
            working_directory,
            environment: BTreeMap::new(),
            timeout_seconds: None,
            authentication_policy: AuthenticationPolicy::AccountPreferred,
            permission_policy: PermissionPolicy::Auto,
            adapter_options: BTreeMap::new(),
            max_turns: None,
        }
    }

    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.environment.insert(key.into(), value.into());
        self
    }

    pub fn max_turns(mut self, turns: u32) -> Self {
        self.max_turns = Some(turns);
        self
    }

    pub fn timeout(mut self, seconds: f64) -> Self {
        self.timeout_seconds = Some(seconds);
        self
    }

    pub fn auth(mut self, policy: AuthenticationPolicy) -> Self {
        self.authentication_policy = policy;
        self
    }

    pub fn policy(mut self, policy: PermissionPolicy) -> Self {
        self.permission_policy = policy;
        self
    }

    pub fn option(mut self, key: &str, value: Value) -> Self {
        self.adapter_options.insert(key.into(), value);
        self
    }

    pub fn request(self) -> RunRequest {
        let mut configuration = AgentConfiguration::new(self.agent_id);
        configuration.permission_policy = self.permission_policy;
        configuration.authentication_policy = self.authentication_policy;
        configuration.command_override = Some(vec![
            "/bin/sh".into(),
            self.script.to_string_lossy().into_owned(),
        ]);
        configuration.environment = self.environment;
        configuration
            .environment
            .insert(self.scenario_var, self.scenario);
        configuration.adapter_options = self.adapter_options;
        configuration.max_turns = self.max_turns;
        RunRequest {
            prompt: "exercise the fake agent".into(),
            working_directory: self.working_directory,
            configuration,
            timeout_seconds: self.timeout_seconds,
        }
    }
}
