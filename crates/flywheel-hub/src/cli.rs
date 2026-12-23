use crate::auth::{LOGIN_CODE_TTL, Token};
use crate::endpoint::Endpoint;
use crate::flywheel::{FlywheelMonitor, MonitorTiming};
use crate::hub::{Hub, HubError, HubOptions, RestoreOutcome};
use crate::notify::{Notifier, NotifyConfig};
use crate::paths::default_state_dir;
use crate::remote::{
    LoginTarget, RuntimeInfo, Served, Tailscale, detect_tailscale, interface_addresses,
    login_targets_served, normalize_public_url, qr_lines, tailscale_program,
};
use crate::server::{ServerOptions, code_login_url, serve_gated};
use crate::{browser, lifecycle, script};
use chrono::{SecondsFormat, Utc};
use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod login;
mod serve;
#[allow(clippy::wildcard_imports)]
pub(crate) use login::*;
use serve::*;

const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

pub const DEFAULT_PORT: u16 = 7420;

#[derive(Debug, Parser)]
#[command(
    name = "fw hub",
    about = "The flywheel hub: a web workspace of server-owned agent terminals"
)]
struct HubCli {
    #[command(subcommand)]
    command: HubCommand,
}

#[derive(Debug, Subcommand)]
enum HubCommand {
    /// Run the hub server in the foreground and print the login URLs.
    Serve(ServeArgs),
    /// Start the hub detached (output to the state dir's rotating
    /// hub.log); returns once it is serving and prints the login URLs.
    Start(lifecycle::StartArgs),
    /// Stop the running hub gracefully; its running sessions are recorded
    /// stopped and come back on the next start. Exit code 3 when no hub
    /// runs.
    Stop(lifecycle::StopArgs),
    /// Replace the running hub with a new process (binary) without ending
    /// any session: a live handoff of every terminal, its screen, and its
    /// state. Exit codes: 0 handed off (or restarted with
    /// --allow-restart), 1 failed (the hub carries on or was rolled back),
    /// 3 no hub running, 4 refused as incompatible (nothing changed), 5
    /// busy (nothing changed; retry).
    #[cfg(unix)]
    Upgrade(crate::upgrade::UpgradeArgs),
    /// Is the hub running: pid, uptime, URL, workspace and session counts.
    /// Exit code 0 running, 3 not running, 1 running but unreachable.
    Status(lifecycle::StatusArgs),
    /// Print the detached hub's log (hub.log), optionally following it.
    Logs(lifecycle::LogsArgs),
    /// Write a systemd --user unit (Type=notify) that runs the hub
    /// (printed; not enabled).
    InstallService(lifecycle::InstallServiceArgs),
    /// List workspaces and their sessions with state.
    Ls(script::LsArgs),
    /// Open a session in a workspace; prints its id. Agents take a first
    /// prompt, model, and permission options, or a saved --template.
    New(script::NewArgs),
    /// A folder's past Claude Code, Codex or Gemini conversations, newest first:
    /// `new --resume ID` (or `--continue`) picks one up.
    Conversations(script::ConversationsArgs),
    /// Accounts beside each CLI's own login (Claude tokens, Codex logins) a
    /// session can launch with instead: ls, add, check, rm.
    Account(crate::account_cli::AccountArgs),
    /// The models each agent's CLI offers now, with their effort levels:
    /// what `new --model` and `--effort` can name.
    Models(crate::models_cli::ModelsArgs),
    /// A workspace's launch templates: ls, save, rm.
    Template(crate::template_cli::TemplateArgs),
    /// Type text into a session (pasted, bracketed-paste aware).
    Send(script::SendArgs),
    /// Print a session's screen text.
    Read(script::ReadArgs),
    /// Why a session shows its status: what set it (hook, detection
    /// manifest rule, heuristic), the rule its live screen matches now
    /// with the evidence lines, and every rule tried. --file explains a
    /// saved screen against this machine's manifests (no hub needed).
    Explain(crate::detect::explain::ExplainArgs),
    /// Wait until a session is done, blocked, idle, working, or has
    /// exited. Exit code 0 met, 124 --timeout, 1 error.
    Wait(crate::wait::WaitArgs),
    /// Attach this terminal to a session (a picker without SESSION):
    /// raw passthrough, prefix C-b then d detach, s switch, t status bar.
    Attach(crate::attach::AttachArgs),
    /// Hang up a session's processes (the record stays, as exited).
    Kill(script::KillArgs),
    /// Close a session: its checklist (--dry-run: branch merged?,
    /// uncommitted and untracked files, build size, who else works
    /// there), or its end at rest with cleanups that lose nothing
    /// (--remove-worktree, --clean-build) and its final report kept.
    Close(crate::close_cli::CloseArgs),
    /// Worktrees made outside the hub: adopt one (tracked as if a session
    /// had made it), ls them (--untracked: those nothing tracks), close one.
    Change(crate::change_cli::ChangeArgs),
    /// Start an ended or stopped session again in place (same id, name,
    /// command, and folder; a fresh terminal); --all relaunches every agent
    /// session at its next safe point (--update: their CLIs first).
    Relaunch(script::RelaunchArgs),
    /// Continue an agent session's work in a new session (same directory,
    /// worktree, model, and account), linked to it: from a handoff its
    /// agent proposed (--handoff, default the only one pending), or
    /// --prompt. Prints the new session's id.
    Continue(script::ContinueArgs),
    /// Whether an agent session may start agent sessions (its
    /// start_session tool, `fw hub new` inside it): show its setting and
    /// the starts waiting on you, set it (--policy), or start or decline
    /// one.
    Starts(script::StartsArgs),
    /// The ends an agent session asked for that wait on you (end_session,
    /// replace_session on a session it does not own), and its own end in
    /// progress: approve or decline one, or cancel the end.
    Ends(script::EndsArgs),
    /// Import VS Code multi-root workspace files (*.code-workspace, JSONC)
    /// as workspaces: their folders (git repos or plain directories) and
    /// folder names; missing and non-local (remote) folders are reported
    /// and skipped.
    Import(script::ImportArgs),
    /// Open the running hub in a browser on this machine, signed in with
    /// a fresh one-time code (also printed). The code goes through a
    /// private (0600) redirect page, never the opener's argv; the opener
    /// is $BROWSER, else wslview, `cmd.exe /c start`, xdg-open, or open.
    Open(browser::OpenArgs),
    /// Print one-time login URLs for the running hub (loopback, LAN,
    /// tailnet, public), each with a fresh code, optionally as a QR code
    /// for a phone. The long-lived token is never shown.
    Url(UrlArgs),
    /// Print the hub's access token (created on first use), or rotate it.
    Token(TokenArgs),
    /// Built-in https (`serve --tls auto`): `tls ca` prints the local CA's
    /// fingerprint and constraints (and writes its certificate), `tls
    /// rotate` replaces it.
    Tls(crate::tls_cli::TlsArgs),
    /// Report an agent session's status to its hub (run by the agent's
    /// hooks inside a hub session; reads FLYWHEEL_HUB_SESSION,
    /// FLYWHEEL_HUB_REPORT_SOCKET, FLYWHEEL_HUB_REPORT_SECRET). A failure
    /// exits 1, never 2 (which would stop a Claude Code Stop hook). With
    /// --event statusline it prints Claude Code's status line (--chain's
    /// output, or a default) and exits 0.
    Report(ReportArgs),
    /// Whom this agent session answers to, as the hub's record says now
    /// (run inside a hub session; its helper agents share the answer):
    /// prints `top-level` (exit 0) or `worker: answers to NAME (id ID)`
    /// (exit 1); exit 3 when the hub does not answer, 4 outside a hub
    /// session. A full test gate refuses on anything but 0.
    Role(RoleArgs),
    /// Print the code blocks an agent session suggested, exactly as
    /// written (shell commands unless --all), newest first; or copy the
    /// newest with OSC 52.
    Commands(crate::commands_cli::CommandsArgs),
    /// Full-text search across sessions: every terminal's scrollback and
    /// screen, agent transcripts (prompts, replies, tool calls), and
    /// suggested commands; hits grouped by session, newest first. Exit 0
    /// with hits, 1 with none.
    Search(crate::search_cli::SearchArgs),
    /// What happened while you were away: turns finished, agents blocked
    /// now, fan-outs graded, commands suggested, cost; then the activity
    /// timeline (this hub and its machines), newest first.
    Activity(crate::activity_cli::ActivityArgs),
    /// The hub's event log: every telemetry, label, and hub event (status
    /// changes, reviews, PRs, queues, decisions, ...) in one ordered
    /// stream, filtered by session, workspace, state, label, or kind, read
    /// from a cursor; --follow keeps reading. A collector's is the fleet's.
    Tail(crate::tail_cli::TailArgs),
    /// The fleet board: every agent session's status, what it is doing,
    /// its progress (the plan it declared, else what was observed),
    /// context window, and cost, most urgent first; with SESSION, that
    /// session's plan and its turns with their subagents.
    Fleet(crate::fleet_cli::FleetArgs),
    /// The living map of a workspace's repo: its components by layer,
    /// derived from the code at HEAD (packages and their top-level
    /// modules, the imports between them), the work in flight on each
    /// (session, witnessed stage), import cycles, and components two
    /// sessions change at once; --replay N derives it at each of the last
    /// N commits.
    Map(crate::map_cli::MapArgs),
    /// How fast changes land on a workspace repo's default branch and
    /// whether they stay in: first-parent landings by Conventional Commit
    /// type, features a later fix reworked (blame of the lines it changed),
    /// escaped (a fix more than 24h after) or fixed within 24h, by week;
    /// the enforced-rule staircase (rulings linked to a check, by day); the
    /// share of spend (USD, sessions in the folder) verifying (reviewer
    /// sessions, spend after test, lint, gate, or review calls), by week;
    /// and a scorecard of the last 7 days vs the 7 before (landings,
    /// escaped fixes, gate time and wait, first-round review pass, cost per
    /// landing) marking each regression with n of 3 or more.
    Velocity(crate::velocity_cli::VelocityArgs),
    /// Every agent session that waits on you, most urgent first: harness
    /// dialogs (blocked), then turns that ended asking for an answer, a
    /// decision, or a command only you can run (asking), each with what
    /// it asks and how to answer; then this hub's pending handoffs.
    Inbox(crate::fleet_cli::InboxArgs),
    /// What waits on you, grouped by kind (needs_input,
    /// awaiting_approval, permission, gate, spec) and cause; `--answer` answers
    /// holds or whole groups at once, `--except` leaves some out or
    /// answers them their own way.
    Holds(crate::holds_cli::HoldsArgs),
    /// Needs you, one item at a time: every open ask with its typed
    /// questions (type, options, the recommended one), approvals, and
    /// other holds; `needs answer N` answers one, on a terminal one
    /// question at a time, in scripts by flag.
    Needs(crate::needs_cli::NeedsArgs),
    /// Every hold's answer, kept: the question, the agent's
    /// recommendation, the answer, who gave it, when, for which session.
    Decisions(crate::holds_cli::DecisionsArgs),
    /// The operator's rulings each session holds, one line each (session,
    /// id, topic, what enforces it, age), and how many no check enforces;
    /// `--unenforced` lists only those, the debt to turn into checks.
    Rulings(crate::rulings_cli::RulingsArgs),
    /// Report runs the hub did not start (`claude -p`, Agent SDK runs, a
    /// session in a plain terminal): `capture install` adds user-level
    /// hooks to Claude Code's settings, `capture uninstall` removes them,
    /// `capture status` says where they report.
    Capture(crate::capture_cli::CaptureArgs),
    /// Where time and money went: per project (sessions, tool time,
    /// failures, cost), tool time by command, time spent waiting, what
    /// keeps failing, files written again and again, and what re-reading
    /// context cost each session.
    Insights(crate::insights_cli::InsightsArgs),
    /// The digest since the last one (or --since): per workspace, turns
    /// finished, agents blocked, fan-outs graded, PRs, autopilot, queue
    /// stalls, spend, and the top items that need you; previewed, or sent
    /// now with --send. Scheduled ones: hub.toml [digest].
    Digest(crate::digest_cli::DigestArgs),
    /// A session's git work: its branch against its base (commits,
    /// changed files with +/- counts), and staged, unstaged, and untracked
    /// changes apart; --diff PATH prints one file's diff.
    Review(crate::review_cli::ReviewArgs),
    /// Hand part of one session to another agent session (here or on a
    /// machine) as one prompt under a provenance header (`From <session>
    /// on <branch>: ...`): a selection (--selection-file), its branch
    /// diff (--diff), a suggested command (--last-command, --command), what
    /// its terminal printed last (--output), or a transcript message
    /// (--message); pasted, then Enter. Capped, with a truncation notice.
    Handoff(crate::agent_handoff_cli::HandoffArgs),
    /// Ask an agent of the other kind (Claude work goes to Codex, any
    /// other to Claude; hub.toml review.reviewer) to review a session's branch read-only, in its
    /// worktree (launched, or the paired reviewer asked again);
    /// --findings prints its answer, --send-findings pastes it into the
    /// author.
    AskReview(crate::agent_handoff_cli::AskReviewArgs),
    /// Prompt queues: prompts typed into an agent session one at a time,
    /// each once the agent is done (never while it is blocked, someone
    /// types into it, or a grading or review uses it): add, ls, rm,
    /// clear, move, pause, resume.
    Queue(crate::queue_cli::QueueArgs),
    /// Send one prompt to several agent sessions (and workspaces: each of
    /// their agents): typed in now where the agent is at rest, else queued
    /// for it (never while it is blocked or typed into); prints each
    /// target's result (sent, queued, refused and why). Exit 1 when any
    /// was refused.
    Broadcast(crate::broadcast_cli::BroadcastArgs),
    /// A session's labels (key=value, one value per key): printed, or set
    /// and removed; --if VALUE / --if-unset change only when the key holds
    /// that value / none (exit 1 otherwise). fw.* keys are the hub's.
    Label(crate::label_cli::LabelArgs),
    /// Watches: when an event in the hub's log matches a filter (`children
    /// state=done|blocked|failed`), a prompt is queued into an agent
    /// session (bursts coalesced into one): add, ls, rm.
    Watch(crate::watch_cli::WatchArgs),
    /// Loops: a goal the hub pursues in iterations it drives (a fresh
    /// session each, in the loop's own worktree), judged by an oracle with
    /// held-out checks, kept or reverted, until a stop: new, ls, show,
    /// start, pause, stop, note, edit, rm.
    Loop(crate::loop_cli::LoopArgs),
    /// Leases on named resources (cpu:test-suite, node:x:heavy): acquire
    /// (shared or exclusive, waiting in a fair line), run a command
    /// holding one, release, ls, break (operator).
    Lease(crate::lease_cli::LeaseArgs),
    /// The build budget: the compile pool every session shares (slots in
    /// use, which sessions hold them), the machine's CPU, I/O wait,
    /// memory, swap, and disks, what bounds it, and other hubs' last
    /// samples.
    Budget(crate::budget_cli::BudgetArgs),
    /// The build sweep: delete rebuildable dirs nobody uses: worktrees'
    /// target/ (merged and idle, or stale), build caches, ended sessions'
    /// build output in their artifacts, idle eval cache target/validate
    /// trees; never paperwork; also removes clean, merged worktrees no
    /// session or process uses once idle (build_sweep.worktree_idle);
    /// --dry-run lists them and why each other one is kept; --keep PATH
    /// marks one kept.
    Sweep(crate::sweep_cli::SweepArgs),
    /// Sessions' artifacts dirs, which the hub never deletes on its own
    /// (the build sweep takes only ended sessions' build output): ls
    /// (sizes, largest first, scratch share, live or removed), rm (an
    /// operator's explicit delete; a live session's only --scratch).
    Artifacts(crate::artifacts_cli::ArtifactsArgs),
    /// Review records: record a verdict on BASE..HEAD, ls them (by repo
    /// or commit), check that a range is covered by READY reviews (exit 1
    /// when not), retract one (operator).
    Verdict(crate::verdict_cli::VerdictArgs),
    /// A session's pull request: state, review decision, mergeability,
    /// and CI checks (from gh, cached by the hub); log prints a failing
    /// check's log, fix-ci asks the agent to fix it (queued while it
    /// works), rerun, ready, and merge act on GitHub after printing what
    /// runs.
    Pr(crate::pr_cli::PrArgs),
    /// A flywheel folder's autopilot (intake daemon): status, start (`fw
    /// autopilot` in a hub session), stop, pause, resume, and approve /
    /// deny the manual gates its work waits on (`fw approve` / `fw
    /// reject`, pinned to the gate shown).
    Autopilot(crate::autopilot_cli::AutopilotArgs),
    /// Run `fw worker` in a new hub shell session in an adopted folder, on
    /// the agent, model and account you choose.
    Worker(crate::autopilot_cli::WorkerArgs),
    /// Fast-forward a worktree session's base onto its branch in the main
    /// checkout (git merge --ff-only), after printing exactly what runs.
    /// Refused when the main checkout is not on the base or has
    /// uncommitted changes, or the branch is not a fast-forward (--rebase
    /// rebases it onto the base first).
    Merge(crate::review_cli::MergeArgs),
    /// Verified fan-out: one prompt to 2-6 agents in sibling worktrees cut
    /// from one commit, graded by commands the hub runs out of band;
    /// ranked board, pick the winner (merged into the base), clean up.
    Fanout(crate::fanout_cli::FanoutArgs),
    /// Other hubs shown and proxied by this one: add, ls, rm, test.
    /// The session-scripting verbs (ls, new, send, ..., merge, open,
    /// fanout) take --machine NAME to reach one; url, share and record do
    /// not.
    Machine(crate::machine_cli::MachineArgs),
    /// Credentials other hubs hold to reach this one: issue, ls, revoke.
    Peer(crate::machine_cli::PeerArgs),
    /// <state-dir>/hub.toml: check validates it, show prints the settings
    /// in force and where each came from (flag, file, default).
    Config(crate::config_cli::ConfigArgs),
    /// Agent permission rules for a folder or session: show every Claude
    /// Code and Codex source with where each rule comes from, allow a
    /// narrow rule (previewed, confirmed, dangerous ones typed back),
    /// suggest rules for the prompts a repo blocks on most, set Codex's
    /// trust and approval settings.
    Perms(crate::perms_cli::PermsArgs),
    /// Local plugins (<state-dir>/plugins/<name>/plugin.toml) run on hub
    /// events and as palette actions: ls, enable, disable, logs.
    Plugin(crate::plugin_cli::PluginArgs),
    /// A read-only live view link to a session (expiring, revocable):
    /// whoever opens it watches that terminal -- everything it shows --
    /// and cannot type. `share ls`, `share revoke ID|NAME|--all`.
    Share(crate::share_cli::ShareArgs),
    /// Record a session to an asciinema v2 .cast file (start, stop), and
    /// list, download (get), and delete recordings.
    Record(crate::share_cli::RecordArgs),
    /// Check this machine for the hub: fw/flywheel on PATH (a stale or
    /// foreign `fw` shadowing this one), claude/codex/agy and the status
    /// hooks, state dir permissions, config files, the port, tailscale,
    /// the browser opener, systemd --user, the clock, and disk space; each
    /// finding with a fix. Read-only. Exit 0 nothing failed, 1 otherwise.
    Doctor(crate::doctor::DoctorArgs),
    /// Drive a hub in a persistent headless browser by stable handles and
    /// capture evidence: launch (isolated hub + Chromium), doctor, open,
    /// click, type, press, wait, snapshot, screenshot, viewport, eval,
    /// stop.
    Drive(crate::drive_cli::DriveArgs),
}

#[derive(Debug, clap::Args)]
#[command(mut_arg("machine", |arg| arg.hide(true)))]
struct UrlArgs {
    /// Also draw the most remote-friendly URL as a QR code.
    #[arg(long)]
    qr: bool,
    #[command(flatten)]
    endpoint: crate::endpoint::EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct TokenArgs {
    /// Replace the token with a fresh one. A running hub switches at once:
    /// every browser login, one-time code, and open terminal connection of
    /// the old token stops working. Prints nothing; `fw hub token` shows
    /// the new one.
    #[arg(long)]
    rotate: bool,
    #[command(flatten)]
    state: StateDirArg,
}

#[derive(Debug, Clone, clap::Args)]
struct ReportArgs {
    /// The agent sending it.
    #[arg(long, value_parser = crate::agent::agent_parser())]
    source: String,
    /// The agent's event (a Claude Code hook event, or `notify`).
    #[arg(long)]
    event: String,
    /// Event qualifier (a Claude Code notification type).
    #[arg(long)]
    detail: Option<String>,
    /// Read the event's JSON payload from stdin (Claude Code and agy hooks).
    #[arg(long)]
    stdin: bool,
    /// With `--event statusline`: the user's own status line command,
    /// run with the same input for the line that is shown.
    #[arg(long, value_name = "COMMAND")]
    chain: Option<String>,
    /// With Claude Code's or agy's `PreToolUse`: answer the call as a
    /// read-only session working in this folder would (reads pass, writes
    /// are refused).
    #[arg(long, value_name = "DIR")]
    read_only: Option<std::path::PathBuf>,
    /// The event's JSON payload (Codex passes it as the last argument).
    payload: Option<String>,
}

#[derive(Debug, clap::Args)]
struct RoleArgs {
    /// Print the answer as JSON (`{"role":"top-level"}`, `{"role":
    /// "worker","lead":ID,"name":NAME}`, `{"role":"unknown","error":..}`).
    #[arg(long)]
    json: bool,
}

pub const ROLE_TOP_LEVEL: i32 = 0;
pub const ROLE_WORKER: i32 = 1;
pub const ROLE_HUB_UNREACHABLE: i32 = 3;
pub const ROLE_NOT_A_SESSION: i32 = 4;

pub fn role_main(
    json: bool,
    var: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let unknown = |out: &mut dyn Write, err: &mut dyn Write, code: i32, why: String| {
        if json {
            let _ = writeln!(
                out,
                "{}",
                serde_json::json!({ "role": "unknown", "error": why })
            );
        }
        let _ = writeln!(err, "fw hub role: {why}");
        code
    };
    let vars = [
        crate::report::SESSION_ENV,
        crate::report::SOCKET_ENV,
        crate::report::SECRET_ENV,
    ]
    .map(|name| var(name).filter(|v| !v.is_empty()).ok_or(name));
    let [session, socket, secret] = match vars {
        [Ok(a), Ok(b), Ok(c)] => [a, b, c],
        [a, b, c] => {
            let missing = [a, b, c].into_iter().find_map(Result::err).unwrap_or("");
            return unknown(
                out,
                err,
                ROLE_NOT_A_SESSION,
                format!("{missing} is not set: not running inside a hub agent session"),
            );
        }
    };
    let question = crate::report::Report {
        session,
        secret,
        source: "fw".to_owned(),
        event: crate::report::ROLE_EVENT.to_owned(),
        detail: None,
        payload: None,
    };
    let answer = crate::report::send(Path::new(&socket), &question)
        .map_err(|e| format!("the hub did not answer ({e}): the role is unknown"))
        .and_then(|context| {
            let context = context.ok_or("the hub sent no role (an older hub?)")?;
            serde_json::from_str::<crate::hub::Role>(&context)
                .map_err(|e| format!("the hub's answer does not read: {e}"))
        });
    let role = match answer {
        Ok(role) => role,
        Err(why) => return unknown(out, err, ROLE_HUB_UNREACHABLE, why),
    };
    if json {
        let _ = writeln!(out, "{}", serde_json::to_string(&role).unwrap_or_default());
    }
    match role {
        crate::hub::Role::TopLevel => {
            if !json {
                let _ = writeln!(out, "top-level");
            }
            ROLE_TOP_LEVEL
        }
        crate::hub::Role::Worker { lead, name } => {
            if !json {
                let _ = match name {
                    Some(name) => writeln!(out, "worker: answers to {name} (id {lead})"),
                    None => writeln!(out, "worker: answers to a removed session (id {lead})"),
                };
            }
            ROLE_WORKER
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct StateDirArg {
    /// State directory [default: $FLYWHEEL_HOME/hub, i.e.
    /// ~/.flywheel/hub].
    #[arg(long, value_name = "DIR")]
    pub(crate) state_dir: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    #[command(flatten)]
    hub: HubArgs,
    /// Run detached: send stdout and stderr to this rotating log file and
    /// print no login codes into it (`fw hub start` passes it).
    #[arg(long, value_name = "PATH", hide = true)]
    log_file: Option<PathBuf>,
    /// Print no one-time login code (its output is a log or journal);
    /// `fw hub url` mints one (`install-service` passes it).
    #[arg(long, hide = true)]
    no_login_code: bool,
    /// Take over from the hub running for this state dir without ending
    /// its sessions (live handoff; `fw hub upgrade` runs this). Its
    /// listening socket is kept, so --bind/--port are ignored.
    #[arg(long)]
    handoff: bool,
    /// With --handoff: how long the old hub may stay frozen waiting for
    /// each step of this one, in seconds (`fw hub upgrade --timeout`).
    #[arg(long, value_name = "SECS", hide = true, requires = "handoff")]
    handoff_timeout: Option<u64>,
    /// With --handoff: how the agent sessions taken over are relaunched
    /// (`fw hub upgrade --relaunch`).
    #[arg(long, value_name = "MODE", hide = true, requires = "handoff", value_parser = crate::state::RelaunchMode::parse)]
    relaunch: Option<crate::state::RelaunchMode>,
}

/// How the hub serves: shared by `serve`, `start`, and `install-service`.
#[derive(Debug, Clone, clap::Args)]
pub(crate) struct HubArgs {
    /// Address to listen on [default: 127.0.0.1, or hub.toml
    /// server.bind]. Anything but loopback exposes shells to the network:
    /// prefer `tailscale serve` for remote access.
    #[arg(long)]
    bind: Option<IpAddr>,
    /// Port to listen on (0 picks a free port) [default: 7420, or hub.toml
    /// server.port].
    #[arg(long)]
    port: Option<u16>,
    /// Extra browser origin to accept (e.g. https://box.tailnet.ts.net);
    /// repeatable. Same-origin is always accepted.
    #[arg(long = "allow-origin", value_name = "ORIGIN")]
    allow_origins: Vec<String>,
    /// A URL browsers reach this hub at through a proxy (e.g.
    /// https://box.tailnet.ts.net); repeatable. Accepted as an origin,
    /// listed first by `fw hub url`, and given `Secure` cookies when
    /// https. `tailscale serve` URLs proxying to this port are detected
    /// automatically.
    #[arg(long = "public-url", value_name = "URL")]
    public_urls: Vec<String>,
    /// Address of a reverse proxy on another machine whose
    /// X-Forwarded-For/-Host/-Proto are believed (as a local proxy's
    /// always are), so clients behind it are rate-limited by their own
    /// address; repeatable.
    #[arg(long = "trusted-proxy", value_name = "IP")]
    trusted_proxies: Vec<IpAddr>,
    /// Built-in https on the same port: `auto` (a local CA, name-constrained
    /// to this hub's names and addresses, signs short-lived certificates;
    /// phones install it from http://<lan-address>:<port>/ca), `off`, or
    /// `CERT,KEY` (PEM files you supply) [default: off, or hub.toml
    /// server.tls]. Plain http from the network is then redirected to
    /// https, except /ca; loopback keeps http.
    #[arg(long, value_name = "auto|off|CERT,KEY", value_parser = parse_tls_mode)]
    tls: Option<crate::tls::TlsMode>,
    /// An extra name for the local CA and its certificate: a private DNS
    /// name (under .local, .lan, .home.arpa, .internal, .localhost, or
    /// <tailnet>.ts.net), a private IP address, or a private IP network the
    /// CA may sign for (e.g. 192.168.0.0/16, so a new DHCP lease is
    /// covered); repeatable. Names added after the CA was made need `fw hub
    /// tls rotate`.
    #[arg(long = "tls-name", value_name = "NAME", value_parser = crate::tls::parse_name)]
    tls_names: Vec<crate::tls::NameSpec>,
    /// Allow this public --tls-name (a domain or address you own): every
    /// device that installs the CA then trusts this machine's CA key for
    /// it; `fw hub tls ca` and /ca say so. Repeatable, one per name.
    #[arg(long = "tls-allow-public-name", value_name = "NAME", value_parser = crate::tls::parse_name)]
    tls_public_names: Vec<crate::tls::NameSpec>,
    /// Per-session scrollback kept by the server's terminal emulator, in
    /// lines (capped at 1M cells, so wide terminals keep fewer)
    /// [default: 5000, or hub.toml sessions.scrollback_lines].
    #[arg(long, value_name = "LINES")]
    scrollback_lines: Option<usize>,
    /// Do not restore the sessions the last clean shutdown stopped: they
    /// stay stopped, on later starts too, until relaunched (`fw hub
    /// relaunch` or the UI).
    #[arg(long)]
    no_restore: bool,
    /// Restore agent sessions as fresh shells instead of resuming their
    /// conversations (Claude Code `--resume`, `codex resume`, `agy --conversation`).
    #[arg(long)]
    no_agent_resume: bool,
    /// Turn off the Flywheel panel (verified-loop status for the
    /// flywheel-adopted folders of your workspaces).
    #[arg(long)]
    no_flywheel: bool,
    /// Where the web UI's "Import VS Code workspace" looks for
    /// *.code-workspace files (3 levels deep) [default: ~/code].
    #[arg(long, value_name = "DIR")]
    import_root: Option<PathBuf>,
    /// Push a notification to this ntfy-compatible URL (e.g.
    /// https://ntfy.sh/<topic>) when an agent becomes blocked or finishes
    /// a turn nobody has seen; overrides `url` in <state-dir>/notify.toml.
    #[arg(long, value_name = "URL")]
    notify_url: Option<String>,
    /// Prefix of the branches session worktrees are cut on
    /// (`<prefix><task>`, e.g. `agent/`) [default: none].
    #[arg(long, value_name = "PREFIX", value_parser = parse_branch_prefix)]
    worktree_branch_prefix: Option<String>,
    /// Size a recording part reaches before it rotates to the next, e.g.
    /// 64MiB (64KiB to 4GiB) [default: 64MiB, or hub.toml
    /// recordings.part_cap].
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    record_part_cap: Option<u64>,
    /// Size of the recordings directory past which the oldest finished
    /// recordings are deleted, e.g. 1GiB [default: 1GiB, or hub.toml
    /// recordings.dir_cap].
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    record_dir_cap: Option<u64>,
    /// Expiry of a share link that names none, e.g. 1h [default: 1h, or
    /// hub.toml shares.default_expiry].
    #[arg(long, value_name = "DURATION", value_parser = crate::share::parse_ttl)]
    share_default_expiry: Option<Duration>,
    /// Longest expiry a share link may have, e.g. 1d (60s to 30d)
    /// [default: 30d, or hub.toml shares.max_expiry].
    #[arg(long, value_name = "DURATION", value_parser = crate::share::parse_ttl)]
    share_max_expiry: Option<Duration>,
    /// Days a browser login lasts after its last use; each use renews it
    /// (1 to 365) [default: 30, or hub.toml server.login_days].
    #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..=365))]
    login_days: Option<u32>,
    #[command(flatten)]
    pub(crate) state: StateDirArg,
}

fn parse_tls_mode(raw: &str) -> Result<crate::tls::TlsMode, String> {
    Ok(match crate::tls::parse_mode(raw)? {
        crate::tls::TlsMode::Files { cert, key } => crate::tls::TlsMode::Files {
            cert: std::path::absolute(&cert).unwrap_or(cert),
            key: std::path::absolute(&key).unwrap_or(key),
        },
        mode => mode,
    })
}

fn parse_branch_prefix(raw: &str) -> Result<String, String> {
    crate::git::validate_prefix(raw)
}

fn parse_size(raw: &str) -> Result<u64, String> {
    crate::record::parse_size(raw)
}

impl HubArgs {
    pub(crate) fn to_argv(&self, state_dir: &Path) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(bind) = self.bind {
            argv.extend(["--bind".to_owned(), bind.to_string()]);
        }
        if let Some(port) = self.port {
            argv.extend(["--port".to_owned(), port.to_string()]);
        }
        for origin in &self.allow_origins {
            argv.extend(["--allow-origin".to_owned(), origin.clone()]);
        }
        for url in &self.public_urls {
            argv.extend(["--public-url".to_owned(), url.clone()]);
        }
        for proxy in &self.trusted_proxies {
            argv.extend(["--trusted-proxy".to_owned(), proxy.to_string()]);
        }
        if let Some(mode) = &self.tls {
            argv.extend(["--tls".to_owned(), mode.to_string()]);
        }
        for name in &self.tls_names {
            argv.extend(["--tls-name".to_owned(), name.to_string()]);
        }
        for name in &self.tls_public_names {
            argv.extend(["--tls-allow-public-name".to_owned(), name.to_string()]);
        }
        if let Some(lines) = self.scrollback_lines {
            argv.extend(["--scrollback-lines".to_owned(), lines.to_string()]);
        }
        if self.no_restore {
            argv.push("--no-restore".to_owned());
        }
        if self.no_agent_resume {
            argv.push("--no-agent-resume".to_owned());
        }
        if self.no_flywheel {
            argv.push("--no-flywheel".to_owned());
        }
        if let Some(root) = &self.import_root {
            let root = std::path::absolute(root).unwrap_or_else(|_| root.clone());
            argv.extend([
                "--import-root".to_owned(),
                root.to_string_lossy().into_owned(),
            ]);
        }
        if let Some(url) = &self.notify_url {
            argv.extend(["--notify-url".to_owned(), url.clone()]);
        }
        if let Some(prefix) = &self.worktree_branch_prefix {
            argv.extend(["--worktree-branch-prefix".to_owned(), prefix.clone()]);
        }
        if let Some(bytes) = self.record_part_cap {
            argv.extend(["--record-part-cap".to_owned(), bytes.to_string()]);
        }
        if let Some(bytes) = self.record_dir_cap {
            argv.extend(["--record-dir-cap".to_owned(), bytes.to_string()]);
        }
        if let Some(ttl) = self.share_default_expiry {
            argv.extend([
                "--share-default-expiry".to_owned(),
                ttl.as_secs().to_string(),
            ]);
        }
        if let Some(ttl) = self.share_max_expiry {
            argv.extend(["--share-max-expiry".to_owned(), ttl.as_secs().to_string()]);
        }
        if let Some(days) = self.login_days {
            argv.extend(["--login-days".to_owned(), days.to_string()]);
        }
        argv.extend([
            "--state-dir".to_owned(),
            state_dir.to_string_lossy().into_owned(),
        ]);
        argv
    }

    pub(crate) fn flags(&self) -> crate::config::Flags {
        crate::config::Flags {
            bind: self.bind,
            port: self.port,
            public_urls: self.public_urls.clone(),
            allow_origins: self.allow_origins.clone(),
            trusted_proxies: self.trusted_proxies.clone(),
            tls: self.tls.clone(),
            tls_names: self.tls_names.clone(),
            tls_public_names: self.tls_public_names.clone(),
            scrollback_lines: self.scrollback_lines,
            no_restore: self.no_restore,
            no_agent_resume: self.no_agent_resume,
            no_flywheel: self.no_flywheel,
            import_root: self.import_root.clone(),
            worktree_branch_prefix: self.worktree_branch_prefix.clone(),
            record_part_cap: self.record_part_cap,
            record_dir_cap: self.record_dir_cap,
            share_default_expiry: self.share_default_expiry,
            share_max_expiry: self.share_max_expiry,
            login_days: self.login_days,
        }
    }

    pub(crate) fn public_url_origins(&self) -> Result<Vec<String>, String> {
        self.public_urls
            .iter()
            .map(|u| normalize_public_url(u))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|message| format!("--public-url {message}"))
    }
}

pub(crate) fn resolve_state_dir(arg: &StateDirArg) -> Result<PathBuf, String> {
    match &arg.state_dir {
        Some(dir) => Ok(dir.clone()),
        None => default_state_dir().ok_or_else(|| {
            "cannot resolve a state dir: set FLYWHEEL_HOME or HOME, or pass --state-dir".to_owned()
        }),
    }
}

pub(crate) fn notice_legacy_state(arg: &StateDirArg, err: &mut dyn Write) {
    if arg.state_dir.is_some() {
        return;
    }
    let (Some(legacy), Some(state_dir)) = (crate::paths::legacy_state_dir(), default_state_dir())
    else {
        return;
    };
    let state_dir = std::path::absolute(&state_dir).unwrap_or(state_dir);
    if let Some(line) = crate::paths::legacy_state_notice(&legacy, &state_dir) {
        let _ = writeln!(err, "{line}");
    }
}

pub const MAX_RUNTIME_WORKERS: usize = 4;

fn runtime_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(2, std::num::NonZeroUsize::get)
        .clamp(1, MAX_RUNTIME_WORKERS)
}

pub(crate) fn command() -> clap::Command {
    <HubCli as clap::CommandFactory>::command()
}

pub fn main(args: &[String]) -> i32 {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = run(args, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    code
}

#[derive(Clone, Default)]
pub struct HubExtensions {
    pub flywheel: Option<Arc<dyn crate::flywheel::FlywheelProvider>>,
    pub graders: Option<Arc<dyn crate::fanout::GraderRunner>>,
    pub audit: Option<Arc<dyn crate::audit::AuditSink>>,
}

impl std::fmt::Debug for HubExtensions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubExtensions")
            .field("flywheel", &self.flywheel.is_some())
            .field("graders", &self.graders.as_ref().map(|g| g.name()))
            .field("audit", &self.audit.is_some())
            .finish()
    }
}

pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_with(args, out, err, &HubExtensions::default())
}

pub fn run_with(
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    extensions: &HubExtensions,
) -> i32 {
    if args.first().map(String::as_str) == Some("report") {
        return report_main(
            &args[1..],
            &mut std::io::stdin().lock(),
            &EnvReport,
            &mut std::io::stdout().lock(),
            err,
        );
    }
    let argv = std::iter::once("fw hub".to_owned()).chain(args.iter().cloned());
    let cli = match HubCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let rendered = e.render().to_string();
            let _ = if e.use_stderr() {
                err.write_all(rendered.as_bytes())
            } else {
                out.write_all(rendered.as_bytes())
            };
            return code;
        }
    };
    if matches!(cli.command, HubCommand::Serve(_)) {
        return dispatch(cli.command, out, err, extensions);
    }
    crate::util::quiet_on_closed_pipe(out, err, |out, err| {
        dispatch(cli.command, out, err, extensions)
    })
}

struct NoHubWatch<'a> {
    inner: &'a mut dyn Write,
    seen: Vec<u8>,
}

impl NoHubWatch<'_> {
    const KEEP: usize = 64 * 1024;

    fn said_no_hub(&self) -> bool {
        let needle = crate::endpoint::NO_HUB_PREFIX.as_bytes();
        self.seen.windows(needle.len()).any(|w| w == needle)
    }
}

impl Write for NoHubWatch<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        let room = Self::KEEP.saturating_sub(self.seen.len());
        self.seen.extend_from_slice(&buf[..n.min(room)]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn dispatch(
    command: HubCommand,
    out: &mut dyn Write,
    err: &mut dyn Write,
    extensions: &HubExtensions,
) -> i32 {
    let mut watch = NoHubWatch {
        inner: err,
        seen: Vec::new(),
    };
    let code = dispatch_verb(command, out, &mut watch, extensions);
    if code == 1 && watch.said_no_hub() {
        crate::endpoint::EXIT_NOT_RUNNING
    } else {
        code
    }
}

fn dispatch_verb(
    command: HubCommand,
    out: &mut dyn Write,
    err: &mut dyn Write,
    extensions: &HubExtensions,
) -> i32 {
    match command {
        HubCommand::Token(args) => token(&args, out, err),
        HubCommand::Tls(args) => crate::tls_cli::main(&args, out, err),
        HubCommand::Capture(args) => crate::capture_cli::main(&args, out, err),
        HubCommand::Insights(args) => crate::insights_cli::insights(&args, out, err),
        HubCommand::Budget(args) => crate::budget_cli::budget(&args, out, err),
        HubCommand::Sweep(args) => crate::sweep_cli::sweep(&args, out, err),
        HubCommand::Artifacts(args) => crate::artifacts_cli::artifacts(&args, out, err),
        HubCommand::Url(args) => url_cmd(&args, out, err),
        HubCommand::Serve(args) => serve_cmd(args, out, err, extensions),
        HubCommand::Commands(args) => crate::commands_cli::run(&args, out, err),
        HubCommand::Search(args) => crate::search_cli::run(&args, out, err),
        HubCommand::Activity(args) => crate::activity_cli::run(&args, out, err),
        HubCommand::Tail(args) => crate::tail_cli::tail(&args, out, err),
        HubCommand::Fleet(args) => crate::fleet_cli::fleet(&args, out, err),
        HubCommand::Map(args) => crate::map_cli::map(&args, out, err),
        HubCommand::Velocity(args) => crate::velocity_cli::velocity(&args, out, err),
        HubCommand::Inbox(args) => crate::fleet_cli::inbox(&args, out, err),
        HubCommand::Holds(args) => crate::holds_cli::holds(&args, out, err),
        HubCommand::Needs(args) => crate::needs_cli::main(&args, out, err),
        HubCommand::Decisions(args) => crate::holds_cli::decisions(&args, out, err),
        HubCommand::Rulings(args) => crate::rulings_cli::rulings(&args, out, err),
        HubCommand::Digest(args) => crate::digest_cli::run(&args, out, err),
        HubCommand::Review(args) => crate::review_cli::review(&args, out, err),
        HubCommand::Merge(args) => crate::review_cli::merge(&args, out, err),
        HubCommand::Fanout(args) => crate::fanout_cli::main(&args, out, err),
        HubCommand::Report(_) => 0,
        HubCommand::Role(args) => role_main(args.json, &|name| EnvReport.var(name), out, err),
        HubCommand::Start(args) => lifecycle::start(&args, out, err),
        HubCommand::Stop(args) => lifecycle::stop(&args, out, err),
        #[cfg(unix)]
        HubCommand::Upgrade(args) => crate::upgrade::upgrade(&args, out, err),
        HubCommand::Status(args) => lifecycle::status(&args, out, err),
        HubCommand::Logs(args) => lifecycle::logs(&args, out, err),
        HubCommand::InstallService(args) => lifecycle::install_service(&args, out, err),
        HubCommand::Ls(args) => script::ls(&args, out, err),
        HubCommand::New(args) => script::new(&args, out, err),
        HubCommand::Conversations(args) => script::conversations(&args, out, err),
        HubCommand::Account(args) => crate::account_cli::main(&args, out, err),
        HubCommand::Models(args) => crate::models_cli::models(&args, out, err),
        HubCommand::Template(args) => crate::template_cli::main(&args, out, err),
        HubCommand::Send(args) => script::send(&args, out, err),
        HubCommand::Read(args) => script::read(&args, out, err),
        HubCommand::Explain(args) => crate::detect::explain::run(&args, out, err),
        HubCommand::Wait(args) => crate::wait::wait(&args, out, err),
        HubCommand::Attach(args) => crate::attach::attach(&args, out, err),
        HubCommand::Kill(args) => script::kill(&args, out, err),
        HubCommand::Close(args) => crate::close_cli::close(&args, out, err),
        HubCommand::Change(args) => crate::change_cli::main(&args, out, err),
        HubCommand::Relaunch(args) => script::relaunch(&args, out, err),
        HubCommand::Continue(args) => script::continue_session(&args, out, err),
        HubCommand::Starts(args) => script::starts(&args, out, err),
        HubCommand::Ends(args) => script::ends(&args, out, err),
        HubCommand::Import(args) => script::import(&args, out, err),
        HubCommand::Open(args) => browser::open(&args, out, err),
        HubCommand::Machine(args) => crate::machine_cli::machine(&args, out, err),
        HubCommand::Peer(args) => crate::machine_cli::peer(&args, out, err),
        HubCommand::Config(args) => crate::config_cli::main(&args, out, err),
        HubCommand::Plugin(args) => crate::plugin_cli::main(&args, out, err),
        HubCommand::Perms(args) => crate::perms_cli::main(&args, out, err),
        HubCommand::Share(args) => crate::share_cli::share(&args, out, err),
        HubCommand::Record(args) => crate::share_cli::record(&args, out, err),
        HubCommand::Doctor(args) => crate::doctor::doctor(&args, out, err),
        HubCommand::Drive(args) => crate::drive_cli::main(&args, out, err),
        HubCommand::Handoff(args) => crate::agent_handoff_cli::handoff(&args, out, err),
        HubCommand::AskReview(args) => crate::agent_handoff_cli::ask_review(&args, out, err),
        HubCommand::Queue(args) => crate::queue_cli::main(&args, out, err),
        HubCommand::Broadcast(args) => crate::broadcast_cli::broadcast(&args, out, err),
        HubCommand::Label(args) => crate::label_cli::label(&args, out, err),
        HubCommand::Watch(args) => crate::watch_cli::main(&args, out, err),
        HubCommand::Loop(args) => crate::loop_cli::main(&args, out, err),
        HubCommand::Lease(args) => crate::lease_cli::main(&args, out, err),
        HubCommand::Verdict(args) => crate::verdict_cli::main(&args, out, err),
        HubCommand::Pr(args) => crate::pr_cli::main(&args, out, err),
        HubCommand::Autopilot(args) => crate::autopilot_cli::main(&args, out, err),
        HubCommand::Worker(args) => crate::autopilot_cli::worker_main(&args, out, err),
    }
}

trait ReportEnv {
    fn var(&self, name: &str) -> Option<String>;
}

struct EnvReport;

impl ReportEnv for EnvReport {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
}

fn report_main(
    args: &[String],
    stdin: &mut dyn std::io::Read,
    env: &dyn ReportEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    #[derive(Debug, Parser)]
    #[command(
        name = "fw hub report",
        about = "Report an agent session's status to its hub (for the agent's hooks only: \
                 run inside a hub session, it reads FLYWHEEL_HUB_SESSION, \
                 FLYWHEEL_HUB_REPORT_SOCKET and FLYWHEEL_HUB_REPORT_SECRET; no --state-dir). \
                 A failure exits 1, never 2 (which would stop a Claude Code Stop hook). With \
                 --event statusline it prints Claude Code's status line (--chain's output, or a \
                 default) and exits 0"
    )]
    struct ReportCli {
        #[command(flatten)]
        args: ReportArgs,
    }
    let argv = std::iter::once("fw hub report".to_owned()).chain(args.iter().cloned());
    let cli = match ReportCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = err.write_all(e.render().to_string().as_bytes());
            return if e.use_stderr() { 1 } else { 0 };
        }
    };
    let status_line = cli.args.event == crate::telemetry::claude::STATUS_LINE_EVENT;
    let chain = cli.args.chain.clone();
    let event = cli.args.event.clone();
    let source = cli.args.source.clone();
    let read_only = cli.args.read_only.clone();
    let mut input = None;
    let refused = ReportArgs {
        event: "PostToolUse".to_owned(),
        stdin: true,
        ..cli.args.clone()
    };
    let sent = send_report(cli.args, stdin, env, &mut input);
    if status_line {
        let _ = out.write_all(&status_line_text(chain.as_deref(), input.as_deref()));
        return 0;
    }
    if let Some(cwd) = read_only {
        let artifacts = env
            .var(crate::reports::ARTIFACTS_ENV)
            .map(std::path::PathBuf::from);
        let judged = crate::perms::read_only::verdict(input.as_deref(), &cwd, artifacts.as_deref());
        let gemini = source == crate::agent::gemini::TRAITS.name;
        let answer = if gemini {
            judged.decision()
        } else {
            judged.claude_decision()
        };
        let written = answer.map_or(Ok(()), |answer| {
            writeln!(out, "{answer}").and_then(|()| out.flush())
        });
        if written.is_err() {
            return REFUSE_CALL;
        }
        let told = judged
            .refusal()
            .filter(|_| gemini)
            .zip(input.as_deref())
            .and_then(|(reason, body)| crate::perms::read_only::refused_report(body, reason))
            .map_or(Ok(None), |body| {
                send_report(refused, &mut body.as_slice(), env, &mut None)
            });
        for message in [sent, told].into_iter().filter_map(Result::err) {
            if writeln!(err, "fw hub report: {message}").is_err() {
                break;
            }
        }
        return 0;
    }
    match sent {
        Ok(Some(context)) => {
            let output = if source == crate::agent::gemini::TRAITS.name {
                serde_json::json!({
                    "injectSteps": [{ "systemMessage": { "systemMessage": context } }]
                })
            } else {
                serde_json::json!({
                    "hookSpecificOutput": { "hookEventName": event, "additionalContext": context }
                })
            };
            let _ = writeln!(out, "{output}");
            0
        }
        Ok(None) => 0,
        Err(message) => {
            let _ = writeln!(err, "fw hub report: {message}");
            1
        }
    }
}

fn status_line_text(chain: Option<&str>, input: Option<&[u8]>) -> Vec<u8> {
    use std::process::{Command, Stdio};
    let input = input.unwrap_or_default();
    if let Some(command) = chain.filter(|c| !c.trim().is_empty()) {
        let child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(mut pipe) = child.stdin.take() {
                let _ = pipe.write_all(input);
            }
            if let Ok(output) = child.wait_with_output() {
                return output.stdout;
            }
        }
        return Vec::new();
    }
    let payload = serde_json::from_slice(input).unwrap_or(serde_json::Value::Null);
    let mut line = crate::telemetry::claude::default_line(&payload).into_bytes();
    line.push(b'\n');
    line
}

const REFUSE_CALL: i32 = 2;

fn send_report(
    args: ReportArgs,
    stdin: &mut dyn std::io::Read,
    env: &dyn ReportEnv,
    input: &mut Option<Vec<u8>>,
) -> Result<Option<String>, String> {
    use crate::report;
    let raw = match (&args.payload, args.stdin) {
        (Some(payload), _) => Some(payload.clone().into_bytes()),
        (None, true) => {
            let mut bytes = Vec::new();
            stdin
                .take(16 * report::MAX_REPORT_BYTES as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("reading stdin: {e}"))?;
            Some(bytes)
        }
        (None, false) => None,
    };
    input.clone_from(&raw);
    let need = |name: &str| {
        env.var(name)
            .ok_or_else(|| format!("{name} is not set: not running inside a hub agent session"))
    };
    let session = need(report::SESSION_ENV)?;
    let socket = need(report::SOCKET_ENV)?;
    let secret = need(report::SECRET_ENV)?;
    let payload = raw
        .filter(|bytes| !bytes.iter().all(u8::is_ascii_whitespace))
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .map(|value| {
            if args.source == crate::agent::gemini::TRAITS.name {
                crate::telemetry::gemini::without_account(value)
            } else {
                value
            }
        })
        .map(|value| report::fit_payload(value, report::MAX_REPORT_BYTES / 2));
    let message = report::Report {
        session,
        secret,
        source: args.source,
        event: args.event,
        detail: args.detail,
        payload,
    };
    report::send(std::path::Path::new(&socket), &message).map_err(|e| e.to_string())
}

fn report_command() -> Option<Vec<String>> {
    let exe = std::env::current_exe().ok()?;
    Some(vec![exe.to_string_lossy().into_owned(), "hub".to_owned()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_argument_has_help_text() {
        fn walk(cmd: &clap::Command, path: &str, blank: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                let id = arg.get_id().as_str();
                if id == "help" || id == "version" || arg.is_hide_set() {
                    continue;
                }
                let help = arg.get_help().or(arg.get_long_help());
                if help.is_none_or(|h| h.to_string().trim().is_empty()) {
                    blank.push(format!("{path} {id}"));
                }
            }
            for sub in cmd.get_subcommands() {
                if sub.is_hide_set() {
                    continue;
                }
                walk(sub, &format!("{path} {}", sub.get_name()), blank);
            }
        }
        let mut blank = Vec::new();
        walk(&command(), "fw hub", &mut blank);
        assert!(
            blank.is_empty(),
            "arguments with no help:\n{}",
            blank.join("\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_hub_is_exit_three_for_every_verb_that_needs_one() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_str().unwrap();
        for verb in [
            &["status"][..],
            &["stop"],
            &["upgrade"],
            &["url"],
            &["ls"],
            &["open"],
            &["read", "x"],
            &["send", "x", "hi"],
            &["kill", "x"],
            &["activity"],
            &["digest"],
        ] {
            let mut args = verb.to_vec();
            args.extend(["--state-dir", state]);
            let (code, out, err) = run_args(&args);
            let said = format!("{out}{err}");
            assert_eq!(code, crate::endpoint::EXIT_NOT_RUNNING, "{verb:?}: {said}");
            assert!(
                said.contains(crate::endpoint::NO_HUB_PREFIX),
                "{verb:?}: {said}"
            );
        }
        let (code, out, _) = run_args(&["config", "show", "--state-dir", state]);
        assert_eq!(code, 0);
        assert!(out.contains(crate::endpoint::NO_HUB_PREFIX), "{out}");
        let mut sink = Vec::new();
        let mut watch = NoHubWatch {
            inner: &mut sink,
            seen: Vec::new(),
        };
        let _ = writeln!(watch, "fw hub: something else failed");
        assert!(!watch.said_no_hub());
    }

    fn run_args(args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn the_login_code_never_rides_a_plain_http_qr() {
        let targets = crate::remote::login_targets_served(
            "0.0.0.0:7600".parse().unwrap(),
            &[],
            None,
            &[("eth0".into(), "192.168.1.5".parse().unwrap())],
            Served::Https { ca_page: true },
        );
        let lan = targets.iter().find(|t| t.remote).unwrap();
        let qrs = login_qrs(lan, "SECRETCODE");
        let urls: Vec<&str> = qrs.iter().map(|(url, _)| url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "http://192.168.1.5:7600/ca",
                "https://192.168.1.5:7600/login?code=SECRETCODE"
            ]
        );
        for (url, _) in &qrs {
            assert!(
                !url.contains("SECRETCODE") || url.starts_with("https://"),
                "{url}"
            );
        }
        let plain = crate::remote::login_targets_served(
            "0.0.0.0:7600".parse().unwrap(),
            &[],
            None,
            &[("eth0".into(), "192.168.1.5".parse().unwrap())],
            Served::Http,
        );
        let lan = plain.iter().find(|t| t.remote).unwrap();
        assert_eq!(login_qrs(lan, "C").len(), 1);
    }

    #[test]
    fn token_verb_creates_then_reprints_the_same_token() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("hub");
        let state_arg = state.to_str().unwrap();
        let (code, first, err) = run_args(&["token", "--state-dir", state_arg]);
        assert_eq!(code, 0, "{err}");
        assert_eq!(first.trim().len(), 64);
        let (_, second, _) = run_args(&["token", "--state-dir", state_arg]);
        assert_eq!(first, second);
    }

    #[test]
    fn notify_url_is_forwarded_to_the_detached_serve() {
        let cli = HubCli::try_parse_from([
            "fw hub",
            "serve",
            "--notify-url",
            "https://ntfy.sh/topic",
            "--port",
            "0",
        ])
        .unwrap();
        let HubCommand::Serve(args) = cli.command else {
            panic!("not serve");
        };
        let argv = args.hub.to_argv(Path::new("/state"));
        let at = argv.iter().position(|a| a == "--notify-url").unwrap();
        assert_eq!(argv[at + 1], "https://ntfy.sh/topic");
        let mut again = vec!["fw hub".to_owned(), "serve".to_owned()];
        again.extend(argv);
        let HubCommand::Serve(reparsed) = HubCli::try_parse_from(again).unwrap().command else {
            panic!("not serve");
        };
        assert_eq!(
            reparsed.hub.notify_url.as_deref(),
            Some("https://ntfy.sh/topic")
        );
    }

    #[test]
    fn recording_and_share_flags_reach_the_detached_serve() {
        let cli = HubCli::try_parse_from([
            "fw hub",
            "serve",
            "--record-part-cap",
            "128KiB",
            "--record-dir-cap",
            "1GiB",
            "--share-default-expiry",
            "10m",
            "--share-max-expiry",
            "1d",
            "--login-days",
            "90",
        ])
        .unwrap();
        let HubCommand::Serve(args) = cli.command else {
            panic!("not serve");
        };
        let mut again = vec!["fw hub".to_owned(), "serve".to_owned()];
        again.extend(args.hub.to_argv(Path::new("/state")));
        let HubCommand::Serve(reparsed) = HubCli::try_parse_from(again).unwrap().command else {
            panic!("not serve");
        };
        let flags = reparsed.hub.flags();
        assert_eq!(flags.record_part_cap, Some(128 * 1024));
        assert_eq!(flags.record_dir_cap, Some(1 << 30));
        assert_eq!(flags.share_default_expiry, Some(Duration::from_secs(600)));
        assert_eq!(flags.share_max_expiry, Some(Duration::from_secs(86_400)));
        assert_eq!(flags.login_days, Some(90));
        assert!(HubCli::try_parse_from(["fw hub", "serve", "--login-days", "0"]).is_err());
        assert!(HubCli::try_parse_from(["fw hub", "serve", "--login-days", "366"]).is_err());
        assert!(HubCli::try_parse_from(["fw hub", "serve", "--record-part-cap", "lots"]).is_err());
    }

    #[test]
    fn recordings_and_share_links_have_no_machine() {
        let (code, _, err) = run_args(&["record", "ls", "--machine", "desktop"]);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains("no --machine"), "{err}");
    }

    #[test]
    fn serve_refuses_a_bad_notify_config_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("hub");
        let (code, _, err) = run_args(&[
            "serve",
            "--port",
            "0",
            "--notify-url",
            "ftp://nope/x",
            "--state-dir",
            state.to_str().unwrap(),
        ]);
        assert_eq!(code, 2, "{err}");
        assert!(err.contains("push notifications"), "{err}");
    }

    #[test]
    fn usage_errors_exit_2_and_help_exits_0() {
        let (code, _, err) = run_args(&["bogus"]);
        assert_eq!(code, 2);
        assert!(err.contains("bogus"));
        let (code, _, err) = run_args(&[]);
        assert_eq!(code, 2, "{err}");
        let (code, out, _) = run_args(&["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: fw hub"), "{out}");
        assert!(out.contains("serve") && out.contains("token"));
        let (code, _, _) = run_args(&["serve", "--port", "notaport"]);
        assert_eq!(code, 2);
        let (code, out, _) = run_args(&["url", "--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("--url") && !out.contains("--machine"), "{out}");
    }

    struct FakeEnv(Vec<(&'static str, String)>);

    impl ReportEnv for FakeEnv {
        fn var(&self, name: &str) -> Option<String> {
            self.0
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn a_report_the_hub_answers_with_context_prints_it_as_the_hooks_output() {
        use crate::report::{Report, ReportServer, SECRET_ENV, SESSION_ENV, SOCKET_ENV};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let server = ReportServer::bind(
            dir.path(),
            Arc::new(|r: Report| Ok((r.event == "SessionStart").then(|| "Restored.".to_owned()))),
        )
        .unwrap();
        let env = FakeEnv(vec![
            (SESSION_ENV, "sess".into()),
            (SOCKET_ENV, server.path().to_string_lossy().into_owned()),
            (SECRET_ENV, "s".into()),
        ]);
        let start = ["--source", "claude", "--event", "SessionStart", "--stdin"];
        let (code, out, err) = report_out(&start, r#"{"source":"compact"}"#, &env);
        assert_eq!(code, 0, "{err}");
        let printed: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(
            printed["hookSpecificOutput"],
            serde_json::json!({"hookEventName": "SessionStart", "additionalContext": "Restored."})
        );
        let (code, _) = report_args(&["--source", "claude", "--event", "Stop"], "", &env);
        assert_eq!(code, 0);
    }

    fn report_args(args: &[&str], stdin: &str, env: &FakeEnv) -> (i32, String) {
        let (code, out, err) = report_out(args, stdin, env);
        assert_eq!(out, "", "a hook's report prints nothing to stdout");
        (code, err)
    }

    fn report_out(args: &[&str], stdin: &str, env: &FakeEnv) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = report_main(&args, &mut stdin.as_bytes(), env, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn a_status_line_report_always_prints_a_line_and_exits_0() {
        let input = r#"{"model": {"display_name": "Fable"}, "cost": {"total_cost_usd": 0.5},
            "context_window": {"used_percentage": 9.6}}"#;
        let none = FakeEnv(Vec::new());
        let args = ["--source", "claude", "--event", "statusline", "--stdin"];
        let (code, out, err) = report_out(&args, input, &none);
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out, "Fable \u{b7} ctx 10% \u{b7} $0.50\n");
        let chained = [
            "--source",
            "claude",
            "--event",
            "statusline",
            "--stdin",
            "--chain",
            "printf 'mine: '; tr -d '\\n' | wc -c | tr -d ' '",
        ];
        let (code, out, _) = report_out(&chained, "{\"a\": 1}", &none);
        assert_eq!((code, out.as_str()), (0, "mine: 8\n"));
    }

    #[test]
    fn report_sends_the_event_and_payload_and_never_exits_2() {
        use crate::report::{Report, ReportServer, SECRET_ENV, SESSION_ENV, SOCKET_ENV};
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let got: Arc<Mutex<Vec<Report>>> = Arc::default();
        let sink = Arc::clone(&got);
        let server = ReportServer::bind(
            dir.path(),
            Arc::new(move |r: Report| {
                if r.secret != "s3cret" {
                    return Err("bad secret".into());
                }
                sink.lock().unwrap().push(r);
                Ok(None)
            }),
        )
        .unwrap();
        let socket = server.path().to_string_lossy().into_owned();
        let env = |secret: &str| {
            FakeEnv(vec![
                (SESSION_ENV, "sess".into()),
                (SOCKET_ENV, socket.clone()),
                (SECRET_ENV, secret.into()),
            ])
        };

        let (code, err) = report_args(
            &[
                "--source",
                "claude",
                "--event",
                "Notification",
                "--detail",
                "permission_prompt",
                "--stdin",
            ],
            r#"{"session_id":"abc","message":"Claude needs your permission to use Bash"}"#,
            &env("s3cret"),
        );
        assert_eq!(code, 0, "{err}");
        let (code, _) = report_args(
            &[
                "--source",
                "codex",
                "--event",
                "notify",
                r#"{"type":"agent-turn-complete"}"#,
            ],
            "",
            &env("s3cret"),
        );
        assert_eq!(code, 0);
        let (code, _) = report_args(
            &["--source", "claude", "--event", "Stop", "--stdin"],
            "not json",
            &env("s3cret"),
        );
        assert_eq!(code, 0);
        {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 3);
            assert_eq!(got[0].session, "sess");
            assert_eq!(got[0].detail.as_deref(), Some("permission_prompt"));
            assert_eq!(got[0].payload.as_ref().unwrap()["session_id"], "abc");
            assert_eq!(
                got[1].payload.as_ref().unwrap()["type"],
                "agent-turn-complete"
            );
            assert_eq!(got[2].payload, None);
        }

        let (code, err) = report_args(
            &["--source", "claude", "--event", "Stop"],
            "",
            &env("wrong"),
        );
        assert_eq!(code, 1);
        assert!(err.contains("bad secret"), "{err}");
        let (code, err) = report_args(
            &["--source", "claude", "--event", "Stop"],
            "",
            &FakeEnv(vec![]),
        );
        assert_eq!(code, 1);
        assert!(err.contains("FLYWHEEL_HUB_SESSION is not set"), "{err}");
        let (code, _) = report_args(
            &["--source", "emacs", "--event", "Stop"],
            "",
            &env("s3cret"),
        );
        assert_eq!(code, 1);
        let (code, _) = report_args(&[], "", &env("s3cret"));
        assert_eq!(code, 1);
        drop(server);
        let (code, err) = report_args(
            &["--source", "claude", "--event", "Stop"],
            "",
            &env("s3cret"),
        );
        assert_eq!(code, 1, "{err}");
    }

    #[test]
    fn a_second_serve_on_one_state_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("hub");
        crate::paths::ensure_private_dir(&state).unwrap();
        let _held = crate::remote::ServeLock::acquire(&state).unwrap().unwrap();
        RuntimeInfo {
            pid: 4242,
            listen: "127.0.0.1:47533".parse().unwrap(),
            public_urls: Vec::new(),
            started_at: None,
            log_file: None,
            tls: None,
        }
        .write(&state)
        .unwrap();
        let (code, out, err) = run_args(&[
            "serve",
            "--port",
            "0",
            "--state-dir",
            state.to_str().unwrap(),
        ]);
        assert_eq!(code, 1, "{out}{err}");
        assert!(
            err.contains("another hub is already serving") && err.contains("pid 4242"),
            "{err}"
        );
        let info = RuntimeInfo::read(&state).unwrap().unwrap();
        assert_eq!(info.pid, 4242);
    }

    #[test]
    fn route_address_is_never_loopback_or_unspecified() {
        if let Some(ip) = route_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED)) {
            assert!(!ip.is_loopback() && !ip.is_unspecified() && ip.is_ipv4());
        }
    }

    #[test]
    fn browse_host_maps_unspecified_to_loopback() {
        assert_eq!(
            browse_host("0.0.0.0:7420".parse().unwrap()),
            "127.0.0.1:7420"
        );
        assert_eq!(browse_host("[::1]:80".parse().unwrap()), "[::1]:80");
        assert_eq!(
            browse_host("192.168.1.5:9".parse().unwrap()),
            "192.168.1.5:9"
        );
    }
}
