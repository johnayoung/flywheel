use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::{query_escape, resolve};
use crate::util::{fail, print_json, str_field};
use serde_json::{Value, json};
use std::io::{Read, Write};

#[derive(Debug, clap::Args)]
pub(crate) struct LoopArgs {
    #[command(subcommand)]
    command: LoopCommand,
}

#[derive(Debug, clap::Subcommand)]
enum LoopCommand {
    /// Save a loop (a draft; --start runs it): its goal, its oracle (at
    /// least one --check), and its stops.
    New(Box<NewArgs>),
    /// Every loop: state, iteration, deliverables passing, why it stopped.
    Ls(OutArgs),
    /// A loop's ledger: each iteration's outcome, checks, and receipts.
    Show(OneArgs),
    /// Run a draft, paused, or stopped loop.
    Start(OneArgs),
    /// Hold it after the iteration under way.
    Pause(OneArgs),
    /// Stop it now (an iteration still working is ended, not judged).
    Stop(OneArgs),
    /// A note the next iteration's prompt carries (empty: none).
    Note(NoteArgs),
    /// Change its stops, or replace its oracle (a new version) when any
    /// check is given.
    Edit(Box<EditArgs>),
    /// Forget a loop that is not mid-iteration (its worktree stays).
    Rm(OneArgs),
}

#[derive(Debug, clap::Args)]
struct OracleArgs {
    /// A deliverable check: ID=COMMAND, passing when COMMAND exits 0 in the
    /// loop's directory; shown to the agent. Repeatable.
    #[arg(long = "check", value_name = "ID=COMMAND", allow_hyphen_values = true)]
    checks: Vec<String>,
    /// A deliverable check the agent never sees (nor its result).
    #[arg(
        long = "held-out",
        value_name = "ID=COMMAND",
        allow_hyphen_values = true
    )]
    held_out: Vec<String>,
    /// A form check: shown apart, never counts toward done.
    #[arg(long = "form", value_name = "ID=COMMAND", allow_hyphen_values = true)]
    form: Vec<String>,
}

impl OracleArgs {
    fn checks(&self) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        for (list, kind, held_out) in [
            (&self.checks, "deliverable", false),
            (&self.held_out, "deliverable", true),
            (&self.form, "form", false),
        ] {
            for raw in list {
                let check = crate::loops::Oracle::parse_check(
                    raw,
                    crate::loops::CheckKind::parse(kind)?,
                    held_out,
                )?;
                out.push(serde_json::to_value(check).map_err(|e| e.to_string())?);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, clap::Args)]
struct StopArgs {
    /// Stop after this many iterations (default 12).
    #[arg(long, value_name = "N")]
    iterations: Option<u32>,
    /// Stop once it has used this many points of the weekly quota
    /// (default 25).
    #[arg(long, value_name = "PCT")]
    quota: Option<f64>,
    /// Stop after this many iterations in a row with nothing kept
    /// (default 3).
    #[arg(long, value_name = "N")]
    stall: Option<u32>,
    /// End an iteration's session after this long (default 60).
    #[arg(long, value_name = "MIN")]
    minutes: Option<u32>,
}

impl StopArgs {
    fn given(&self) -> bool {
        self.iterations.is_some()
            || self.quota.is_some()
            || self.stall.is_some()
            || self.minutes.is_some()
    }

    fn over(&self, base: &Value) -> Value {
        let pick = |given: Option<Value>, key: &str, default: Value| {
            given.unwrap_or_else(|| base.get(key).cloned().unwrap_or(default))
        };
        json!({
            "iterations": pick(self.iterations.map(Value::from), "iterations", json!(crate::loops::DEFAULT_ITERATIONS)),
            "quota_pct": pick(self.quota.map(Value::from), "quota_pct", json!(crate::loops::DEFAULT_QUOTA_PCT)),
            "stall": pick(self.stall.map(Value::from), "stall", json!(crate::loops::DEFAULT_STALL)),
            "minutes": pick(self.minutes.map(Value::from), "minutes", json!(crate::loops::DEFAULT_MINUTES)),
            "check_secs": base.get("check_secs").cloned().unwrap_or(json!(crate::loops::DEFAULT_CHECK_SECS)),
        })
    }
}

#[derive(Debug, clap::Args)]
struct NewArgs {
    /// Its name (letters, digits, - or _): it names its sessions and its
    /// worktree's branch, loop-NAME.
    name: String,
    /// What done looks like (`-`: read stdin).
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    goal: String,
    /// The workspace (id, unique id prefix, or name). Default: the one
    /// holding the current directory.
    #[arg(long, value_name = "W")]
    workspace: Option<String>,
    /// Which of its folders (0-based). Default: the one holding the current
    /// directory, else the first.
    #[arg(long, value_name = "N")]
    folder: Option<usize>,
    #[command(flatten)]
    oracle: OracleArgs,
    #[command(flatten)]
    stops: StopArgs,
    /// The agent each iteration runs: claude (default), codex or gemini.
    #[arg(long, value_name = "KIND")]
    kind: Option<String>,
    /// The agent's model (`claude --model`, `codex -m`, `agy --model`).
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// How hard the model thinks: Claude or Codex (low, medium, high,
    /// xhigh, max; Codex also ultra). Gemini's is in its model's name.
    #[arg(long, value_name = "LEVEL")]
    effort: Option<String>,
    /// Claude Code's --permission-mode or agy's mode for its iterations (no
    /// one answers a prompt mid-iteration; Codex's policy: `[agents.codex]`).
    #[arg(long, value_name = "MODE")]
    permission_mode: Option<String>,
    /// An account of the loop's agent (`fw hub account ls`).
    #[arg(long, value_name = "NAME")]
    account: Option<String>,
    /// Run it now.
    #[arg(long)]
    start: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct OutArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct OneArgs {
    /// The loop (id, unique id prefix, or name).
    r#loop: String,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct NoteArgs {
    /// The loop (id, unique id prefix, or name).
    r#loop: String,
    /// The note (`-`: read stdin; empty: clear it).
    text: String,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct EditArgs {
    /// The loop (id, unique id prefix, or name).
    r#loop: String,
    #[command(flatten)]
    oracle: OracleArgs,
    #[command(flatten)]
    stops: StopArgs,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn main(args: &LoopArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match run(args, out) {
        Ok(()) => 0,
        Err(message) => fail(err, &message),
    }
}

fn text_arg(raw: &str) -> Result<String, String> {
    if raw != "-" {
        return Ok(raw.to_owned());
    }
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read stdin: {e}"))?;
    Ok(text)
}

fn path_of(reference: &str) -> String {
    format!("/api/loops/{}", query_escape(reference))
}

fn run(args: &LoopArgs, out: &mut dyn Write) -> Result<(), String> {
    let (view, json_out) = match &args.command {
        LoopCommand::New(new) => {
            let checks = new.oracle.checks()?;
            if checks.is_empty() {
                return Err("a loop needs its oracle: at least one --check or --held-out".into());
            }
            let conn = Endpoint::resolve(&new.endpoint)?;
            let workspaces = conn.blocking_workspaces()?;
            let (workspace, folder) = match &new.workspace {
                Some(query) => (resolve(&workspaces, query, "workspace")?.clone(), None),
                None => {
                    let (id, folder) = crate::map_cli::here(&workspaces)?;
                    let found = workspaces
                        .iter()
                        .find(|w| str_field(w, "id") == id)
                        .cloned()
                        .unwrap_or_default();
                    (found, folder)
                }
            };
            let index = new.folder.or(folder).unwrap_or(0);
            let folder = workspace["folders"][index]["path"]
                .as_str()
                .ok_or_else(|| format!("workspace has no folder {index}"))?;
            let body = json!({
                "name": new.name,
                "goal": text_arg(&new.goal)?,
                "workspace_id": str_field(&workspace, "id"),
                "folder": folder,
                "kind": new.kind,
                "model": new.model,
                "effort": new.effort,
                "permission_mode": new.permission_mode,
                "account": new.account,
                "checks": checks,
                "stops": new.stops.over(&Value::Null),
                "start": new.start,
            });
            (
                conn.blocking_call("POST", "/api/loops", Some(&body))?,
                new.json,
            )
        }
        LoopCommand::Ls(ls) => {
            let conn = Endpoint::resolve(&ls.endpoint)?;
            let page = conn.blocking_call("GET", "/api/loops", None)?;
            if ls.json {
                print_json(out, &page);
            } else {
                print_list(out, page["loops"].as_array().map_or(&[][..], Vec::as_slice));
            }
            return Ok(());
        }
        LoopCommand::Show(one) => {
            let conn = Endpoint::resolve(&one.endpoint)?;
            (
                conn.blocking_call("GET", &path_of(&one.r#loop), None)?,
                one.json,
            )
        }
        LoopCommand::Start(one) | LoopCommand::Pause(one) | LoopCommand::Stop(one) => {
            let action = match &args.command {
                LoopCommand::Start(_) => "start",
                LoopCommand::Pause(_) => "pause",
                _ => "stop",
            };
            let conn = Endpoint::resolve(&one.endpoint)?;
            let path = format!("{}/{action}", path_of(&one.r#loop));
            (conn.blocking_call("POST", &path, None)?, one.json)
        }
        LoopCommand::Note(note) => {
            let conn = Endpoint::resolve(&note.endpoint)?;
            let body = json!({ "note": text_arg(&note.text)? });
            let path = format!("{}/note", path_of(&note.r#loop));
            (conn.blocking_call("PUT", &path, Some(&body))?, note.json)
        }
        LoopCommand::Edit(edit) => {
            let checks = edit.oracle.checks()?;
            if checks.is_empty() && !edit.stops.given() {
                return Err("nothing to change: give a stop or the new oracle's checks".into());
            }
            let conn = Endpoint::resolve(&edit.endpoint)?;
            let path = path_of(&edit.r#loop);
            let mut body = json!({});
            if edit.stops.given() {
                let now = conn.blocking_call("GET", &path, None)?;
                body["stops"] = edit.stops.over(&now["stops"]);
            }
            if !checks.is_empty() {
                body["checks"] = Value::from(checks);
            }
            (conn.blocking_call("PATCH", &path, Some(&body))?, edit.json)
        }
        LoopCommand::Rm(one) => {
            let conn = Endpoint::resolve(&one.endpoint)?;
            let removed = conn.blocking_call("DELETE", &path_of(&one.r#loop), None)?;
            if one.json {
                print_json(out, &removed);
            } else {
                let _ = writeln!(out, "removed loop {}", str_field(&removed, "name"));
            }
            return Ok(());
        }
    };
    if json_out {
        print_json(out, &view);
    } else {
        print_loop(out, &view);
    }
    Ok(())
}

fn progress(lp: &Value) -> String {
    let ran = lp["iterations"].as_array().map_or(0, Vec::len);
    let at = lp["current"]["n"].as_u64().map_or(ran, |n| n as usize);
    format!(
        "it {at}/{}",
        lp["stops"]["iterations"].as_u64().unwrap_or(0)
    )
}

fn deliverables(lp: &Value) -> usize {
    lp["oracle"]["checks"].as_array().map_or(0, |c| {
        c.iter().filter(|c| c["kind"] == "deliverable").count()
    })
}

fn print_list(out: &mut dyn Write, loops: &[Value]) {
    if loops.is_empty() {
        let _ = writeln!(
            out,
            "no loops (fw hub loop new NAME --goal TEXT --check ID=CMD)"
        );
        return;
    }
    for lp in loops {
        let _ = writeln!(
            out,
            "{:<20} {:<8} {:<9} {} of {} delivered  {}",
            str_field(lp, "name"),
            str_field(lp, "state"),
            progress(lp),
            lp["best"].as_u64().unwrap_or(0),
            deliverables(lp),
            lp["stop_reason"].as_str().unwrap_or("")
        );
    }
}

fn print_loop(out: &mut dyn Write, lp: &Value) {
    let _ = writeln!(
        out,
        "loop {} ({}): {}, {} of {} deliverables, oracle v{}",
        str_field(lp, "name"),
        str_field(lp, "state"),
        progress(lp),
        lp["best"].as_u64().unwrap_or(0),
        deliverables(lp),
        lp["oracle"]["version"].as_u64().unwrap_or(1)
    );
    let _ = writeln!(
        out,
        "goal: {}",
        str_field(lp, "goal").lines().next().unwrap_or("")
    );
    if let Some(reason) = lp["stop_reason"].as_str() {
        let _ = writeln!(out, "stopped: {reason}");
    }
    let stops = &lp["stops"];
    let _ = writeln!(
        out,
        "stops: {} iterations, {}% weekly quota, stall {}, {} min each",
        stops["iterations"], stops["quota_pct"], stops["stall"], stops["minutes"]
    );
    if let Some(dir) = lp["worktree"]["path"].as_str() {
        let _ = writeln!(out, "worktree: {dir}");
    }
    for row in lp["iterations"].as_array().map_or(&[][..], Vec::as_slice) {
        let checks: Vec<String> = row["results"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|r| {
                format!(
                    "{}:{}",
                    str_field(r, "id"),
                    if r["passed"] == true { "pass" } else { "FAIL" }
                )
            })
            .collect();
        let receipts = &row["receipts"];
        let _ = writeln!(
            out,
            "  it {:<3} {:<9} {}  [{}]  {} calls, {} fetched, {} edited{}",
            row["n"],
            str_field(row, "outcome"),
            str_field(row, "why"),
            checks.join(" "),
            receipts["calls"].as_u64().unwrap_or(0),
            receipts["fetched"].as_array().map_or(0, Vec::len),
            receipts["edited"].as_array().map_or(0, Vec::len),
            row["cost_usd"]
                .as_f64()
                .map(|c| {
                    let about = if row["cost_estimated"] == true {
                        "~"
                    } else {
                        ""
                    };
                    format!(", {about}${c:.2}")
                })
                .unwrap_or_default()
        );
    }
    if let Some(cur) = lp.get("current").filter(|c| !c.is_null()) {
        let _ = writeln!(
            out,
            "  it {:<3} {:<9} session {}",
            cur["n"],
            str_field(cur, "phase"),
            str_field(cur, "session_name")
        );
    }
    if let Some(note) = lp["note"].as_str() {
        let _ = writeln!(out, "note for the next iteration: {note}");
    }
}
