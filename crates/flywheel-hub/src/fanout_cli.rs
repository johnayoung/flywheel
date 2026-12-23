use crate::agent::{self, AgentLaunch, SessionKind};
use crate::endpoint::{Endpoint, EndpointArgs, client_id};
use crate::review_cli::render_plan;
use crate::script::{pick_folder, resolve, tokens_label};
use crate::util::{approved, fail, list, str_field, write_json};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

pub const TIMED_OUT: i32 = 124;
const ACTION_TIMEOUT: Duration = Duration::from_secs(330);
const RECONNECT_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, clap::Args)]
pub struct FanoutArgs {
    #[command(subcommand)]
    command: FanoutCommand,
}

#[derive(Debug, clap::Subcommand)]
enum FanoutCommand {
    /// Launch agents on one prompt, each in its own sibling worktree cut
    /// from the same base commit; prints the fan-out's id.
    New(Box<NewArgs>),
    /// List fan-outs, newest first.
    Ls(ListArgs),
    /// A fan-out's ranked board: verdicts, diff, cost, and why.
    Show(ShowArgs),
    /// Wait until nothing is left to wait for (every agent finished and
    /// graded, or ended). Exit 0 settled, 124 --timeout, 1 error.
    Wait(WaitArgs),
    /// Grade a candidate again now.
    Grade(CandidateArgs),
    /// Paste what failed (the grader, its output) into a candidate's agent;
    /// its next finished turn is graded again.
    Fix(ConfirmArgs),
    /// Merge the winner into the base (git merge --ff-only in the main
    /// checkout), only while its worktree is exactly what passed.
    Pick(PickArgs),
    /// Write the fan-out as a flywheel task of its repo's directory work
    /// source (prompt as context, graders as command graders, the winner's
    /// commit as a reference), for `fw worker` to verify again: shows the
    /// file first, writes it uncommitted.
    Promote(PromoteArgs),
    /// Remove the losers' worktrees and sessions (default: every candidate
    /// but the winner); refused where unique work would be lost unless
    /// --force.
    Cleanup(CleanupArgs),
    /// Forget a fan-out (its sessions and worktrees stay).
    Rm(FanoutRef),
}

#[derive(Debug, clap::Args)]
struct NewArgs {
    /// Workspace id, unique id prefix, or name.
    workspace: String,
    /// The task every agent gets (`-` reads it from stdin). With
    /// --from-task: default the task's goal, context, and graders.
    #[arg(long, value_name = "TEXT", required_unless_present = "from_task")]
    prompt: Option<String>,
    /// Seed from this flywheel task of the folder (its directory source):
    /// its prompt and command graders unless given, plus its held-out
    /// graders, which run but are never shown to the agents.
    #[arg(long, value_name = "TASK_ID")]
    from_task: Option<String>,
    /// One agent: claude, codex or gemini, with a model after a colon
    /// (`claude:opus`, `codex:gpt-5.1-codex`,
    /// `gemini:gemini-4-carbon-high`). Give 2 to 6.
    #[arg(long = "agent", value_name = "KIND[:MODEL]", required = true)]
    agents: Vec<String>,
    /// A grader command, run with /bin/sh -c in each candidate's worktree
    /// (in order; the first failure skips the rest). `name=COMMAND` names
    /// it when name is a lowercase word (`unit=cargo test`; an uppercase
    /// `VAR=1 cmd` stays a command). Agents are not shown these.
    #[arg(
        long = "grader",
        value_name = "COMMAND",
        required_unless_present = "from_task"
    )]
    graders: Vec<String>,
    /// One of the workspace's git folders (default: the first).
    #[arg(long, value_name = "PATH|LABEL")]
    folder: Option<std::path::PathBuf>,
    /// Base branch (default: the folder's current branch).
    #[arg(long, value_name = "BRANCH")]
    base: Option<String>,
    /// Display name (default: the workspace's name and a short hash of
    /// the prompt, e.g. `api-3f9a2c`).
    #[arg(long)]
    name: Option<String>,
    /// Per-grader time limit in seconds.
    #[arg(long, value_name = "SECS", default_value_t = crate::fanout::DEFAULT_TIMEOUT_SECS)]
    timeout: u64,
    /// A path (relative to the repo; a directory covers what is under it)
    /// candidates must not change: changing it fails them.
    #[arg(long, value_name = "PATH")]
    protect: Vec<String>,
    /// Claude and Codex agents: how hard the model thinks (low, medium,
    /// high, xhigh, max; Codex also ultra). Gemini's is in its model's name.
    #[arg(long, value_name = "LEVEL")]
    effort: Option<String>,
    /// Claude agents: --permission-mode.
    #[arg(long, value_name = "MODE")]
    permission_mode: Option<String>,
    /// Gemini agents: agy's mode (default, accept-edits, auto, plan,
    /// dangerously-skip-permissions).
    #[arg(long, value_name = "MODE")]
    gemini_mode: Option<String>,
    /// Codex agents: --ask-for-approval.
    #[arg(long, value_name = "POLICY")]
    approval: Option<String>,
    /// Codex agents: --sandbox.
    #[arg(long, value_name = "POLICY")]
    sandbox: Option<String>,
    /// The account an agent's candidates run under (`fw hub account ls`),
    /// e.g. `codex=work`; repeat it for another agent. Default: each CLI's
    /// own login.
    #[arg(long = "account", value_name = "KIND=NAME")]
    accounts: Vec<String>,
    /// Do not append the instruction to commit the work when done.
    #[arg(long)]
    no_commit_instruction: bool,
    /// Print the fan-out as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct ListArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct FanoutRef {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct ShowArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Also print each grader's output tail.
    #[arg(long, short = 'v')]
    verbose: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct WaitArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Give up after this many seconds (exit 124).
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
    /// Print the settled board as JSON.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct CandidateArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Candidate label (c1) or session name.
    candidate: String,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct ConfirmArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Candidate label (c1) or session name.
    candidate: String,
    /// Run without asking (what runs is still printed). Without it a
    /// terminal is asked; anything else only prints it.
    #[arg(long, short = 'y')]
    yes: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct PickArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Candidate label (c1) or session name.
    candidate: String,
    /// Do it without asking (what runs is still printed). Without it a
    /// terminal is asked; anything else only prints it.
    #[arg(long, short = 'y')]
    yes: bool,
    /// When the base moved, rebase the candidate onto it first; it is
    /// graded again and must pass before it can be picked (run pick again).
    #[arg(long)]
    rebase: bool,
    /// Land files the candidate adds that look like secrets, an agent's
    /// personal settings, build output, or OS or log files (refused
    /// otherwise).
    #[arg(long)]
    include_suspects: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct PromoteArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// The task id (default: the fan-out's name and tag).
    #[arg(long, value_name = "ID")]
    task_id: Option<String>,
    /// The `active/<phase>` directory (default: a new phase after the
    /// existing ones).
    #[arg(long, value_name = "NAME")]
    phase: Option<String>,
    /// The goal (default: the seeding task's, else the prompt's first line).
    #[arg(long, value_name = "TEXT")]
    goal: Option<String>,
    /// The candidate whose passing commit is referenced (default: the
    /// winner, else the board's leader); `none` for no reference.
    #[arg(long, value_name = "LABEL|none")]
    reference: Option<String>,
    /// Do it without asking (what runs is still printed). Without it a
    /// terminal is asked; anything else only prints it.
    #[arg(long, short = 'y')]
    yes: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct CleanupArgs {
    /// Fan-out id, unique id prefix, or name.
    fanout: String,
    /// Candidates (labels or session names); default: all but the winner.
    candidates: Vec<String>,
    /// Only stop their sessions; keep the worktrees.
    #[arg(long)]
    stop_only: bool,
    /// Remove worktrees holding work nothing else has (commits not in the
    /// base, uncommitted changes).
    #[arg(long)]
    force: bool,
    /// Do it without asking (what runs is still printed). Without it a
    /// terminal is asked; anything else only prints it.
    #[arg(long, short = 'y')]
    yes: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn main(args: &FanoutArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let result = match &args.command {
        FanoutCommand::New(a) => new(a, out, err),
        FanoutCommand::Ls(a) => ls(a, out),
        FanoutCommand::Show(a) => show(a, out),
        FanoutCommand::Wait(a) => wait(a, out),
        FanoutCommand::Grade(a) => grade(a, out),
        FanoutCommand::Fix(a) => fix(a, out, err),
        FanoutCommand::Pick(a) => pick(a, out, err),
        FanoutCommand::Promote(a) => promote(a, out, err),
        FanoutCommand::Cleanup(a) => cleanup(a, out, err),
        FanoutCommand::Rm(a) => rm(a, out),
    };
    let _ = out.flush();
    match result {
        Ok(code) => code,
        Err(message) => fail(err, &message),
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn find(conn: &Endpoint, query: &str) -> Result<(String, Value), String> {
    let listed = conn.blocking_call("GET", "/api/fanouts", None)?;
    if listed.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Err("fan-outs are off on this hub".into());
    }
    let fanouts = list(&listed, "fanouts").to_vec();
    let found = resolve(&fanouts, query, "fan-out")?;
    Ok((str_field(found, "id").to_owned(), found.clone()))
}

fn candidate(view: &Value, query: &str) -> Result<String, String> {
    let candidates = list(view, "candidates");
    let q = query.trim();
    candidates
        .iter()
        .find(|c| str_field(c, "label") == q)
        .or_else(|| candidates.iter().find(|c| str_field(c, "session") == q))
        .map(|c| str_field(c, "label").to_owned())
        .ok_or_else(|| {
            format!(
                "fan-out {:?} has no candidate {q:?}; its candidates: {}",
                str_field(view, "name"),
                candidates
                    .iter()
                    .map(|c| str_field(c, "label"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

fn agent_label(c: &Value) -> String {
    match c.get("model").and_then(Value::as_str) {
        Some(model) => format!("{}:{model}", str_field(c, "kind")),
        None => str_field(c, "kind").to_owned(),
    }
}

fn accounts(args: &NewArgs) -> Result<Vec<(SessionKind, &str)>, String> {
    args.accounts
        .iter()
        .map(|given| {
            given
                .split_once('=')
                .and_then(|(kind, name)| Some((SessionKind::parse(kind)?, name.trim())))
                .filter(|(kind, name)| kind.is_agent() && !name.is_empty())
                .ok_or_else(|| {
                    format!(
                        "--account {given:?}: KIND=NAME, KIND {}",
                        agent::agents_or()
                    )
                })
        })
        .collect()
}

fn unused_account(args: &NewArgs, candidates: &[Value]) -> Result<Option<String>, String> {
    let unused = accounts(args)?
        .into_iter()
        .find(|(kind, _)| !candidates.iter().any(|c| c["kind"] == kind.as_str()));
    Ok(unused.map(|(kind, name)| {
        let kind = kind.as_str();
        format!("--account {kind}={name}: no --agent here is {kind}")
    }))
}

fn agent_spec(raw: &str, args: &NewArgs) -> Result<Value, String> {
    let (kind, model) = match raw.split_once(':') {
        Some((kind, model)) => (kind.trim(), Some(model.trim()).filter(|m| !m.is_empty())),
        None => (raw.trim(), None),
    };
    let Some(agent) = SessionKind::parse(kind).filter(|k| k.is_agent()) else {
        return Err(format!(
            "--agent {kind:?}: {} (KIND[:MODEL])",
            agent::agents_or()
        ));
    };
    let options = AgentLaunch {
        model: None,
        effort: args.effort.clone(),
        permission_mode: match agent {
            SessionKind::Gemini => args.gemini_mode.clone(),
            SessionKind::Claude | SessionKind::Codex | SessionKind::Shell => {
                args.permission_mode.clone()
            }
        },
        approval: args.approval.clone(),
        sandbox: args.sandbox.clone(),
    };
    let options = serde_json::to_value(options).map_err(|e| e.to_string())?;
    let mut spec = json!({ "kind": agent });
    for field in agent.traits().launch_fields {
        if let Some(value) = options.get(field) {
            spec[*field] = value.clone();
        }
    }
    if let Some(model) = model {
        spec["model"] = json!(model);
    }
    for (kind, name) in accounts(args)? {
        if kind == agent {
            spec["account"] = json!(name);
        }
    }
    Ok(spec)
}

fn grader_spec(raw: &str) -> Value {
    if let Some((name, run)) = raw.split_once('=')
        && !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !run.trim().is_empty()
    {
        return json!({ "name": name, "run": run });
    }
    json!({ "run": raw })
}

fn new(args: &NewArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?.with_timeout(ACTION_TIMEOUT);
    let prompt = match args.prompt.as_deref() {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("cannot read the prompt from stdin: {e}"))?;
            text
        }
        Some(prompt) => prompt.to_owned(),
        None => String::new(),
    };
    let workspaces = conn.blocking_workspaces()?;
    let workspace = resolve(&workspaces, &args.workspace, "workspace")?;
    let folder = args
        .folder
        .as_deref()
        .map(|query| pick_folder(workspace, query))
        .transpose()?;
    let candidates = args
        .agents
        .iter()
        .map(|a| agent_spec(a, args))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(unused) = unused_account(args, &candidates)? {
        return Err(unused);
    }
    let body = json!({
        "workspace_id": str_field(workspace, "id"),
        "folder": folder,
        "base": args.base,
        "name": args.name,
        "prompt": prompt,
        "candidates": candidates,
        "graders": args.graders.iter().map(|g| grader_spec(g)).collect::<Vec<_>>(),
        "timeout_secs": args.timeout,
        "protect": args.protect,
        "commit_instruction": !args.no_commit_instruction,
        "from_task": args.from_task,
    });
    for (mode, bypass, who) in [
        (
            &args.permission_mode,
            agent::claude::BYPASS_MODE,
            SessionKind::Claude,
        ),
        (
            &args.gemini_mode,
            agent::gemini::BYPASS_MODE,
            SessionKind::Gemini,
        ),
    ] {
        if mode.as_deref() == Some(bypass) {
            writeln!(
                err,
                "fw hub: warning: the {} agents run with every permission check off",
                who.as_str()
            )
            .ok();
        }
    }
    let view = conn.blocking_call("POST", "/api/fanouts", Some(&body))?;
    if args.json {
        write_json(out, &view).map_err(|e| e.to_string())?;
    } else {
        writeln!(out, "{}", str_field(&view, "id")).map_err(|e| e.to_string())?;
    }
    Ok(0)
}

fn ls(args: &ListArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let listed = conn.blocking_call("GET", "/api/fanouts", None)?;
    if args.json {
        write_json(out, &listed).map_err(|e| e.to_string())?;
        return Ok(0);
    }
    let io = |e: std::io::Error| e.to_string();
    if listed.get("enabled").and_then(Value::as_bool) == Some(false) {
        writeln!(out, "fan-outs are off on this hub").map_err(io)?;
        return Ok(0);
    }
    let fanouts = list(&listed, "fanouts");
    if fanouts.is_empty() {
        writeln!(out, "no fan-outs").map_err(io)?;
    }
    for f in fanouts {
        let counts = f.get("counts").cloned().unwrap_or(Value::Null);
        let n = |k: &str| counts.get(k).and_then(Value::as_u64).unwrap_or(0);
        let state = match f.get("winner").filter(|w| !w.is_null()) {
            Some(w) => format!("merged {}", str_field(w, "label")),
            None if f.get("settled").and_then(Value::as_bool) == Some(true) => {
                match f.get("leader").and_then(Value::as_str) {
                    Some(leader) => format!("settled, {leader} leads"),
                    None => "settled, none pass".to_owned(),
                }
            }
            None => format!("{} running, {} grading", n("running"), n("grading")),
        };
        writeln!(
            out,
            "{}  {:<32}  {}/{} pass  {}  ({} on {})",
            &str_field(f, "id")[..8.min(str_field(f, "id").len())],
            str_field(f, "name"),
            n("passing"),
            n("candidates"),
            state,
            f.get("workspace").and_then(Value::as_str).unwrap_or("?"),
            str_field(f, "base")
        )
        .map_err(io)?;
    }
    Ok(0)
}

fn render(view: &Value, verbose: bool, out: &mut dyn Write) -> std::io::Result<()> {
    writeln!(
        out,
        "fan-out {:?} ({})  {} @ {}  in {}",
        str_field(view, "name"),
        str_field(view, "id"),
        str_field(view, "base"),
        short(str_field(view, "base_sha")),
        Some(str_field(view, "folder"))
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| str_field(view, "repo")),
    )?;
    let graders: Vec<String> = list(view, "graders")
        .iter()
        .map(|g| {
            let label = match g.get("name").and_then(Value::as_str) {
                Some(name) => format!("{name} ({})", str_field(g, "run")),
                None => str_field(g, "run").to_owned(),
            };
            if g.get("held_out").and_then(Value::as_bool) == Some(true) {
                format!("{label} [held out]")
            } else {
                label
            }
        })
        .collect();
    writeln!(
        out,
        "graders: {}  (timeout {}s each; runner: {})",
        graders.join("; "),
        view.get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        view.get("runner").and_then(Value::as_str).unwrap_or("none")
    )?;
    let protect = list(view, "protect");
    if !protect.is_empty() {
        writeln!(
            out,
            "protected: {}",
            protect
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    if let Some(o) = view.get("origin").filter(|o| !o.is_null()) {
        writeln!(
            out,
            "from flywheel task {} ({})",
            str_field(o, "task_id"),
            str_field(o, "folder")
        )?;
    }
    for p in list(view, "promoted") {
        let at = match str_field(p, "state") {
            "archived" => format!("archived (done): {}", str_field(p, "current")),
            "gone" => format!("{} (no longer there)", str_field(p, "path")),
            _ => str_field(p, "path").to_owned(),
        };
        writeln!(
            out,
            "promoted to flywheel task {}: {at}",
            str_field(p, "task_id")
        )?;
    }
    if let Some(w) = view.get("winner").filter(|w| !w.is_null()) {
        writeln!(
            out,
            "winner: {} merged into {} at {} ({})",
            str_field(w, "label"),
            str_field(w, "base"),
            short(str_field(w, "head")),
            str_field(w, "at")
        )?;
    }
    writeln!(out)?;
    for c in list(view, "candidates") {
        let grade = c.get("grade").filter(|g| !g.is_null());
        let diff = grade
            .and_then(|g| g.get("diff"))
            .map(|d| {
                format!(
                    "+{} -{} in {}",
                    d.get("insertions").and_then(Value::as_u64).unwrap_or(0),
                    d.get("deletions").and_then(Value::as_u64).unwrap_or(0),
                    d.get("files").and_then(Value::as_u64).unwrap_or(0)
                )
            })
            .unwrap_or_else(|| "-".to_owned());
        let cost = match c.get("cost_usd").and_then(Value::as_f64) {
            Some(usd) => crate::util::dollars_or_estimate(
                usd,
                c["kind"]
                    .as_str()
                    .and_then(crate::agent::SessionKind::parse)
                    .is_some_and(|kind| kind.traits().cost_from_prices),
            ),
            None if c.get("tokens").and_then(Value::as_u64).unwrap_or(0) > 0 => {
                "unpriced".to_owned()
            }
            None => "-".to_owned(),
        };
        let tokens = c.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let mut marks = String::new();
        if c.get("winner").and_then(Value::as_bool) == Some(true) {
            marks.push_str("  WINNER");
        }
        if c.get("cleaned").is_some_and(|v| !v.is_null()) {
            marks.push_str("  (worktree removed)");
        }
        writeln!(
            out,
            "#{} {:<3} {:<22} {:<7} {:<8} {:<16} {:>8} {:>7}  {}{marks}",
            c.get("rank").and_then(Value::as_u64).unwrap_or(0),
            str_field(c, "label"),
            agent_label(c),
            str_field(c, "verdict"),
            str_field(c, "phase"),
            diff,
            cost,
            if tokens > 0 {
                tokens_label(tokens)
            } else {
                String::new()
            },
            c.get("session")
                .and_then(Value::as_str)
                .unwrap_or("(removed)"),
        )?;
        for why in list(c, "why") {
            writeln!(out, "      {}", why.as_str().unwrap_or_default())?;
        }
        if let Some(grade) = grade {
            for g in list(grade, "graders") {
                let status = str_field(g, "status");
                writeln!(
                    out,
                    "      {} {}: {status}{} ({} ms)",
                    if status == "passed" { "ok " } else { "!! " },
                    g.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(str_field(g, "run")),
                    g.get("exit_code")
                        .and_then(Value::as_i64)
                        .map(|c| format!(", exit {c}"))
                        .unwrap_or_default(),
                    g.get("duration_ms").and_then(Value::as_u64).unwrap_or(0)
                )?;
                if verbose && status != "passed" && status != "skipped" {
                    for stream in ["stdout", "stderr"] {
                        let text = str_field(g, stream).trim_end();
                        if !text.is_empty() {
                            writeln!(out, "        --- {stream} ---")?;
                            for line in text.lines().rev().take(40).collect::<Vec<_>>().iter().rev()
                            {
                                writeln!(out, "        {line}")?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn show(args: &ShowArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let (id, _) = find(&conn, &args.fanout)?;
    let view = conn.blocking_call("GET", &format!("/api/fanouts/{id}"), None)?;
    if args.json {
        write_json(out, &view).map_err(|e| e.to_string())?;
    } else {
        render(&view, args.verbose, out).map_err(|e| e.to_string())?;
    }
    Ok(0)
}

enum WaitEnd {
    Settled(Value),
    TimedOut,
    Failed(String),
}

async fn wait_settled(
    conn: &Endpoint,
    id: &str,
    deadline: Option<tokio::time::Instant>,
) -> WaitEnd {
    let path = format!("/api/events?client={}", client_id("fanout-wait"));
    let mut reconnect_until: Option<tokio::time::Instant> = None;
    loop {
        let attempt = async {
            let socket = conn.websocket(&path).await?;
            let view = conn
                .request("GET", &format!("/api/fanouts/{id}"), None)
                .await?;
            Ok::<_, String>((socket, view))
        };
        let attempt = match deadline {
            Some(at) => match tokio::time::timeout_at(at, attempt).await {
                Ok(result) => result,
                Err(_) => return WaitEnd::TimedOut,
            },
            None => attempt.await,
        };
        let (mut socket, view) = match attempt {
            Ok(found) => found,
            Err(e) => match reconnect_until {
                Some(until) if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                _ => return WaitEnd::Failed(e),
            },
        };
        if view.get("settled").and_then(Value::as_bool) == Some(true) {
            return WaitEnd::Settled(view);
        }
        loop {
            let next = match deadline {
                Some(at) => match tokio::time::timeout_at(at, socket.next()).await {
                    Ok(next) => next,
                    Err(_) => return WaitEnd::TimedOut,
                },
                None => socket.next().await,
            };
            match next {
                Some(Ok(Message::Text(text))) => {
                    let Ok(event) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    let relevant = match event.get("type").and_then(Value::as_str) {
                        Some("fanout") => str_field(&event, "id") == id,
                        Some("snapshot") => true,
                        _ => false,
                    };
                    if !relevant {
                        continue;
                    }
                    match conn
                        .request("GET", &format!("/api/fanouts/{id}"), None)
                        .await
                    {
                        Ok(view) if view.get("settled").and_then(Value::as_bool) == Some(true) => {
                            return WaitEnd::Settled(view);
                        }
                        Ok(_) => {}
                        Err(e) => return WaitEnd::Failed(e),
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    let restart = frame
                        .as_ref()
                        .is_some_and(|f| u16::from(f.code) == crate::server::WS_CLOSE_RESTART);
                    if !restart {
                        return WaitEnd::Failed("the hub closed the events connection".into());
                    }
                    reconnect_until = Some(tokio::time::Instant::now() + RECONNECT_WINDOW);
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return WaitEnd::Failed(format!("events connection failed: {e}")),
                None => {
                    reconnect_until = Some(tokio::time::Instant::now() + RECONNECT_WINDOW);
                    break;
                }
            }
        }
    }
}

fn wait(args: &WaitArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let (id, _) = find(&conn, &args.fanout)?;
    let end = conn.block_on(async {
        let deadline = args
            .timeout
            .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs));
        wait_settled(&conn, &id, deadline).await
    })?;
    match end {
        WaitEnd::Settled(view) => {
            if args.json {
                write_json(out, &view).map_err(|e| e.to_string())?;
            } else {
                render(&view, false, out).map_err(|e| e.to_string())?;
            }
            Ok(0)
        }
        WaitEnd::TimedOut => Ok(TIMED_OUT),
        WaitEnd::Failed(message) => Err(message),
    }
}

fn grade(args: &CandidateArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let (id, view) = find(&conn, &args.fanout)?;
    let label = candidate(&view, &args.candidate)?;
    conn.blocking_call(
        "POST",
        &format!("/api/fanouts/{id}/grade"),
        Some(&json!({ "candidate": label })),
    )?;
    writeln!(out, "{label}: queued for grading").map_err(|e| e.to_string())?;
    Ok(0)
}

fn fix(args: &ConfirmArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let (id, view) = find(&conn, &args.fanout)?;
    let label = candidate(&view, &args.candidate)?;
    let url = format!("/api/fanouts/{id}/fix");
    let plan = conn.blocking_call(
        "POST",
        &url,
        Some(&json!({ "candidate": label, "dry_run": true })),
    )?;
    let io = |e: std::io::Error| e.to_string();
    if !args.json {
        writeln!(
            out,
            "pastes into {} ({label}):\n",
            str_field(&plan, "session")
        )
        .map_err(io)?;
        writeln!(out, "{}", str_field(&plan, "prompt")).map_err(io)?;
    }
    if !approved(args.yes, args.json, "Paste it?", err) {
        if args.json {
            write_json(out, &plan).map_err(|e| e.to_string())?;
            return Ok(0);
        }
        let _ = writeln!(
            err,
            "fw hub: not pasted (pass --yes to run without a prompt)"
        );
        return Ok(1);
    }
    let done = conn.blocking_call("POST", &url, Some(&json!({ "candidate": label })))?;
    if args.json {
        write_json(out, &done).map_err(|e| e.to_string())?;
    } else {
        writeln!(
            out,
            "\npasted; {label} is graded again when its agent finishes"
        )
        .map_err(io)?;
    }
    Ok(0)
}

fn render_cleanup(items: &[Value], out: &mut dyn Write) -> std::io::Result<()> {
    for item in items {
        let state = if item.get("done").and_then(Value::as_bool) == Some(true) {
            match str_field(item, "action") {
                "stop" => "stopped".to_owned(),
                _ => match item.get("branch_deleted").and_then(Value::as_bool) {
                    Some(true) => "removed (branch deleted)".to_owned(),
                    Some(false) => "removed (branch kept)".to_owned(),
                    None => "removed".to_owned(),
                },
            }
        } else if let Some(error) = item.get("error").and_then(Value::as_str) {
            format!("failed: {error}")
        } else if let Some(why) = item.get("refusal").and_then(Value::as_str) {
            format!("needs --force: {why}")
        } else {
            "can be removed".to_owned()
        };
        writeln!(
            out,
            "  {} {}  {}",
            str_field(item, "candidate"),
            str_field(item, "path"),
            state
        )?;
    }
    Ok(())
}

fn pick(args: &PickArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?.with_timeout(ACTION_TIMEOUT);
    let (id, view) = find(&conn, &args.fanout)?;
    let label = candidate(&view, &args.candidate)?;
    let io = |e: std::io::Error| e.to_string();
    let url = format!("/api/fanouts/{id}/pick");
    let dry = json!({ "candidate": label, "dry_run": true });
    let pick_dry = json!({
        "candidate": label, "dry_run": true, "include_suspects": args.include_suspects,
    });
    let plan = conn.blocking_call("POST", &url, Some(&pick_dry))?;
    let needs_rebase = plan.get("needs_rebase").and_then(Value::as_bool) == Some(true);
    if needs_rebase && args.rebase {
        let rebase_url = format!("/api/fanouts/{id}/rebase");
        let rebase = conn.blocking_call("POST", &rebase_url, Some(&dry))?;
        let rplan = rebase.get("plan").cloned().unwrap_or(Value::Null);
        if let Some(why) = rplan.get("refusal").and_then(Value::as_str) {
            return Err(format!("cannot rebase {label}: {why}"));
        }
        if !args.json {
            render_plan(&rplan, out).map_err(io)?;
        }
        if !approved(args.yes, args.json, "Rebase?", err) {
            let _ = writeln!(
                err,
                "fw hub: not rebased (pass --yes to run without a prompt)"
            );
            return Ok(1);
        }
        let done = conn.blocking_call(
            "POST",
            &rebase_url,
            Some(&json!({ "candidate": label, "confirm": str_field(&rplan, "fingerprint") })),
        )?;
        let ok = done
            .get("rebase")
            .and_then(|r| r.get("ok"))
            .and_then(Value::as_bool)
            == Some(true);
        if args.json {
            write_json(out, &done).map_err(|e| e.to_string())?;
        } else {
            writeln!(
                out,
                "{}",
                str_field(done.get("rebase").unwrap_or(&Value::Null), "summary")
            )
            .map_err(io)?;
            if ok {
                writeln!(
                    out,
                    "{label} is graded again; pick it once it passes (fw hub fanout wait {})",
                    &id[..8]
                )
                .map_err(io)?;
            }
        }
        return Ok(if ok { 0 } else { 1 });
    }
    for warning in plan
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let _ = writeln!(err, "warning: {warning}");
    }
    if let Some(why) = plan.get("refusal").and_then(Value::as_str) {
        if args.json {
            write_json(out, &plan).map_err(|e| e.to_string())?;
        }
        let hint = if needs_rebase {
            " (--rebase rebases it first; it is then graded again)"
        } else {
            ""
        };
        return Err(format!("cannot pick {label}: {why}{hint}"));
    }
    let merge = plan.get("merge").cloned().unwrap_or(Value::Null);
    if !args.json {
        render_plan(&merge, out).map_err(io)?;
    }
    if !approved(args.yes, args.json, "Merge?", err) {
        if args.json {
            write_json(out, &plan).map_err(|e| e.to_string())?;
            return Ok(0);
        }
        let _ = writeln!(
            err,
            "fw hub: not merged (pass --yes to run without a prompt)"
        );
        return Ok(1);
    }
    let done = conn.blocking_call(
        "POST",
        &url,
        Some(&json!({
            "candidate": label,
            "confirm": str_field(&merge, "fingerprint"),
            "include_suspects": args.include_suspects,
        })),
    )?;
    if args.json {
        write_json(out, &done).map_err(|e| e.to_string())?;
        return Ok(0);
    }
    let merged = done.get("merge").cloned().unwrap_or(Value::Null);
    writeln!(out, "{}", str_field(&merged, "summary")).map_err(io)?;
    if merged.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(1);
    }
    let losers = list(&done, "losers");
    if !losers.is_empty() {
        writeln!(out, "\nthe others (fw hub fanout cleanup {}):", &id[..8]).map_err(io)?;
        render_cleanup(losers, out).map_err(io)?;
    }
    Ok(0)
}

fn render_task_plan(answer: &Value, out: &mut dyn Write) -> std::io::Result<()> {
    let plan = answer.get("plan").unwrap_or(&Value::Null);
    writeln!(
        out,
        "task {} in phase {}{}",
        str_field(plan, "task_id"),
        str_field(plan, "phase"),
        if plan.get("new_phase").and_then(Value::as_bool) == Some(true) {
            " (new)"
        } else {
            ""
        }
    )?;
    writeln!(out, "writes {}:", str_field(plan, "path"))?;
    for line in str_field(plan, "contents").lines() {
        writeln!(out, "  | {line}")?;
    }
    for note in list(plan, "notes") {
        writeln!(out, "{}", note.as_str().unwrap_or_default())?;
    }
    for warning in list(answer, "warnings") {
        writeln!(out, "warning: {}", warning.as_str().unwrap_or_default())?;
    }
    Ok(())
}

fn promote(args: &PromoteArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?.with_timeout(ACTION_TIMEOUT);
    let (id, _) = find(&conn, &args.fanout)?;
    let io = |e: std::io::Error| e.to_string();
    let url = format!("/api/fanouts/{id}/promote");
    let mut body = json!({
        "task_id": args.task_id,
        "phase": args.phase,
        "goal": args.goal,
        "reference": args.reference,
        "dry_run": true,
    });
    let plan = conn.blocking_call("POST", &url, Some(&body))?;
    if !args.json {
        render_task_plan(&plan, out).map_err(io)?;
    }
    if !approved(args.yes, args.json, "Write it?", err) {
        if args.json {
            write_json(out, &plan).map_err(|e| e.to_string())?;
            return Ok(0);
        }
        let _ = writeln!(
            err,
            "fw hub: not written (pass --yes to write without a prompt)"
        );
        return Ok(1);
    }
    body["dry_run"] = json!(false);
    body["confirm"] = json!(str_field(&plan, "fingerprint"));
    let done = conn.blocking_call("POST", &url, Some(&body))?;
    if args.json {
        write_json(out, &done).map_err(|e| e.to_string())?;
        return Ok(0);
    }
    let written = done.get("written").unwrap_or(&Value::Null);
    let task_id = str_field(written, "task_id");
    let listed = if written.get("listed").and_then(Value::as_bool) == Some(true) {
        format!(
            "; the directory source lists it: run `fw worker --task {task_id}` there to verify it"
        )
    } else {
        String::new()
    };
    writeln!(
        out,
        "wrote {} (uncommitted){listed}",
        str_field(written, "path")
    )
    .map_err(io)?;
    let queue: Vec<&str> = list(written, "queue")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if !queue.is_empty() {
        writeln!(
            out,
            "note: `fw worker` without --task drains every active task; {} other{} not done \
             yet: {}",
            queue.len(),
            if queue.len() == 1 { "" } else { "s" },
            queue.join(", ")
        )
        .map_err(io)?;
    }
    Ok(0)
}

fn cleanup(args: &CleanupArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?.with_timeout(ACTION_TIMEOUT);
    let (id, view) = find(&conn, &args.fanout)?;
    let labels = args
        .candidates
        .iter()
        .map(|c| candidate(&view, c))
        .collect::<Result<Vec<_>, _>>()?;
    let mut body = json!({
        "remove_worktrees": !args.stop_only,
        "force": args.force,
        "dry_run": true,
    });
    if !labels.is_empty() {
        body["candidates"] = json!(labels);
    }
    let url = format!("/api/fanouts/{id}/cleanup");
    let plan = conn.blocking_call("POST", &url, Some(&body))?;
    let io = |e: std::io::Error| e.to_string();
    let items = list(&plan, "items");
    if items.is_empty() {
        writeln!(out, "nothing to clean up").map_err(io)?;
        return Ok(0);
    }
    if !args.json {
        writeln!(
            out,
            "{}:",
            if args.stop_only {
                "stops these sessions"
            } else {
                "removes these worktrees and their sessions"
            }
        )
        .map_err(io)?;
        render_cleanup(items, out).map_err(io)?;
    }
    if !approved(args.yes, args.json, "Go ahead?", err) {
        if args.json {
            write_json(out, &plan).map_err(|e| e.to_string())?;
            return Ok(0);
        }
        let _ = writeln!(
            err,
            "fw hub: nothing done (pass --yes to run without a prompt)"
        );
        return Ok(1);
    }
    body["dry_run"] = json!(false);
    let done = conn.blocking_call("POST", &url, Some(&body))?;
    let (carried, kept): (Vec<Value>, Vec<Value>) =
        list(&done, "items").iter().cloned().partition(|i| {
            i.get("done").and_then(Value::as_bool) == Some(true) || i.get("error").is_some()
        });
    if args.json {
        write_json(out, &done).map_err(|e| e.to_string())?;
    } else if !carried.is_empty() {
        writeln!(out).map_err(io)?;
        render_cleanup(&carried, out).map_err(io)?;
    }
    let failed = carried
        .iter()
        .any(|i| i.get("done").and_then(Value::as_bool) != Some(true));
    if !kept.is_empty() && !args.json {
        let _ = writeln!(
            err,
            "fw hub: kept {} (work nothing else has, listed above); --force removes them anyway",
            kept.iter()
                .map(|i| str_field(i, "candidate"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(if failed || !kept.is_empty() { 1 } else { 0 })
}

fn rm(args: &FanoutRef, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let (id, view) = find(&conn, &args.fanout)?;
    conn.blocking_call("DELETE", &format!("/api/fanouts/{id}"), None)?;
    writeln!(
        out,
        "forgot fan-out {:?} ({id}); its sessions and worktrees stay",
        str_field(&view, "name")
    )
    .map_err(|e| e.to_string())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Given {
        #[command(flatten)]
        new: NewArgs,
    }

    #[test]
    fn an_account_of_an_agent_that_does_not_run_is_refused() {
        let unused = |agents: &[&str]| {
            let mut args = vec!["new", "w", "--prompt", "p", "--grader", "true"];
            args.extend(agents.iter().flat_map(|a| ["--agent", a]));
            args.extend(["--account", "codex=work"]);
            let new = Given::try_parse_from(args).unwrap().new;
            let candidates: Vec<Value> = new
                .agents
                .iter()
                .map(|a| agent_spec(a, &new).unwrap())
                .collect();
            unused_account(&new, &candidates).unwrap()
        };
        assert_eq!(
            unused(&["claude", "gemini"]).as_deref(),
            Some("--account codex=work: no --agent here is codex")
        );
        assert_eq!(unused(&["claude", "codex"]), None);
    }

    #[test]
    fn graders_take_an_optional_name() {
        assert_eq!(
            grader_spec("unit=cargo test -p x"),
            json!({"name": "unit", "run": "cargo test -p x"})
        );
        assert_eq!(
            grader_spec("RUST_LOG=1 make test"),
            json!({"run": "RUST_LOG=1 make test"})
        );
        assert_eq!(
            grader_spec("test \"$(cat x)\" = 42"),
            json!({"run": "test \"$(cat x)\" = 42"})
        );
        assert_eq!(grader_spec("=x"), json!({"run": "=x"}));
    }
}
