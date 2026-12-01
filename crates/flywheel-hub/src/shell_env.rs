//! The login shell's `PATH` for a hub started outside one. A hub started
//! at boot, by a service manager, or from a terminal profile's command
//! lacks what the user's shell profile adds to `PATH` (`~/.local/bin`,
//! nvm, pyenv, ...), so it finds no agent CLI and its sessions' tools miss
//! commands the user's own terminal has. `fw hub serve` asks the user's
//! shell once, as an interactive login shell, for its environment (the
//! way VS Code's remote server resolves it), and puts the dirs of that
//! `PATH` it lacks first. The `PATH` it was given keeps its order: a dir
//! its caller put first stays ahead of the profile's. The trade: a
//! profile that reorders dirs the given `PATH` already has (`/usr/local/bin`
//! ahead of `/usr/bin`) is not followed. Any failure keeps the `PATH` it
//! has.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the shell may take to start and print its environment.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// Printed before the environment, past whatever the profile prints.
const MARK: &str = "_FLYWHEEL_HUB_ENV_";

/// The `PATH` an interactive login `shell` sets up: run, killed at
/// `timeout`.
pub fn login_path(shell: &Path, timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new(shell);
    cmd.args(["-i", "-l", "-c", &format!("echo {MARK}; env -0")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own group: an interactive shell can start background jobs,
        // and a timeout kills them all.
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{} did not start: {e}", shell.display()))?;
    let mut stdout = child.stdout.take().ok_or("no output")?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                kill_group(&mut child);
                return Err(format!(
                    "{} did not finish within {}s",
                    shell.display(),
                    timeout.as_secs()
                ));
            }
        }
    }
    let bytes = reader.join().unwrap_or_default();
    parse_path(&String::from_utf8_lossy(&bytes))
        .ok_or_else(|| format!("{} printed no PATH", shell.display()))
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // It leads its own group (`process_group(0)`).
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The `PATH` in `env -0` output after [`MARK`].
fn parse_path(output: &str) -> Option<String> {
    let (_, env) = output.rsplit_once(&format!("{MARK}\n"))?;
    env.split('\0')
        .find_map(|entry| entry.strip_prefix("PATH="))
        .map(str::to_owned)
        .filter(|path| !path.is_empty())
}

/// The dirs of `login` that `current` lacks, in `login`'s order and each
/// once, then `current` as it is: the order `current` was given in wins,
/// so a dir its caller put first is never moved behind the profile's.
pub fn merge_paths(login: &str, current: &str) -> String {
    let added = missing_dirs(login, current);
    if added.is_empty() {
        return current.to_owned();
    }
    let mut dirs = added;
    if !current.is_empty() {
        dirs.push(current);
    }
    dirs.join(":")
}

/// The dirs of `login` not in `current`, in `login`'s order, each once.
fn missing_dirs<'a>(login: &'a str, current: &str) -> Vec<&'a str> {
    let mut seen: std::collections::HashSet<&str> = current.split(':').collect();
    login
        .split(':')
        .filter(|dir| !dir.is_empty() && seen.insert(*dir))
        .collect()
}

/// Whether this process was started outside any shell: bash, zsh, and
/// fish set `SHLVL` to 1 or more in every shell they start, so a process
/// started by init, a service manager, or a terminal profile's command has
/// none, or 0.
pub fn outside_a_shell(shlvl: Option<&str>) -> bool {
    shlvl.is_none_or(|level| level.trim().parse::<i64>().unwrap_or(0) <= 0)
}

/// The `PATH` this process should run with, and what to log: `None` when
/// it was started from a shell (its `PATH` is the user's already), has
/// nothing to add, or has no shell to ask.
pub fn resolve() -> Option<(String, String)> {
    if !outside_a_shell(std::env::var("SHLVL").ok().as_deref()) {
        return None;
    }
    let shell = std::env::var_os("SHELL").filter(|s| !s.is_empty())?;
    let current = std::env::var("PATH").unwrap_or_default();
    match login_path(Path::new(&shell), TIMEOUT) {
        Ok(login) => {
            let added = missing_dirs(&login, &current).len();
            (added > 0).then(|| {
                let note = format!(
                    "fw hub: PATH from your login shell ({}): {added} dir{} added",
                    shell.to_string_lossy(),
                    if added == 1 { "" } else { "s" }
                );
                (merge_paths(&login, &current), note)
            })
        }
        Err(why) => Some((
            current,
            format!("fw hub: kept this process's PATH: your login shell's: {why}"),
        )),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn shell(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("shell");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn the_login_path_is_read_past_what_the_profile_prints() {
        let dir = tempfile::tempdir().unwrap();
        // A profile that prints a banner, and a PATH-like variable first.
        let sh = shell(
            dir.path(),
            "echo 'welcome'; echo _FLYWHEEL_HUB_ENV_; \
             printf 'MANPATH=/m\\0PATH=/home/u/.nvm/bin:/usr/bin\\0HOME=/h\\0'",
        );
        assert_eq!(
            login_path(&sh, Duration::from_secs(10)),
            Ok("/home/u/.nvm/bin:/usr/bin".to_owned())
        );
        let none = shell(dir.path(), "echo nothing here");
        assert!(login_path(&none, Duration::from_secs(10)).is_err());
    }

    #[test]
    fn a_shell_that_hangs_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let sh = shell(dir.path(), "sleep 30");
        let started = Instant::now();
        let result = login_path(&sh, Duration::from_millis(300));
        assert!(result.unwrap_err().contains("did not finish"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_a_process_started_outside_a_shell_asks_one() {
        assert!(outside_a_shell(None));
        assert!(outside_a_shell(Some("0")));
        assert!(!outside_a_shell(Some("1")));
        assert!(!outside_a_shell(Some("3")));
    }

    #[test]
    fn only_the_login_dirs_it_lacks_are_added_and_its_order_is_kept() {
        // A caller's dir first (a test's fake agent CLI) stays first: the
        // profile's dirs it already has are not moved ahead of it.
        assert_eq!(
            merge_paths(
                "/home/u/.local/bin:/usr/bin",
                "/fake:/usr/bin:/home/u/.local/bin"
            ),
            "/fake:/usr/bin:/home/u/.local/bin"
        );
        // Dirs it lacks go first, in the login order, each once.
        assert_eq!(
            merge_paths("/a:/usr/bin:/b:/a", "/c:/usr/bin::/a"),
            "/b:/c:/usr/bin::/a"
        );
        assert_eq!(merge_paths("/nvm:/usr/bin", "/usr/bin"), "/nvm:/usr/bin");
        assert_eq!(merge_paths("", "/c"), "/c");
        assert_eq!(merge_paths("/a", ""), "/a");
        assert_eq!(missing_dirs("/a:/b", "/b"), vec!["/a"]);
    }
}
