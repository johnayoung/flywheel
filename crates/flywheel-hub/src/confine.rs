//! Folders whose commands run only inside a sandbox: a spec builder's
//! folders (see `hub::spec_build`). A builder writes its folder's git
//! config, hooks, `.git` file, attributes, and build files, so anything
//! the hub runs there (git for a badge, a close check, a review diff, gh)
//! could run code the builder planted. Every command the hub runs with
//! such a folder as its working directory or its `git -C` target goes
//! through [`command`], which wraps it in that folder's sandbox (the
//! builder's own masks), or refuses it when the sandbox is not there.
//!
//! The registry is process-wide: folders are registered by the hub that
//! owns the builder, when it cuts the folder, spawns a session there, and
//! opens its state (so a restarted hub confines them before it runs any
//! git). A folder once confined stays confined for the process's life.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{PoisonError, RwLock};

/// How a confined folder's commands run: the sandbox's argv prefix (its
/// program first, ending in `--`), or why there is none (then they do not
/// run at all).
pub type Sandbox = Result<Vec<String>, String>;

static FOLDERS: RwLock<Vec<(PathBuf, Sandbox)>> = RwLock::new(Vec::new());

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// `path` with `.` and `..` resolved lexically (no filesystem access), so
/// the form the hub passes around matches what it registered even when a
/// component has since become a symlink.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Both forms a folder is known by: as given (lexically normalized) and
/// with symlinks resolved. A builder can replace its folder, or a parent
/// it owns, with a symlink to somewhere else; matching only the resolved
/// form would then let the hub's next command there run unconfined.
fn forms(path: &Path) -> Vec<PathBuf> {
    let mut forms = vec![lexical(path), canonical(path)];
    forms.dedup();
    forms
}

/// Confine `folder` (and everything under it) to `sandbox`, replacing what
/// it had. Registered under the path as given and its resolved form.
pub fn set(folder: &Path, sandbox: Sandbox) {
    let mut folders = FOLDERS.write().unwrap_or_else(PoisonError::into_inner);
    for root in forms(folder) {
        match folders.iter_mut().find(|(r, _)| *r == root) {
            Some((_, was)) => *was = sandbox.clone(),
            None => folders.push((root, sandbox.clone())),
        }
    }
}

/// The sandbox of the confined folder `dir` lies in (the innermost one),
/// or `None` when `dir` is in none. `dir` matches by the path as given or
/// by its resolved form, so a folder swapped for a symlink stays confined.
pub fn of(dir: &Path) -> Option<Sandbox> {
    let candidates = forms(dir);
    let folders = FOLDERS.read().unwrap_or_else(PoisonError::into_inner);
    folders
        .iter()
        .filter(|(root, _)| candidates.iter().any(|d| d.starts_with(root)))
        .max_by_key(|(root, _)| root.components().count())
        .map(|(_, sandbox)| sandbox.clone())
}

/// Whether `dir` lies in a confined folder.
pub fn confined(dir: &Path) -> bool {
    of(dir).is_some()
}

/// The folder a command works in: `dir`, or for git the target of its
/// `-C` options (each relative to the one before).
fn targets<'a>(
    program: &OsStr,
    dir: &Path,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> Vec<PathBuf> {
    let mut found = vec![dir.to_path_buf()];
    let is_git = Path::new(program).file_name().is_some_and(|n| n == "git");
    if is_git {
        let mut at = dir.to_path_buf();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "-C" {
                let Some(next) = args.next() else { break };
                at = at.join(next);
                found.push(at.clone());
            }
        }
    }
    found
}

/// `program args...` run in `dir`, as a [`Command`] with its arguments
/// set: wrapped in the sandbox of the confined folder `dir` (or a `git
/// -C` target) lies in, plain when in none; refused when that folder's
/// sandbox is unavailable. The caller sets the working directory.
pub fn command<I, S>(program: &OsStr, dir: &Path, args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let sandbox = targets(program, dir, args.iter().map(AsRef::as_ref))
        .iter()
        .filter_map(|t| of(t))
        // Refused beats any sandbox: a target without one does not run.
        .reduce(|a, b| if a.is_err() { a } else { b });
    match sandbox {
        None => {
            let mut command = Command::new(program);
            command.args(&args);
            Ok(command)
        }
        Some(Err(why)) => Err(format!(
            "{} runs nothing outside a spec builder's sandbox: {why}",
            dir.display()
        )),
        Some(Ok(prefix)) => {
            let (bwrap, rest) = prefix
                .split_first()
                .ok_or_else(|| "an empty sandbox".to_owned())?;
            let mut command = Command::new(bwrap);
            command.args(rest).arg(program).args(&args);
            Ok(command)
        }
    }
}

/// `git -C dir`, through [`command`]: add its arguments.
pub fn git(dir: &Path) -> Result<Command, String> {
    command(OsStr::new("git"), dir, [OsStr::new("-C"), dir.as_os_str()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_confined_folder_wraps_its_commands_and_a_refused_one_runs_none() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapped = tmp.path().join("wrapped");
        let refused = tmp.path().join("refused");
        let free = tmp.path().join("free");
        for d in [&wrapped, &refused, &free] {
            std::fs::create_dir(d).unwrap();
        }
        set(
            &wrapped,
            Ok(vec!["/usr/bin/bwrap".into(), "--x".into(), "--".into()]),
        );
        set(&refused, Err("no bwrap".into()));
        let argv = |c: &Command| {
            std::iter::once(c.get_program())
                .chain(c.get_args())
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let git = OsStr::new("git");
        let c = command(git, &wrapped.join("sub"), ["status"]).unwrap();
        assert_eq!(argv(&c), ["/usr/bin/bwrap", "--x", "--", "git", "status"]);
        // Through `-C` from elsewhere.
        let target = wrapped.to_string_lossy().into_owned();
        let c = command(git, Path::new("/"), ["-C", &target, "status"]).unwrap();
        assert_eq!(argv(&c)[0], "/usr/bin/bwrap");
        let c = command(git, &free, ["status"]).unwrap();
        assert_eq!(argv(&c), ["git", "status"]);
        let target = refused.to_string_lossy().into_owned();
        assert!(command(git, Path::new("/"), ["-C", &target, "log"]).is_err());
        assert!(command(OsStr::new("gh"), &refused, ["pr", "view"]).is_err());
        // Other programs go by their working directory only.
        let c = command(OsStr::new("gh"), &free, ["-C", &target]).unwrap();
        assert_eq!(argv(&c)[0], "gh");
    }

    #[test]
    fn a_confined_folder_swapped_for_a_symlink_stays_confined() {
        let tmp = tempfile::tempdir().unwrap();
        let clone = tmp.path().join("clone");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&clone).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        set(
            &clone,
            Ok(vec!["/usr/bin/bwrap".into(), "--y".into(), "--".into()]),
        );
        // The builder moves its clone away and leaves a symlink to a repo
        // it owns at the same path.
        std::fs::rename(&clone, tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &clone).unwrap();
        assert!(confined(&clone), "the swapped path escaped confinement");
        let git = git(&clone).unwrap();
        assert_eq!(git.get_program(), "/usr/bin/bwrap");
        let sub = clone.join("sub").join("..").join("x");
        assert!(confined(&sub));
        assert!(!confined(&elsewhere.join("..").join("unrelated")));
    }
}
