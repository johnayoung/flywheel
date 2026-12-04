//! Check watches (backlog #26): the hub runs a command on a period and
//! wakes the watch's owner only when its result calls for it, so an agent
//! watching production sleeps instead of re-arming a monitor every few
//! minutes (88% of lead background wakes were those re-arms).
//!
//! A run is `sh -c COMMAND` in the owner's directory, in its own process
//! group, killed at [`TIMEOUT`]; stdout and stderr go to one file in the
//! state dir (no pipe a stray child can hold open), its tail kept. What
//! wakes the owner ([`On`]): the result changing (`change`, the default:
//! exit status or output differ from the last run), the check starting to
//! fail (`fail`), or passing (`pass`: once, then the watch ends). Output
//! that says the command's credentials expired ([`expired`]) always wakes
//! it, once, whatever `on` says.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

/// The shortest period: a run costs no tokens, only a process.
pub const MIN_EVERY_SECS: u32 = 60;
/// How long one run may take.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// The longest command.
pub const MAX_COMMAND_BYTES: usize = 2000;
/// How much of a run's output is kept (its tail).
pub const TAIL_BYTES: usize = 1500;
/// After [`TIMEOUT`], how long the group gets between SIGTERM and SIGKILL.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// What wakes the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum On {
    /// The exit status or output differs from the last run's.
    #[default]
    Change,
    /// It fails (exits non-zero, times out) after passing, or first.
    Fail,
    /// It passes (exits 0): once, then the watch ends.
    Pass,
}

impl On {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "" | "change" => Ok(Self::Change),
            "fail" => Ok(Self::Fail),
            "pass" => Ok(Self::Pass),
            other => Err(format!("check on {other:?}: change, fail, or pass")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::Fail => "fail",
            Self::Pass => "pass",
        }
    }
}

/// A watch's check: the command, where it runs, and its last result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub command: String,
    /// Where it runs: the owner's directory when it was armed.
    pub dir: std::path::PathBuf,
    #[serde(default)]
    pub on: On,
    /// Runs so far.
    #[serde(default)]
    pub runs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Run>,
}

/// One run's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// Its exit code; `None`: it timed out, was killed, or did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Why it has no exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The tail of its output (stdout and stderr, interleaved).
    pub output: String,
    /// The hash of its whole output, so a change past the tail counts.
    pub digest: String,
    pub at: DateTime<Utc>,
    pub took_ms: u64,
    /// The expired-credentials signature its output matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired: Option<String>,
}

impl Run {
    pub fn passed(&self) -> bool {
        self.exit == Some(0)
    }

    /// The same run with `note` after its output.
    #[must_use]
    pub fn with_note(mut self, note: &str) -> Self {
        if !self.output.is_empty() {
            self.output.push('\n');
        }
        self.output.push_str(note);
        self
    }

    /// `exit 0`, `exit 3`, `timed out after 60s`.
    pub fn status(&self) -> String {
        match (self.exit, &self.error) {
            (Some(code), _) => format!("exit {code}"),
            (None, Some(why)) => why.clone(),
            (None, None) => "no exit code".into(),
        }
    }
}

/// Validate a check's command.
pub fn validate(command: &str) -> Result<(), String> {
    let command = command.trim();
    if command.is_empty() || command.len() > MAX_COMMAND_BYTES {
        return Err(format!(
            "a check's command is 1-{MAX_COMMAND_BYTES} bytes: a shell command whose output \
             is the state to watch"
        ));
    }
    Ok(())
}

/// Run `command` in `dir` with `env`, its output into `out` (truncated
/// first), killed at `timeout`.
pub fn run(
    command: &str,
    dir: &Path,
    env: &[(String, String)],
    out: &Path,
    timeout: Duration,
) -> Run {
    let started = Instant::now();
    let at = Utc::now();
    let finish = |exit: Option<i32>, error: Option<String>| {
        let (output, digest) = read_output(out);
        let expired = expired(&output).map(str::to_owned);
        Run {
            exit,
            error,
            output,
            digest,
            at,
            took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            expired,
        }
    };
    let file = match std::fs::File::create(out) {
        Ok(file) => file,
        Err(e) => return finish(None, Some(format!("cannot write its output: {e}"))),
    };
    let err_file = match file.try_clone() {
        Ok(file) => file,
        Err(e) => return finish(None, Some(format!("cannot write its output: {e}"))),
    };
    // In a spec builder's folder: in its sandbox, or not at all.
    let mut cmd = match crate::confine::command(std::ffi::OsStr::new("sh"), dir, ["-c", command]) {
        Ok(cmd) => cmd,
        Err(why) => return finish(None, Some(format!("did not start: {why}"))),
    };
    cmd.current_dir(dir)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(file)
        .stderr(err_file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return finish(None, Some(format!("did not start: {e}"))),
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(code) => finish(Some(code), None),
                    None => finish(None, Some("killed by a signal".into())),
                };
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                kill_group(&mut child);
                return finish(
                    None,
                    Some(format!("timed out after {}s", timeout.as_secs())),
                );
            }
            Err(e) => {
                kill_group(&mut child);
                return finish(None, Some(format!("lost: {e}")));
            }
        }
    }
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // It leads its own group (`process_group(0)`).
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
        }
        let grace = Instant::now() + KILL_GRACE;
        while Instant::now() < grace {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The tail of the file at `path` (whole lines, lossy UTF-8) and the hash
/// of all of it.
fn read_output(path: &Path) -> (String, String) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (String::new(), String::new());
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => hasher.update(&buf[..n]),
        }
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    let len = file.metadata().map_or(0, |m| m.len());
    let start = len.saturating_sub(TAIL_BYTES as u64);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_ok() {
        let _ = file.take(TAIL_BYTES as u64).read_to_end(&mut tail);
    }
    let mut text = String::from_utf8_lossy(&tail).into_owned();
    if start > 0
        && let Some(cut) = text.find('\n')
    {
        text = format!("...{}", &text[cut..]);
    }
    (text.trim_end().to_owned(), digest)
}

/// Signatures of expired or missing credentials in common CLIs' output
/// (AWS, gcloud, Azure, GitHub, OAuth): what is matched (lowercased), and
/// its name.
const EXPIRED: &[(&str, &str)] = &[
    ("expiredtoken", "AWS ExpiredToken"),
    (
        "the security token included in the request is expired",
        "AWS security token expired",
    ),
    (
        "token has expired and refresh failed",
        "AWS SSO token expired",
    ),
    (
        "the sso session associated with this profile has expired",
        "AWS SSO session expired",
    ),
    ("error loading sso token", "AWS SSO token missing"),
    ("unable to locate credentials", "AWS credentials missing"),
    ("reauthentication required", "reauthentication required"),
    ("gcloud auth login", "gcloud login required"),
    ("invalid_grant", "OAuth invalid_grant"),
    ("az login", "Azure login required"),
    ("gh auth login", "GitHub CLI login required"),
    ("token has expired", "token expired"),
    ("token is expired", "token expired"),
    ("credentials have expired", "credentials expired"),
    ("session has expired", "session expired"),
];

/// The expired-credentials signature `output` shows, if any.
pub fn expired(output: &str) -> Option<&'static str> {
    let lower = output.to_lowercase();
    EXPIRED
        .iter()
        .find(|(needle, _)| lower.contains(needle))
        .map(|(_, name)| *name)
}

/// Why `run` wakes the owner of a check on `on` whose last run was
/// `last`, or `None`.
pub fn wakes(on: On, last: Option<&Run>, run: &Run) -> Option<String> {
    if let Some(sig) = &run.expired
        && last.and_then(|l| l.expired.as_ref()).is_none()
    {
        return Some(format!("credentials: {sig}"));
    }
    match on {
        On::Pass => run.passed().then(|| "passed".into()),
        On::Fail => (!run.passed() && last.is_none_or(Run::passed)).then(|| "failed".into()),
        On::Change => {
            let last = last?;
            if last.exit != run.exit || last.error != run.error {
                Some(format!("{} (was {})", run.status(), last.status()))
            } else if last.digest != run.digest {
                Some("output changed".into())
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(exit: Option<i32>, output: &str) -> Run {
        Run {
            exit,
            error: exit.is_none().then(|| "timed out after 60s".to_owned()),
            output: output.into(),
            digest: Sha256::digest(output.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            at: Utc::now(),
            took_ms: 1,
            expired: expired(output).map(str::to_owned),
        }
    }

    #[test]
    fn a_check_wakes_only_on_what_it_watches_for() {
        let ok = ran(Some(0), "status: healthy");
        let ok2 = ran(Some(0), "status: healthy");
        let degraded = ran(Some(0), "status: degraded");
        let down = ran(Some(1), "connection refused");
        let hung = ran(None, "");
        // change: the first run is the baseline.
        assert_eq!(wakes(On::Change, None, &ok), None);
        assert_eq!(wakes(On::Change, Some(&ok), &ok2), None);
        assert_eq!(
            wakes(On::Change, Some(&ok), &degraded).as_deref(),
            Some("output changed")
        );
        assert_eq!(
            wakes(On::Change, Some(&ok), &down).as_deref(),
            Some("exit 1 (was exit 0)")
        );
        assert_eq!(
            wakes(On::Change, Some(&down), &hung).as_deref(),
            Some("timed out after 60s (was exit 1)")
        );
        // fail: on the way into failing, not on every failing run.
        assert_eq!(wakes(On::Fail, None, &down).as_deref(), Some("failed"));
        assert_eq!(wakes(On::Fail, Some(&ok), &down).as_deref(), Some("failed"));
        assert_eq!(wakes(On::Fail, Some(&down), &hung), None);
        assert_eq!(wakes(On::Fail, Some(&down), &ok), None);
        // pass: the first pass.
        assert_eq!(wakes(On::Pass, Some(&down), &down), None);
        assert_eq!(wakes(On::Pass, Some(&down), &ok).as_deref(), Some("passed"));
        // Expired credentials wake once, whatever it watches for.
        let lapsed = ran(
            Some(255),
            "An error occurred (ExpiredToken) when calling the DescribeStacks operation",
        );
        assert_eq!(
            wakes(On::Pass, Some(&down), &lapsed).as_deref(),
            Some("credentials: AWS ExpiredToken")
        );
        assert_eq!(wakes(On::Fail, Some(&lapsed), &lapsed), None);
        assert_eq!(expired("all good"), None);
    }

    #[test]
    fn a_run_keeps_its_tail_and_dies_at_its_timeout() {
        let dir = std::env::temp_dir().join(format!("fw-check-{}", crate::state::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out");
        let path = vec![("PATH".to_owned(), std::env::var("PATH").unwrap_or_default())];
        let done = run(
            "echo one; echo two >&2; exit 3",
            &dir,
            &path,
            &out,
            Duration::from_secs(10),
        );
        assert_eq!(done.exit, Some(3));
        assert_eq!(done.output, "one\ntwo");
        let long = run(
            "i=0; while [ $i -lt 400 ]; do echo line-$i; i=$((i+1)); done",
            &dir,
            &path,
            &out,
            Duration::from_secs(10),
        );
        assert!(long.output.starts_with("...\n"), "{}", long.output);
        assert!(long.output.ends_with("line-399"));
        assert!(long.output.len() <= TAIL_BYTES + 4);
        let started = Instant::now();
        let slow = run("sleep 30", &dir, &path, &out, Duration::from_millis(300));
        assert_eq!(slow.exit, None);
        assert_eq!(slow.status(), "timed out after 0s");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
