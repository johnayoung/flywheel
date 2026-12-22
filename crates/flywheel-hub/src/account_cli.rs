use crate::accounts::{self, Store, codex};
use crate::agent::{self, SessionKind};
use crate::cli::{StateDirArg, resolve_state_dir};
use crate::util::print_json;
use serde_json::json;
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct AccountArgs {
    #[command(subcommand)]
    command: AccountCommand,
}

#[derive(Debug, clap::Subcommand)]
enum AccountCommand {
    /// List each agent's accounts: names, when they were saved, and
    /// whether a Codex login is signed in (never a token).
    Ls(LsArgs),
    /// Add account NAME. Claude: stores a token from `claude setup-token`,
    /// read from stdin (no echo on a terminal; never on the command line).
    /// Codex: makes the login its own home and prints the command that
    /// signs it in.
    Add(AddArgs),
    /// Whether account NAME is ready to use; exits 1 when it is not.
    Check(CheckArgs),
    /// Delete account NAME (sessions launched with it fail to relaunch
    /// until it is added again). Codex: signs that login out and deletes
    /// its home, never what the home shares with ~/.codex.
    Rm(RmArgs),
}

#[derive(Debug, clap::Args)]
struct AgentArg {
    /// Whose account it is.
    #[arg(long, value_name = "AGENT", default_value = "claude", value_parser = agent::agent_parser())]
    agent: String,
}

impl AgentArg {
    fn store(&self) -> Result<(SessionKind, Store), String> {
        let kind = SessionKind::parse(&self.agent).unwrap_or(SessionKind::DEFAULT_AGENT);
        accounts::store_of(kind)
            .map(|store| (kind, store))
            .ok_or_else(|| accounts::unsupported(kind))
    }
}

#[derive(Debug, clap::Args)]
struct LsArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    state: StateDirArg,
}

#[derive(Debug, clap::Args)]
struct AddArgs {
    /// Account name: lowercase letters, digits, - and _.
    name: String,
    #[command(flatten)]
    agent: AgentArg,
    /// Claude: replace the token of an existing account.
    #[arg(long)]
    replace: bool,
    #[command(flatten)]
    state: StateDirArg,
}

#[derive(Debug, clap::Args)]
struct CheckArgs {
    /// The account to check.
    name: String,
    #[command(flatten)]
    agent: AgentArg,
    #[command(flatten)]
    state: StateDirArg,
}

#[derive(Debug, clap::Args)]
struct RmArgs {
    /// The account to delete.
    name: String,
    #[command(flatten)]
    agent: AgentArg,
    /// Codex: do it without asking.
    #[arg(long, short = 'y')]
    yes: bool,
    #[command(flatten)]
    state: StateDirArg,
}

pub(crate) fn main(args: &AccountArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let result = match &args.command {
        AccountCommand::Ls(args) => ls(args, out),
        AccountCommand::Add(args) => add(args, out, err),
        AccountCommand::Check(args) => check(args, out),
        AccountCommand::Rm(args) => rm(args, out, err),
    };
    match result {
        Ok(()) => 0,
        Err(message) => crate::util::fail(err, &message),
    }
}

fn ls(args: &LsArgs, out: &mut dyn Write) -> Result<(), String> {
    let state_dir = resolve_state_dir(&args.state)?;
    if args.json {
        let agents: Vec<serde_json::Value> = SessionKind::agents()
            .map(|kind| {
                let rows: Vec<serde_json::Value> = accounts::of(kind, &state_dir)
                    .into_iter()
                    .map(|account| {
                        let mut row = json!(account);
                        if accounts::store_of(kind) == Some(Store::Home) {
                            row["signed_in"] = json!(
                                codex::sign_in(&state_dir, &account.name, codex::PROGRAM).known()
                            );
                        }
                        row
                    })
                    .collect();
                json!({
                    "kind": kind,
                    "supported": accounts::store_of(kind).is_some(),
                    "accounts": rows,
                })
            })
            .collect();
        print_json(
            out,
            &json!({ "accounts": accounts::list(&state_dir), "agents": agents }),
        );
        return Ok(());
    }
    for kind in SessionKind::agents() {
        let list = accounts::of(kind, &state_dir);
        match accounts::store_of(kind) {
            None => {
                writeln!(out, "{}", accounts::unsupported(kind)).ok();
            }
            Some(Store::Token) if list.is_empty() => {
                writeln!(
                    out,
                    "no Claude accounts: `claude setup-token` (signed in as the account), then `fw hub account add NAME`"
                ).ok();
            }
            Some(Store::Home) if list.is_empty() => {
                writeln!(
                    out,
                    "no Codex logins beside ~/.codex: `fw hub account add NAME --agent codex`"
                )
                .ok();
            }
            Some(store) => {
                for account in list {
                    let status = match store {
                        Store::Token => String::new(),
                        Store::Home => {
                            match codex::sign_in(&state_dir, &account.name, codex::PROGRAM) {
                                codex::SignIn::In => "  signed in".to_owned(),
                                codex::SignIn::Unknown => "  sign-in unknown".to_owned(),
                                codex::SignIn::Out => format!(
                                    "  signed out: {}",
                                    codex::login_command(&state_dir, &account.name)
                                ),
                            }
                        }
                    };
                    writeln!(
                        out,
                        "{}  {}  {}{status}",
                        account.name,
                        crate::search_cli::local_time(&account.updated.to_rfc3339()),
                        kind.as_str()
                    )
                    .ok();
                }
            }
        }
    }
    Ok(())
}

fn add(args: &AddArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), String> {
    let (_, store) = args.agent.store()?;
    let state_dir = resolve_state_dir(&args.state)?;
    accounts::validate_name(&args.name).map_err(|e| e.to_string())?;
    match store {
        Store::Token => add_token(args, &state_dir, out, err),
        Store::Home => {
            if args.replace {
                return Err(
                    "--replace is for a Claude token: sign a Codex login in again instead".into(),
                );
            }
            crate::paths::ensure_private_dir(&state_dir)
                .map_err(|e| format!("state dir {}: {e}", state_dir.display()))?;
            codex::add(
                &state_dir,
                &args.name,
                codex::shared_home_from_env().as_deref(),
            )
            .map_err(|e| e.to_string())?;
            writeln!(
                out,
                "added Codex login {:?}. Sign it in:\n{}",
                args.name,
                codex::login_command(&state_dir, &args.name)
            )
            .ok();
            Ok(())
        }
    }
}

fn add_token(
    args: &AddArgs,
    state_dir: &std::path::Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), String> {
    if accounts::exists(state_dir, &args.name) && !args.replace {
        return Err(format!(
            "account {:?} exists: --replace to change its token",
            args.name
        ));
    }
    crate::paths::ensure_private_dir(state_dir)
        .map_err(|e| format!("state dir {}: {e}", state_dir.display()))?;
    let token =
        crate::machine_cli::read_secret(None, "the token `claude setup-token` printed", err)?;
    accounts::add(state_dir, &args.name, &token, args.replace).map_err(|e| e.to_string())?;
    let _ = writeln!(
        out,
        "added Claude account {:?}: new claude sessions can launch with it (--account {})",
        args.name, args.name
    );
    Ok(())
}

fn check(args: &CheckArgs, out: &mut dyn Write) -> Result<(), String> {
    let (kind, store) = args.agent.store()?;
    let state_dir = resolve_state_dir(&args.state)?;
    accounts::check(
        kind,
        &state_dir,
        &args.name,
        &agent::AgentPrograms::default(),
    )
    .map_err(|e| e.to_string())?;
    let said = match store {
        Store::Token => "a token is stored (not tried)",
        Store::Home => match codex::sign_in(&state_dir, &args.name, codex::PROGRAM) {
            codex::SignIn::Unknown => {
                return Err(format!(
                    "`codex login status` did not answer for {:?}: is codex installed?",
                    args.name
                ));
            }
            codex::SignIn::In | codex::SignIn::Out => "signed in",
        },
    };
    writeln!(out, "{} {:?}: {said}", store.noun(), args.name).ok();
    Ok(())
}

fn rm(args: &RmArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), String> {
    let (_, store) = args.agent.store()?;
    let state_dir = resolve_state_dir(&args.state)?;
    match store {
        Store::Token => {
            accounts::remove(&state_dir, &args.name).map_err(|e| e.to_string())?;
        }
        Store::Home => {
            if codex::exists(&state_dir, &args.name)
                && !crate::util::approved(
                    args.yes,
                    false,
                    &format!(
                        "Sign out Codex login {:?} and delete its home? ~/.codex stays as it is.",
                        args.name
                    ),
                    err,
                )
            {
                return Err("not removed: confirm it on a terminal, or pass --yes".into());
            }
            codex::remove(&state_dir, &args.name, codex::PROGRAM).map_err(|e| e.to_string())?;
        }
    }
    writeln!(out, "removed {} {:?}", store.noun(), args.name).ok();
    Ok(())
}
