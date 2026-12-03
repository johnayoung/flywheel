//! `fw land BRANCH --task ID [--db PATH]`: one operator-initiated landing
//! of a branch's current head as task ID (spec 00097, C7), through the same
//! landing function and inputs as `fw reland` ([`crate::reland::LandingKit`]
//! and the orchestrator's operator landing): the held-out gate on the head
//! rebased onto the base, the rebase with the task's command graders
//! re-run, `verify`, protected paths, the merge lock, and the harness's
//! `Flywheel-*` trailers. No DONE run or prior park is needed.
//!
//! The branch itself is never rewritten: its head is checked out as the
//! task branch (`flywheel/<phase>/<ID>`) in the task's worktree under the
//! task claim, and that copy is what rebases and lands.
//!
//! Exit codes: 0 landed (prints the landed ref), 1 parked (prints
//! `park_kind` and detail) or refused (prints why), 2 usage.

use crate::reland::{GitRelandWorkspace, LandingSetup};
use crate::submitter::{GitWorktreeSubmitter, git};
use flywheel_core::task::{Task, validate_id_path_safe};
use flywheel_orchestrator::orchestrate::{LandOutcome, RelandWorkspace, land};
use flywheel_orchestrator::sources::WorkItem;
use flywheel_orchestrator::strategy::SubmitRequest;
use std::io::Write;
use std::path::PathBuf;

/// The verb name the router dispatches on.
pub const LAND_VERB: &str = "land";

/// `fw land --help`.
pub const LAND_USAGE: &str = "usage: fw land BRANCH --task ID [--db PATH]

Make one landing attempt for BRANCH's current head as task ID, through the
landing path `fw reland` takes: the held-out gate (the registration for ID)
on the head rebased onto the base, the rebase with ID's command graders
re-run (none when ID has no task definition), `verify`, protected paths,
the harness-owned Flywheel-* trailers, and the project merge lock. No DONE
run or earlier park is needed. BRANCH is left as it is: its head is landed
from the task's own branch and worktree.

arguments:
  BRANCH       the local branch whose head to land

options:
  --task ID    the task the landing is recorded as (required)
  --db PATH    the sqlite store (default: the project's store)
  -h, --help   show this help

exit codes:
  0  landed (prints the landed ref)
  1  attempted and parked (prints park_kind and detail), or refused before
     attempting (prints why): BRANCH is missing or holds nothing beyond the
     base, or the task claim is held by another worker
  2  usage
";

const PROG: &str = "fw land";

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandArgs {
    pub branch: String,
    pub task_id: String,
    pub db: Option<PathBuf>,
}

/// What the parser produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandParsed {
    Args(LandArgs),
    Help,
}

fn value_of(flag: &str, value: Option<&String>) -> Result<String, String> {
    match value {
        Some(value) if !value.is_empty() => Ok(value.clone()),
        _ => Err(format!("argument {flag}: expected one argument")),
    }
}

/// Parse `fw land` argv (the verb itself excluded). An `Err` is a usage
/// error message.
pub fn parse_args(argv: &[String]) -> Result<LandParsed, String> {
    let mut branch: Option<String> = None;
    let mut task_id: Option<String> = None;
    let mut db: Option<PathBuf> = None;
    let mut iter = argv.iter();
    let positional = |slot: &mut Option<String>, value: &str| -> Result<(), String> {
        if value.trim().is_empty() {
            return Err("BRANCH must not be empty".to_owned());
        }
        if slot.is_some() {
            return Err(format!("unrecognized argument: {value}"));
        }
        *slot = Some(value.to_owned());
        Ok(())
    };
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(LandParsed::Help),
            "--task" => task_id = Some(value_of("--task", iter.next())?),
            "--db" => db = Some(PathBuf::from(value_of("--db", iter.next())?)),
            "--" => {
                for rest in iter.by_ref() {
                    positional(&mut branch, rest)?;
                }
            }
            other => {
                if let Some(value) = other.strip_prefix("--task=") {
                    task_id = Some(value_of("--task", Some(&value.to_owned()))?);
                } else if let Some(value) = other.strip_prefix("--db=") {
                    db = Some(PathBuf::from(value_of("--db", Some(&value.to_owned()))?));
                } else if other.starts_with('-') && other.len() > 1 {
                    return Err(format!("unrecognized argument: {other}"));
                } else {
                    positional(&mut branch, other)?;
                }
            }
        }
    }
    let branch = branch.ok_or_else(|| "the following arguments are required: BRANCH".to_owned())?;
    if branch.starts_with('-') {
        return Err(format!("BRANCH {branch:?} must not start with '-'"));
    }
    let task_id =
        task_id.ok_or_else(|| "the following arguments are required: --task".to_owned())?;
    if task_id.chars().any(char::is_whitespace) {
        return Err(format!("--task {task_id:?} must not contain whitespace"));
    }
    validate_id_path_safe(&task_id).map_err(|err| format!("--task: {err}"))?;
    Ok(LandParsed::Args(LandArgs {
        branch,
        task_id,
        db,
    }))
}

/// The git workspace seam of a direct landing: BRANCH must exist and hold
/// commits beyond the base; under the claim its head becomes the task
/// branch in the task worktree the strategy lands from.
pub struct GitLandWorkspace<'a> {
    pub submitter: &'a GitWorktreeSubmitter,
    pub branch: String,
}

impl GitLandWorkspace<'_> {
    fn task_branch(&self, request: &SubmitRequest) -> String {
        let phase = self.submitter.phase_of(request.task_file.as_deref());
        self.submitter.branch(&request.task_id, &phase)
    }

    fn head(&self) -> Result<Option<String>, String> {
        let rev = format!("refs/heads/{}^{{commit}}", self.branch);
        let out = git(
            &self.submitter.repo_root,
            &["rev-parse", "--verify", "--quiet", &rev],
        )
        .map_err(|err| err.to_string())?;
        Ok(out.ok().then(|| out.trimmed().to_owned()))
    }

    /// Run `git` in `cwd`, failing with its stderr.
    fn run(&self, cwd: &std::path::Path, args: &[&str]) -> Result<String, String> {
        let out = git(cwd, args).map_err(|err| err.to_string())?;
        if !out.ok() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                out.stderr.trim()
            ));
        }
        Ok(out.trimmed().to_owned())
    }
}

impl RelandWorkspace for GitLandWorkspace<'_> {
    fn preflight(&self, request: &SubmitRequest) -> Result<(), String> {
        let Some(head) = self.head()? else {
            return Err(format!(
                "branch {} does not exist; there is nothing to land",
                self.branch
            ));
        };
        let phase = self.submitter.phase_of(request.task_file.as_deref());
        let base = self
            .submitter
            .landing_base_for(&phase)
            .map_err(|err| format!("cannot resolve the landing base: {err}"))?;
        let ahead = self
            .submitter
            .commit_count(&head, &base)
            .map_err(|err| format!("cannot compare {} with {base}: {err}", self.branch))?;
        if ahead == 0 {
            return Err(format!(
                "branch {} is the same as the base {base} (no commits beyond it); \
                 there is nothing to land",
                self.branch
            ));
        }
        Ok(())
    }

    fn materialize(&self, request: &SubmitRequest) -> Result<(), String> {
        let task_branch = self.task_branch(request);
        if task_branch == self.branch {
            // Landing the task branch itself: exactly the re-land seam.
            return GitRelandWorkspace {
                submitter: self.submitter,
            }
            .materialize(request);
        }
        let Some(head) = self.head()? else {
            return Err(format!(
                "branch {} no longer exists; there is nothing to land",
                self.branch
            ));
        };
        let worktree = self.submitter.worktree(&request.task_id);
        let repo_root = &self.submitter.repo_root;
        if worktree.is_dir() {
            let registered = self
                .submitter
                .is_registered_worktree(&worktree)
                .map_err(|err| err.to_string())?;
            if !registered {
                return Err(format!(
                    "{} exists but is not a registered worktree; refusing to clobber",
                    worktree.display()
                ));
            }
            let checked_out = git(&worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .map_err(|err| err.to_string())?;
            if !checked_out.ok() || checked_out.trimmed() != task_branch {
                return Err(format!(
                    "{} is not checked out on {task_branch}; refusing to land from it",
                    worktree.display()
                ));
            }
            let dirty = self.run(&worktree, &["status", "--porcelain"])?;
            if !dirty.is_empty() {
                return Err(format!(
                    "{} has uncommitted changes; refusing to clobber them",
                    worktree.display()
                ));
            }
            self.run(&worktree, &["reset", "--quiet", "--hard", &head])?;
        } else {
            self.run(repo_root, &["worktree", "prune"])?;
            self.run(repo_root, &["branch", "--force", &task_branch, &head])?;
            let path = worktree.to_string_lossy().into_owned();
            self.run(
                repo_root,
                &["worktree", "add", "--quiet", &path, &task_branch],
            )?;
            self.submitter
                .set_commit_identity(&worktree)
                .map_err(|err| err.to_string())?;
        }
        (self.submitter.log)(&format!(
            "checked {} ({head}) out as {task_branch} at {}",
            self.branch,
            worktree.display()
        ));
        Ok(())
    }
}

/// `fw land` entry with injected stdout/stderr.
pub fn main_with(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let args = match parse_args(argv) {
        Ok(LandParsed::Args(args)) => args,
        Ok(LandParsed::Help) => {
            let _ = out.write_all(LAND_USAGE.as_bytes());
            return 0;
        }
        Err(message) => {
            let _ = writeln!(err, "usage: fw land BRANCH --task ID [--db PATH]");
            let _ = writeln!(err, "{PROG}: error: {message}");
            return 2;
        }
    };
    match run(&args, out, err) {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(err, "{PROG}: {message}");
            1
        }
    }
}

/// The task the landing is recorded as: its active definition (with its
/// command graders), else a definition carrying no graders.
fn task_item(listed: Vec<WorkItem>, args: &LandArgs) -> WorkItem {
    listed
        .into_iter()
        .find(|item| item.task.id == args.task_id)
        .unwrap_or_else(|| {
            let task = Task::new(format!("Land branch {}.", args.branch), Vec::new())
                .with_id(&args.task_id);
            WorkItem::new(task, format!("fw land {}", args.branch))
        })
}

fn run(args: &LandArgs, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, String> {
    let setup = LandingSetup::load(args.db.clone())?;
    let item = task_item(setup.list_tasks()?, args);
    let kit = setup.open()?;
    let workspace = GitLandWorkspace {
        submitter: &kit.git_side,
        branch: args.branch.clone(),
    };
    let worker_id = format!("land-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let sandbox = kit.git_side.worktree(&item.task.id);
    let provenance = format!("fw land {}", args.branch);
    let ctx = kit.context(&worker_id, &workspace);
    let outcome = kit.block_on(land(&ctx, &item, sandbox, &provenance))?;
    let _ = err.flush();
    Ok(report(args, &outcome, out, err))
}

/// Print the outcome and return the exit code. A landing prints only the
/// landed ref on stdout (its summary goes to stderr).
fn report(args: &LandArgs, outcome: &LandOutcome, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (branch, task_id) = (&args.branch, &args.task_id);
    match outcome {
        LandOutcome::Landed {
            run_id,
            strategy,
            landed_ref,
        } => {
            let _ = writeln!(out, "{landed_ref}");
            let _ = writeln!(
                err,
                "{task_id}: landed {branch} as run {run_id} via {strategy} as {landed_ref}"
            );
            0
        }
        LandOutcome::Parked {
            run_id,
            park_kind,
            detail,
        } => {
            let _ = writeln!(
                out,
                "{task_id}: landing {branch} (run {run_id}) parked: park_kind={park_kind} \
                 detail={detail}"
            );
            1
        }
        LandOutcome::NoOp { run_id, reason } => {
            let _ = writeln!(
                out,
                "{task_id}: landing {branch} (run {run_id}) did not land: {reason}"
            );
            1
        }
        LandOutcome::LeaseLost { run_id } => {
            let _ = writeln!(
                out,
                "{task_id}: landing {branch} (run {run_id}) lost the task lease before \
                 landing; nothing submitted"
            );
            1
        }
        LandOutcome::Refused(why) => {
            let _ = writeln!(out, "{task_id}: refused: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn parses_branch_task_and_db() {
        assert_eq!(
            parse_args(&argv(&["feat/x", "--task", "t1", "--db", "/x.sqlite"])).unwrap(),
            LandParsed::Args(LandArgs {
                branch: "feat/x".into(),
                task_id: "t1".into(),
                db: Some(PathBuf::from("/x.sqlite")),
            })
        );
        assert_eq!(
            parse_args(&argv(&["--task=t2", "--db=/y", "b"])).unwrap(),
            LandParsed::Args(LandArgs {
                branch: "b".into(),
                task_id: "t2".into(),
                db: Some(PathBuf::from("/y")),
            })
        );
        assert_eq!(parse_args(&argv(&["--help"])).unwrap(), LandParsed::Help);
    }

    #[test]
    fn usage_errors() {
        for bad in [
            &[][..],
            &["b"][..],
            &["--task", "t"][..],
            &["a", "b", "--task", "t"][..],
            &["b", "--task"][..],
            &["b", "--task", "t", "--db"][..],
            &["b", "--task", "t", "--bogus"][..],
            &["", "--task", "t"][..],
            &["b", "--task", "../t"][..],
            &["b", "--task", "a b"][..],
        ] {
            assert!(parse_args(&argv(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn usage_exits_2_and_help_names_the_shape() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(main_with(&argv(&["b"]), &mut out, &mut err), 2);
        assert!(String::from_utf8_lossy(&err).contains("--task"));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(main_with(&argv(&["--help"]), &mut out, &mut err), 0);
        assert!(String::from_utf8_lossy(&out).contains("fw land BRANCH --task ID [--db PATH]"));
    }

    #[test]
    fn an_unlisted_task_lands_with_no_graders() {
        let args = LandArgs {
            branch: "spec-x-m2".into(),
            task_id: "spec-x-m2".into(),
            db: None,
        };
        let item = task_item(Vec::new(), &args);
        assert_eq!(item.task.id, "spec-x-m2");
        assert!(item.task.graders.is_empty());
        assert!(item.task.validate().is_ok());
    }
}
