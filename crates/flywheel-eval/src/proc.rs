use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const TAIL_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq)]
pub struct Ran {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub secs: f64,
    pub tail: String,
}

impl Ran {
    pub fn passed(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    pub fn describe(&self) -> String {
        match (self.code, self.timed_out) {
            (_, true) => format!("timed out after {:.0}s", self.secs),
            (Some(c), _) => format!("exit {c}"),
            (None, _) => "killed by a signal".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "with", rename_all = "snake_case")]
pub enum Locking {
    #[default]
    None,
    Flock(PathBuf),
    Lease {
        fw: PathBuf,
        endpoint: Vec<String>,
        resource: String,
        shared: bool,
        ttl: String,
        wait: String,
        note: String,
        flock: Option<PathBuf>,
    },
    Chain(Vec<Locking>),
}

impl Locking {
    pub fn prefix(&self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Flock(path) => vec!["flock".into(), path.display().to_string()],
            Self::Lease {
                fw,
                endpoint,
                resource,
                shared,
                ttl,
                wait,
                note,
                flock,
            } => {
                let mut argv = vec![
                    fw.display().to_string(),
                    "hub".into(),
                    "lease".into(),
                    "run".into(),
                    resource.clone(),
                    "--ttl".into(),
                    ttl.clone(),
                    "--wait".into(),
                    wait.clone(),
                    "--note".into(),
                    note.clone(),
                ];
                if *shared {
                    argv.push("--shared".into());
                }
                if let Some(lock) = flock {
                    argv.push("--or-flock".into());
                    argv.push(lock.display().to_string());
                }
                argv.extend(endpoint.iter().cloned());
                argv.push("--".into());
                argv
            }
            Self::Chain(all) => all.iter().flat_map(Self::prefix).collect(),
        }
    }
}

pub struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    pub fn exclusive(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Spec<'a> {
    pub argv: Vec<String>,
    pub cwd: Option<&'a Path>,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
    pub timeout: Option<Duration>,
    pub log: Option<&'a Path>,
    pub locking: Locking,
}

impl Spec<'_> {
    pub fn shell(cmd: &str) -> Self {
        Self {
            argv: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
            ..Self::default()
        }
    }
}

fn tail_of(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let start = bytes.len().saturating_sub(TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

pub fn run(spec: &Spec<'_>) -> std::io::Result<Ran> {
    let mut argv = spec.locking.prefix();
    argv.extend(spec.argv.iter().cloned());
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty command"))?;
    let scratch;
    let log_path = match spec.log {
        Some(path) => path.to_owned(),
        None => {
            scratch = tempfile::NamedTempFile::new()?;
            scratch.path().to_owned()
        }
    };
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    for key in &spec.unset {
        cmd.env_remove(key);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    // SAFETY: setpgid is async-signal-safe and touches only this child.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let started = Instant::now();
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let pgid = i32::try_from(child.id()).unwrap_or(0);
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if spec.timeout.is_some_and(|t| started.elapsed() >= t) {
            timed_out = true;
            // SAFETY: signalling the group this function created.
            #[cfg(unix)]
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            #[cfg(unix)]
            std::thread::sleep(Duration::from_secs(2));
            #[cfg(unix)]
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = child.kill();
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Ok(Ran {
        code: status.code(),
        timed_out,
        secs: started.elapsed().as_secs_f64(),
        tail: tail_of(&log_path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_captures_and_times_out_the_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let ran = run(&Spec {
            log: Some(&log),
            env: vec![("X".into(), "42".into())],
            ..Spec::shell("echo hello $X; exit 3")
        })
        .unwrap();
        assert_eq!(ran.code, Some(3));
        assert!(!ran.passed());
        assert!(ran.tail.contains("hello 42"));
        let marker = dir.path().join("late");
        let ran = run(&Spec {
            timeout: Some(Duration::from_millis(300)),
            ..Spec::shell(&format!("(sleep 3; touch {}) & sleep 5", marker.display()))
        })
        .unwrap();
        assert!(ran.timed_out);
        std::thread::sleep(Duration::from_secs(4));
        assert!(!marker.exists(), "the background child died with the group");
    }

    #[test]
    fn locking_wraps_the_command() {
        let lease = Locking::Lease {
            fw: "/bin/fw".into(),
            endpoint: vec!["--url".into(), "http://h".into()],
            resource: "cpu:test-suite".into(),
            shared: false,
            ttl: "45m".into(),
            wait: "4h".into(),
            note: "eval".into(),
            flock: Some("/tmp/l".into()),
        };
        let p = lease.prefix();
        assert_eq!(
            &p[..5],
            ["/bin/fw", "hub", "lease", "run", "cpu:test-suite"]
        );
        assert!(p.windows(2).any(|w| w == ["--or-flock", "/tmp/l"]));
        assert_eq!(p.last().unwrap(), "--");
        assert_eq!(
            Locking::Flock("/tmp/l".into()).prefix(),
            ["flock", "/tmp/l"]
        );
    }
}
