use flywheel_agents::hosts::{
    DEFAULT_KILL_GRACE, container_group_signal_argv, container_pgid_file, pgid_scoped_command,
    run_signal_blocking,
};
use flywheel_core::deadline_config::{DeadlineClass, resolve_deadlines};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_AGENT_HOME: &str = "/home/agent";
pub const DEFAULT_WORKDIR: &str = "/home/agent/workspace";
pub const DEFAULT_MAX_TAIL_CHARS: usize = 64 * 1024;
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(120);

pub const OWNER_LABEL: &str = "flywheel.owner";
pub const OWNER_LABEL_VALUE: &str = "1";
pub const OWNER_LABEL_SELECTOR: &str = "label=flywheel.owner";

pub const OWNER_HOST_LABEL: &str = "flywheel.owner-host";
pub const OWNER_PID_LABEL: &str = "flywheel.owner-pid";
pub const OWNER_START_LABEL: &str = "flywheel.owner-start";
pub const OWNER_PIDNS_LABEL: &str = "flywheel.owner-pidns";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerIdentity {
    pub host: String,
    pub pid: u32,
    pub start: Option<String>,
    pub pid_namespace: Option<String>,
}

impl OwnerIdentity {
    pub fn current() -> Self {
        let pid = std::process::id();
        Self {
            host: local_hostname(),
            pid,
            start: process_start_time(pid),
            pid_namespace: local_pid_namespace(),
        }
    }

    pub fn labels(&self) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::from([
            (OWNER_HOST_LABEL.to_owned(), self.host.clone()),
            (OWNER_PID_LABEL.to_owned(), self.pid.to_string()),
        ]);
        if let Some(start) = &self.start {
            labels.insert(OWNER_START_LABEL.to_owned(), start.clone());
        }
        if let Some(namespace) = &self.pid_namespace {
            labels.insert(OWNER_PIDNS_LABEL.to_owned(), namespace.clone());
        }
        labels
    }
}

#[cfg(windows)]
pub fn local_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[cfg(unix)]
pub fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for `buf.len()` bytes and gethostname
    // writes at most that many.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

pub fn local_pid_namespace() -> Option<String> {
    std::fs::read_link("/proc/self/ns/pid")
        .ok()
        .map(|target| target.to_string_lossy().into_owned())
}

pub fn process_start_time(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().nth(19).map(str::to_owned)
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only the existence/permission check.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    !is_zombie(pid)
}

#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let after_comm = &stat[stat.rfind(')')? + 1..];
            after_comm.split_whitespace().next()?.chars().next()
        })
        .is_some_and(|state| state == 'Z' || state == 'X')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedContainer {
    pub name: String,
    pub owner_host: String,
    pub owner_pid: String,
    pub owner_start: String,
    pub owner_pid_namespace: String,
}

impl OwnedContainer {
    pub fn owner_is_dead(
        &self,
        local_host: &str,
        local_pid_namespace: &str,
        alive: &dyn Fn(u32) -> bool,
        start_of: &dyn Fn(u32) -> Option<String>,
    ) -> bool {
        if self.owner_host.is_empty() && self.owner_pid.is_empty() {
            return true;
        }
        if self.owner_host != local_host || self.owner_pid_namespace != local_pid_namespace {
            return false;
        }
        let Ok(pid) = self.owner_pid.parse::<u32>() else {
            return false;
        };
        if !alive(pid) {
            return true;
        }
        if self.owner_start.is_empty() {
            return false;
        }
        match start_of(pid) {
            Some(start) => start != self.owner_start,
            None => false,
        }
    }
}

const WAIT_POLL: Duration = Duration::from_millis(10);

pub fn default_management_timeout() -> Option<Duration> {
    resolve_deadlines(std::iter::empty()).duration_for_class(DeadlineClass::DockerManagement)
}

#[derive(Debug, thiserror::Error)]
pub enum DockerError {
    #[error("docker {subcommand} timed out after {}s", timeout.as_secs_f64())]
    Timeout {
        subcommand: String,
        timeout: Duration,
    },
    #[error("docker {subcommand} failed: {source}")]
    Spawn {
        subcommand: String,
        #[source]
        source: std::io::Error,
    },
    #[error("docker {subcommand} failed (exit {exit_code}): {detail}")]
    Failed {
        subcommand: String,
        exit_code: i32,
        detail: String,
    },
    #[error("image {image:?} not found locally; build it first")]
    ImageNotFound { image: String },
    #[error(
        "UID mismatch: image {image:?} was built with UID {image_uid}, but the host expects \
         {expected_uid}. Rebuild the image with --build-arg AGENT_UID={expected_uid}, or pass \
         container_uid={image_uid} to match the image."
    )]
    UidMismatch {
        image: String,
        image_uid: u32,
        expected_uid: u32,
    },
    #[error("docker exec timed out after {}s", timeout.as_secs_f64())]
    ExecTimeout { timeout: Duration },
    #[error("container env {key:?} cannot be passed to docker: {reason}")]
    InvalidEnv { key: String, reason: &'static str },
    #[error("could not write the docker env file: {source}")]
    EnvFile {
        #[source]
        source: std::io::Error,
    },
}

impl DockerError {
    pub fn is_timeout(&self) -> bool {
        matches!(
            self,
            DockerError::Timeout { .. } | DockerError::ExecTimeout { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeMount {
    pub host_path: String,
    pub sandbox_path: String,
    pub readonly: bool,
}

impl VolumeMount {
    pub fn new(host_path: impl Into<String>, sandbox_path: impl Into<String>) -> Self {
        Self {
            host_path: host_path.into(),
            sandbox_path: sandbox_path.into(),
            readonly: false,
        }
    }

    pub fn readonly(mut self) -> Self {
        self.readonly = true;
        self
    }

    pub fn to_flag(&self) -> String {
        let suffix = if self.readonly { ":ro" } else { "" };
        format!("{}:{}{suffix}", self.host_path, self.sandbox_path)
    }
}

struct BoundedTail {
    max_chars: usize,
    sep: &'static str,
    text: String,
}

impl BoundedTail {
    fn new(max_chars: usize, sep: &'static str) -> Self {
        Self {
            max_chars,
            sep,
            text: String::new(),
        }
    }

    fn push(&mut self, chunk: &str) {
        if !self.text.is_empty() {
            self.text.push_str(self.sep);
        }
        self.text.push_str(chunk);
        let len = self.text.chars().count();
        if len > self.max_chars {
            let keep_from = self
                .text
                .char_indices()
                .nth(len - self.max_chars)
                .map(|(index, _)| index)
                .unwrap_or(self.text.len());
            self.text.drain(..keep_from);
        }
    }

    fn into_string(self) -> String {
        self.text
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunSpec {
    pub name: String,
    pub image: String,
    pub env: BTreeMap<String, String>,
    pub mounts: Vec<VolumeMount>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub networks: Vec<String>,
    pub groups: Vec<String>,
    pub devices: Vec<String>,
    pub cpus: Option<f64>,
    pub labels: BTreeMap<String, String>,
    pub command: Vec<String>,
}

impl RunSpec {
    pub fn new(name: impl Into<String>, image: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            image: image.into(),
            ..Self::default()
        }
    }

    pub fn with_command(mut self, command: Vec<String>) -> Self {
        self.command = command;
        self
    }

    pub fn with_networks(mut self, networks: Vec<String>) -> Self {
        self.networks = networks;
        self
    }

    pub fn with_mounts(mut self, mounts: Vec<VolumeMount>) -> Self {
        self.mounts = mounts;
        self
    }

    pub fn with_workdir(mut self, workdir: impl Into<String>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    pub fn with_user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }

    pub fn with_labels(mut self, labels: BTreeMap<String, String>) -> Self {
        self.labels = labels;
        self
    }
}

pub fn render_env_file(env: &BTreeMap<String, String>) -> Result<String, DockerError> {
    let mut text = String::new();
    for (key, value) in env {
        let invalid = |reason| DockerError::InvalidEnv {
            key: key.clone(),
            reason,
        };
        if key.is_empty() {
            return Err(invalid("empty name"));
        }
        if key.starts_with('#') || key.starts_with('\u{feff}') {
            return Err(invalid("name starts with '#' or a byte-order mark"));
        }
        if key
            .chars()
            .any(|c| c == '=' || c.is_whitespace() || c.is_control())
        {
            return Err(invalid(
                "name contains '=', whitespace, or a control character",
            ));
        }
        if value.contains(['\n', '\r', '\0']) {
            return Err(invalid("value contains a line break or NUL"));
        }
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    Ok(text)
}

pub fn build_run_argv(spec: &RunSpec, env_file: Option<&Path>) -> Vec<String> {
    let mut argv: Vec<String> = ["docker", "run", "-d", "--name"]
        .into_iter()
        .map(String::from)
        .collect();
    argv.push(spec.name.clone());
    if let Some(env_file) = env_file {
        argv.push("--env-file".into());
        argv.push(env_file.to_string_lossy().into_owned());
    }
    for mount in &spec.mounts {
        argv.push("-v".into());
        argv.push(mount.to_flag());
    }
    if let Some(workdir) = &spec.workdir {
        argv.push("-w".into());
        argv.push(workdir.clone());
    }
    if let Some(user) = &spec.user {
        argv.push("--user".into());
        argv.push(user.clone());
    }
    for network in &spec.networks {
        argv.push("--network".into());
        argv.push(network.clone());
    }
    for group in &spec.groups {
        argv.push("--group-add".into());
        argv.push(group.clone());
    }
    for device in &spec.devices {
        argv.push("--device".into());
        argv.push(device.clone());
    }
    if let Some(cpus) = spec.cpus {
        argv.push("--cpus".into());
        argv.push(format!("{cpus:?}"));
    }
    for (key, value) in &spec.labels {
        argv.push("--label".into());
        argv.push(format!("{key}={value}"));
    }
    argv.push(spec.image.clone());
    argv.extend(spec.command.iter().cloned());
    argv
}

pub fn build_exec_argv(
    name: &str,
    command: &str,
    interactive: bool,
    cwd: Option<&str>,
    pgid_file: Option<&str>,
) -> Vec<String> {
    let mut argv: Vec<String> = vec!["docker".into(), "exec".into()];
    if interactive {
        argv.push("-i".into());
    }
    if let Some(cwd) = cwd {
        argv.push("-w".into());
        argv.push(cwd.into());
    }
    argv.push(name.into());
    let shell: Vec<String> = vec!["sh".into(), "-c".into(), command.into()];
    match pgid_file {
        Some(pgid_file) => argv.extend(pgid_scoped_command(pgid_file, &shell)),
        None => argv.extend(shell),
    }
    argv
}

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    pub max_tail_chars: Option<usize>,
    pub timeout: Option<Duration>,
    pub kill_grace: Option<Duration>,
}

#[cfg(unix)]
fn status_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(-1)
}

#[cfg(not(unix))]
fn status_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

fn wait_until(child: &Mutex<Child>, deadline: Option<Instant>) -> Option<ExitStatus> {
    loop {
        let mut guard = child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = guard.kill();
            let _ = guard.wait();
            return None;
        }
        drop(guard);
        thread::sleep(WAIT_POLL);
    }
}

fn terminate_in_container_tree(
    child: &Mutex<Child>,
    term_argv: &[String],
    kill_argv: &[String],
    grace: Duration,
) {
    run_signal_blocking(term_argv);
    let grace_deadline = Instant::now() + grace;
    loop {
        let mut guard = child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !matches!(guard.try_wait(), Ok(None)) || Instant::now() >= grace_deadline {
            break;
        }
        drop(guard);
        thread::sleep(WAIT_POLL);
    }
    run_signal_blocking(kill_argv);
    let mut guard = child
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = guard.kill();
}

fn drain_to_end<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = reader.read_to_end(&mut buffer);
        buffer
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Docker {
    program: Vec<String>,
}

impl Default for Docker {
    fn default() -> Self {
        Self::new()
    }
}

impl Docker {
    pub fn new() -> Self {
        Self {
            program: vec!["docker".into()],
        }
    }

    pub fn with_program(program: Vec<String>) -> Self {
        assert!(
            !program.is_empty(),
            "Docker::with_program requires a non-empty argv prefix"
        );
        Self { program }
    }

    pub fn program(&self) -> &[String] {
        &self.program
    }

    fn rebase(&self, argv: Vec<String>) -> Vec<String> {
        let mut rebased = self.program.clone();
        rebased.extend(argv.into_iter().skip(1));
        rebased
    }

    fn run(&self, argv: Vec<String>, timeout: Option<Duration>) -> Result<String, DockerError> {
        let subcommand = argv.get(1).cloned().unwrap_or_default();
        let argv = self.rebase(argv);
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| DockerError::Spawn {
                subcommand: subcommand.clone(),
                source,
            })?;
        let stdout = child.stdout.take().map(drain_to_end);
        let stderr = child.stderr.take().map(drain_to_end);
        let child = Mutex::new(child);
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let status = wait_until(&child, deadline);
        let stdout = stdout
            .and_then(|handle| handle.join().ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let stderr = stderr
            .and_then(|handle| handle.join().ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let Some(status) = status else {
            return Err(DockerError::Timeout {
                subcommand,
                timeout: timeout.unwrap_or_default(),
            });
        };
        if !status.success() {
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            };
            return Err(DockerError::Failed {
                subcommand,
                exit_code: status_code(status),
                detail,
            });
        }
        Ok(stdout)
    }

    fn run_best_effort(
        &self,
        argv: Vec<String>,
        timeout: Option<Duration>,
    ) -> Result<Option<String>, DockerError> {
        match self.run(argv, timeout) {
            Ok(out) => Ok(Some(out)),
            Err(err) if err.is_timeout() => Err(err),
            Err(_) => Ok(None),
        }
    }

    pub fn image_exists(
        &self,
        image: &str,
        timeout: Option<Duration>,
    ) -> Result<bool, DockerError> {
        let argv = strings(&["docker", "image", "inspect", image, "--format", "{{.Id}}"]);
        Ok(self.run_best_effort(argv, timeout)?.is_some())
    }

    pub fn check_image_uid(
        &self,
        image: &str,
        expected_uid: u32,
        timeout: Option<Duration>,
    ) -> Result<(), DockerError> {
        let argv = strings(&[
            "docker",
            "image",
            "inspect",
            image,
            "--format",
            "{{.Config.User}}",
        ]);
        let out = match self.run(argv, timeout) {
            Ok(out) => out,
            Err(err) if err.is_timeout() => return Err(err),
            Err(_) => {
                return Err(DockerError::ImageNotFound {
                    image: image.to_owned(),
                });
            }
        };
        let user = out.trim();
        if user.is_empty() {
            return Ok(());
        }
        let uid_part = user.split(':').next().unwrap_or_default();
        let Ok(image_uid) = uid_part.parse::<u32>() else {
            return Ok(());
        };
        if image_uid != expected_uid {
            return Err(DockerError::UidMismatch {
                image: image.to_owned(),
                image_uid,
                expected_uid,
            });
        }
        Ok(())
    }

    pub fn start_container(
        &self,
        spec: &RunSpec,
        timeout: Option<Duration>,
    ) -> Result<String, DockerError> {
        let mut labelled = spec.clone();
        labelled
            .labels
            .entry(OWNER_LABEL.to_owned())
            .or_insert_with(|| OWNER_LABEL_VALUE.to_owned());
        let identity = OwnerIdentity::current().labels();
        if !identity.keys().any(|key| labelled.labels.contains_key(key)) {
            labelled.labels.extend(identity);
        }
        let env_file = if labelled.env.is_empty() {
            None
        } else {
            let contents = render_env_file(&labelled.env)?;
            let mut file = tempfile::Builder::new()
                .prefix("flywheel-docker-env-")
                .tempfile()
                .map_err(|source| DockerError::EnvFile { source })?;
            file.write_all(contents.as_bytes())
                .and_then(|()| file.flush())
                .map_err(|source| DockerError::EnvFile { source })?;
            Some(file)
        };
        let argv = build_run_argv(
            &labelled,
            env_file.as_ref().map(tempfile::NamedTempFile::path),
        );
        let out = self.run(argv, timeout)?;
        drop(env_file);
        Ok(out.trim().to_owned())
    }

    pub fn exec_in_container(
        &self,
        name: &str,
        command: &str,
        options: ExecOptions,
        mut on_line: Option<&mut dyn FnMut(&str)>,
    ) -> Result<ExecResult, DockerError> {
        let pgid_file = container_pgid_file("exec");
        let argv = self.rebase(build_exec_argv(
            name,
            command,
            options.stdin.is_some(),
            options.cwd.as_deref(),
            Some(&pgid_file),
        ));
        let term_argv = container_group_signal_argv(&self.program, name, &pgid_file, "TERM");
        let kill_argv = container_group_signal_argv(&self.program, name, &pgid_file, "KILL");
        let kill_grace = options.kill_grace.unwrap_or(DEFAULT_KILL_GRACE);
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(if options.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| DockerError::Spawn {
                subcommand: "exec".into(),
                source,
            })?;

        let max_tail = options.max_tail_chars.unwrap_or(DEFAULT_MAX_TAIL_CHARS);
        let mut stdout_tail = BoundedTail::new(max_tail, "\n");

        let stdin_thread = match (options.stdin, child.stdin.take()) {
            (Some(payload), Some(mut pipe)) => Some(thread::spawn(move || {
                let _ = pipe.write_all(payload.as_bytes());
                let _ = pipe.flush();
            })),
            _ => None,
        };
        let stderr_thread = child.stderr.take().map(|stderr| {
            thread::spawn(move || {
                let mut tail = BoundedTail::new(max_tail, "");
                let mut reader = stderr;
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => tail.push(&String::from_utf8_lossy(&chunk[..n])),
                    }
                }
                tail.into_string()
            })
        });
        let stdout = child.stdout.take();
        let child = Arc::new(Mutex::new(child));

        let timed_out = Arc::new(AtomicBool::new(false));
        let (cancel_tx, cancel_rx) = mpsc::channel::<()>();
        let watchdog = options.timeout.map(|timeout| {
            let child = Arc::clone(&child);
            let timed_out = Arc::clone(&timed_out);
            thread::spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = cancel_rx.recv_timeout(timeout) {
                    timed_out.store(true, Ordering::SeqCst);
                    terminate_in_container_tree(&child, &term_argv, &kill_argv, kill_grace);
                }
            })
        });

        if let Some(stdout) = stdout {
            let mut reader = BufReader::with_capacity(64 * 1024, stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let mut line = String::from_utf8_lossy(&raw).into_owned();
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                stdout_tail.push(&line);
                if let Some(observer) = on_line.as_mut() {
                    observer(&line);
                }
            }
        }
        let status = wait_until(&child, None);
        drop(cancel_tx);
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }
        if let Some(handle) = stdin_thread {
            let _ = handle.join();
        }
        let stderr = stderr_thread
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();

        if timed_out.load(Ordering::SeqCst) || status.is_none() {
            return Err(DockerError::ExecTimeout {
                timeout: options.timeout.unwrap_or_default(),
            });
        }
        Ok(ExecResult {
            stdout: stdout_tail.into_string(),
            stderr,
            exit_code: status.map(status_code).unwrap_or(-1),
        })
    }

    pub fn network_exists(
        &self,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<bool, DockerError> {
        let argv = strings(&["docker", "network", "inspect", name, "--format", "{{.Id}}"]);
        Ok(self.run_best_effort(argv, timeout)?.is_some())
    }

    pub fn ensure_internal_network(
        &self,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<(), DockerError> {
        if self.network_exists(name, timeout)? {
            return Ok(());
        }
        self.run(
            strings(&["docker", "network", "create", "--internal", name]),
            timeout,
        )?;
        Ok(())
    }

    pub fn remove_container(
        &self,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<(), DockerError> {
        if let Err(stop_err) = self.run_best_effort(strings(&["docker", "stop", name]), timeout) {
            return match self.force_remove_container(name, timeout) {
                Ok(()) => Ok(()),
                Err(_) => Err(stop_err),
            };
        }
        self.run_best_effort(strings(&["docker", "rm", name]), timeout)?;
        Ok(())
    }

    pub fn force_remove_container(
        &self,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<(), DockerError> {
        self.run_best_effort(strings(&["docker", "rm", "-f", name]), timeout)?;
        Ok(())
    }

    pub fn list_owned_containers(
        &self,
        timeout: Option<Duration>,
    ) -> Result<Vec<String>, DockerError> {
        let argv = strings(&[
            "docker",
            "ps",
            "-a",
            "--filter",
            OWNER_LABEL_SELECTOR,
            "--format",
            "{{.Names}}",
        ]);
        let Some(out) = self.run_best_effort(argv, timeout)? else {
            return Ok(Vec::new());
        };
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(String::from)
            .collect())
    }

    pub fn list_owned_container_owners(
        &self,
        timeout: Option<Duration>,
    ) -> Result<Vec<OwnedContainer>, DockerError> {
        let format = format!(
            "{{{{.Names}}}}\t{{{{.Label \"{OWNER_HOST_LABEL}\"}}}}\t{{{{.Label \"{OWNER_PID_LABEL}\"}}}}\t{{{{.Label \"{OWNER_START_LABEL}\"}}}}\t{{{{.Label \"{OWNER_PIDNS_LABEL}\"}}}}"
        );
        let argv = vec![
            "docker".to_owned(),
            "ps".to_owned(),
            "-a".to_owned(),
            "--filter".to_owned(),
            OWNER_LABEL_SELECTOR.to_owned(),
            "--format".to_owned(),
            format,
        ];
        let Some(out) = self.run_best_effort(argv, timeout)? else {
            return Ok(Vec::new());
        };
        Ok(out
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t').map(str::trim);
                let name = fields.next().filter(|n| !n.is_empty())?;
                let mut next = || fields.next().unwrap_or("").to_owned();
                Some(OwnedContainer {
                    name: name.to_owned(),
                    owner_host: next(),
                    owner_pid: next(),
                    owner_start: next(),
                    owner_pid_namespace: next(),
                })
            })
            .collect())
    }

    pub fn reap_orphan_containers(
        &self,
        active: &BTreeSet<String>,
        timeout: Option<Duration>,
    ) -> Result<Vec<String>, DockerError> {
        self.reap_orphan_containers_in(
            active,
            timeout,
            &local_hostname(),
            &local_pid_namespace().unwrap_or_default(),
        )
    }

    fn reap_orphan_containers_in(
        &self,
        active: &BTreeSet<String>,
        timeout: Option<Duration>,
        local_host: &str,
        local_namespace: &str,
    ) -> Result<Vec<String>, DockerError> {
        let mut reaped = Vec::new();
        for container in self.list_owned_container_owners(timeout)? {
            if active.contains(&container.name)
                || !container.owner_is_dead(
                    local_host,
                    local_namespace,
                    &pid_alive,
                    &process_start_time,
                )
            {
                continue;
            }
            self.force_remove_container(&container.name, timeout)?;
            reaped.push(container.name);
        }
        Ok(reaped)
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[derive(Debug, Default)]
pub struct CleanupRegistry {
    registered: Mutex<BTreeMap<String, Option<Duration>>>,
}

static GLOBAL_REGISTRY: OnceLock<Arc<CleanupRegistry>> = OnceLock::new();

extern "C" fn flush_global_registry_at_exit() {
    flush_cleanup_registry();
}

impl CleanupRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global() -> Arc<CleanupRegistry> {
        Arc::clone(GLOBAL_REGISTRY.get_or_init(|| {
            // SAFETY: `atexit` registers a plain `extern "C" fn` with no
            // captured state; the handler only touches the `OnceLock`-backed
            // registry and spawns `docker`, both valid at exit time.
            unsafe {
                libc::atexit(flush_global_registry_at_exit);
            }
            Arc::new(CleanupRegistry::new())
        }))
    }

    pub fn register(&self, name: impl Into<String>, timeout: Option<Duration>) {
        self.lock().insert(name.into(), timeout);
    }

    pub fn unregister(&self, name: &str) {
        self.lock().remove(name);
    }

    pub fn active_names(&self) -> BTreeSet<String> {
        self.lock().keys().cloned().collect()
    }

    pub fn flush(&self, docker: &Docker) -> Vec<(String, Result<(), DockerError>)> {
        let registered: Vec<(String, Option<Duration>)> =
            std::mem::take(&mut *self.lock()).into_iter().collect();
        registered
            .into_iter()
            .map(|(name, timeout)| {
                let outcome = docker.force_remove_container(&name, timeout);
                (name, outcome)
            })
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Option<Duration>>> {
        self.registered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub fn register_container_cleanup(name: impl Into<String>, timeout: Option<Duration>) {
    CleanupRegistry::global().register(name, timeout);
}

pub fn active_container_names() -> BTreeSet<String> {
    match GLOBAL_REGISTRY.get() {
        Some(registry) => registry.active_names(),
        None => BTreeSet::new(),
    }
}

pub fn flush_cleanup_registry() {
    if let Some(registry) = GLOBAL_REGISTRY.get() {
        let _ = registry.flush(&Docker::new());
    }
}

pub fn reap_container_orphans(log: &dyn Fn(&str)) {
    reap_container_orphans_with(&Docker::new(), log);
}

fn reap_container_orphans_with(docker: &Docker, log: &dyn Fn(&str)) {
    match docker.reap_orphan_containers(&active_container_names(), default_management_timeout()) {
        Ok(reaped) => {
            for name in reaped {
                log(&format!("Reaped orphan container {name}"));
            }
        }
        Err(err) => log(&format!("Container orphan reap skipped ({err})")),
    }
}

#[must_use = "dropping the handle immediately waits for the reap to finish"]
pub struct OrphanReap {
    handle: Option<thread::JoinHandle<()>>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for OrphanReap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrphanReap")
            .field("running", &self.handle.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for OrphanReap {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            (self.log)("Container orphan reap panicked");
        }
    }
}

pub fn spawn_container_orphan_reap(log: Arc<dyn Fn(&str) + Send + Sync>) -> OrphanReap {
    spawn_container_orphan_reap_with(&Docker::new(), log)
}

fn spawn_container_orphan_reap_with(
    docker: &Docker,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> OrphanReap {
    let thread_docker = docker.clone();
    let thread_log = Arc::clone(&log);
    let spawned = thread::Builder::new()
        .name("flywheel-orphan-reap".to_owned())
        .spawn(move || reap_container_orphans_with(&thread_docker, &*thread_log));
    if let Ok(handle) = spawned {
        return OrphanReap {
            handle: Some(handle),
            log,
        };
    }
    reap_container_orphans_with(docker, &*log);
    OrphanReap { handle: None, log }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::path::{Path, PathBuf};

    pub(crate) fn scripted_docker(dir: &Path, body: &str) -> (Docker, PathBuf) {
        let log = dir.join("docker.log");
        let script = dir.join("docker.sh");
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprev=''\nfor arg in \"$@\"; do\n  \
             if [ \"$prev\" = '--env-file' ]; then cat \"$arg\" >> '{}'; fi\n  prev=\"$arg\"\ndone\n\
             {body}\nexit 0\n",
            log.display(),
            env_file_copy(&log).display()
        );
        std::fs::write(&script, text).unwrap();
        (
            Docker::with_program(vec![
                "/bin/sh".to_owned(),
                script.to_string_lossy().into_owned(),
            ]),
            log,
        )
    }

    pub(crate) const HAPPY_BODY: &str = r#"case "$1 $2" in
  "image inspect") echo "" ;;
  "network inspect") exit 1 ;;
  "run -d") echo cid-123 ;;
esac"#;

    pub(crate) const HANG_BODY: &str = "exec sleep 30";

    pub(crate) fn env_file_copy(log: &Path) -> PathBuf {
        log.with_extension("envfile")
    }

    pub(crate) fn recorded_env(log: &Path) -> BTreeMap<String, String> {
        std::fs::read_to_string(env_file_copy(log))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (key, value) = line.split_once('=').unwrap();
                (key.to_owned(), value.to_owned())
            })
            .collect()
    }

    pub(crate) fn recorded_calls(log: &Path) -> Vec<Vec<String>> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|line| line.split(' ').map(String::from).collect())
            .collect()
    }

    pub(crate) fn docker_available() -> bool {
        Docker::new()
            .run(strings(&["docker", "info"]), Some(Duration::from_secs(10)))
            .is_ok()
    }

    pub(crate) fn skip_docker_unavailable() {
        let test = std::thread::current()
            .name()
            .unwrap_or("unknown")
            .to_owned();
        eprintln!("SKIP docker-unavailable: {test}");
        if let Some(log) = std::env::var_os("FLYWHEEL_TEST_SKIP_LOG")
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
        {
            use std::io::Write;
            let line = format!(
                "docker-unavailable {}/{}::{test}\n",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_CRATE_NAME")
            );
            let _ = file.write_all(line.as_bytes());
        }
    }

    macro_rules! require_docker {
        () => {
            if !$crate::docker::testing::docker_available() {
                $crate::docker::testing::skip_docker_unavailable();
                return;
            }
        };
    }
    pub(crate) use require_docker;

    pub(crate) fn live_lock() -> std::sync::MutexGuard<'static, ()> {
        static LIVE_DAEMON: Mutex<()> = Mutex::new(());
        LIVE_DAEMON
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn unique_name(prefix: &str) -> String {
        format!(
            "{prefix}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::testing::{
        HANG_BODY, HAPPY_BODY, live_lock, recorded_calls, recorded_env, require_docker,
        scripted_docker, unique_name,
    };
    use super::*;
    use flywheel_core::deadline_config::DEFAULT_DOCKER_MANAGEMENT_SECONDS;
    use std::path::Path;

    const TINY: Option<Duration> = Some(Duration::from_millis(200));
    const FAST: Option<Duration> = Some(Duration::from_secs(30));
    const WALL_BUDGET: Duration = Duration::from_secs(15);
    const ALPINE: &str = "alpine:latest";

    fn sv(items: &[&str]) -> Vec<String> {
        strings(items)
    }

    #[test]
    fn build_run_argv_minimal() {
        assert_eq!(
            build_run_argv(&RunSpec::new("box", "img"), None),
            sv(&["docker", "run", "-d", "--name", "box", "img"])
        );
    }

    #[test]
    fn build_run_argv_full_flag_order() {
        let mut spec = RunSpec::new("box", "img");
        spec.env.insert("ANTHROPIC_API_KEY".into(), "x".into());
        spec.mounts.push(VolumeMount::new("/h", "/s"));
        spec.workdir = Some("/s".into());
        spec.user = Some("1000:1000".into());
        spec.networks = sv(&["netA", "netB"]);
        spec.groups = sv(&["docker", "999"]);
        spec.devices = sv(&["/dev/kvm"]);
        spec.cpus = Some(1.5);
        assert_eq!(
            build_run_argv(&spec, Some(Path::new("/tmp/env"))),
            sv(&[
                "docker",
                "run",
                "-d",
                "--name",
                "box",
                "--env-file",
                "/tmp/env",
                "-v",
                "/h:/s",
                "-w",
                "/s",
                "--user",
                "1000:1000",
                "--network",
                "netA",
                "--network",
                "netB",
                "--group-add",
                "docker",
                "--group-add",
                "999",
                "--device",
                "/dev/kvm",
                "--cpus",
                "1.5",
                "img",
            ])
        );
    }

    #[test]
    fn render_env_file_writes_one_verbatim_line_per_entry() {
        let env = BTreeMap::from([
            ("B".to_owned(), " spaced = value ".to_owned()),
            ("A".to_owned(), String::new()),
            ("C".to_owned(), "a=b#c'\"$HOME".to_owned()),
        ]);
        assert_eq!(
            render_env_file(&env).unwrap(),
            "A=\nB= spaced = value \nC=a=b#c'\"$HOME\n"
        );
        assert_eq!(render_env_file(&BTreeMap::new()).unwrap(), "");
    }

    #[test]
    fn render_env_file_refuses_what_docker_cannot_read_back_without_echoing_values() {
        for (key, value) in [
            ("", "v"),
            ("#K", "v"),
            ("\u{feff}K", "v"),
            ("A=B", "v"),
            ("A B", "v"),
            ("A\tB", "v"),
            ("A\u{1}", "v"),
            ("K", "secret\nline"),
            ("K", "secret\r"),
            ("K", "secret\0"),
        ] {
            let env = BTreeMap::from([(key.to_owned(), value.to_owned())]);
            let err = render_env_file(&env).unwrap_err();
            assert!(
                matches!(&err, DockerError::InvalidEnv { key: k, .. } if k == key),
                "{key:?}: {err:?}"
            );
            assert!(!err.to_string().contains("secret"), "{err}");
        }
    }

    #[test]
    fn start_container_refuses_an_unrepresentable_env_before_running_docker() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HAPPY_BODY);
        let mut spec = RunSpec::new("flywheel-task-bad-env", "img");
        spec.env.insert("K".into(), "two\nlines".into());
        let err = docker.start_container(&spec, FAST).unwrap_err();
        assert!(matches!(err, DockerError::InvalidEnv { .. }), "{err:?}");
        assert!(recorded_calls(&log).is_empty());
    }

    #[test]
    fn build_run_argv_whole_cpus_keep_a_decimal_point() {
        let mut spec = RunSpec::new("box", "img");
        spec.cpus = Some(2.0);
        let argv = build_run_argv(&spec, None);
        assert_eq!(argv[argv.len() - 2], "2.0");
    }

    #[test]
    fn build_run_argv_appends_command_override() {
        let spec = RunSpec::new("box", "alpine").with_command(sv(&["sleep", "infinity"]));
        assert_eq!(
            build_run_argv(&spec, None),
            sv(&[
                "docker", "run", "-d", "--name", "box", "alpine", "sleep", "infinity"
            ])
        );
    }

    #[test]
    fn orphan_reap_is_silent_without_a_docker_binary_or_daemon() {
        let lines = Mutex::new(Vec::<String>::new());
        let log = |line: &str| lines.lock().unwrap().push(line.to_owned());
        let missing = Docker::with_program(sv(&["/nonexistent/flywheel-test/docker"]));
        reap_container_orphans_with(&missing, &log);
        let no_daemon = Docker::with_program(sv(&["/bin/sh", "-c", "exit 1", "docker"]));
        reap_container_orphans_with(&no_daemon, &log);
        assert!(
            lines.lock().unwrap().is_empty(),
            "{:?}",
            lines.lock().unwrap()
        );
    }

    #[test]
    fn build_exec_argv_buffered_vs_stdin() {
        assert_eq!(
            build_exec_argv("box", "ls", false, None, None),
            sv(&["docker", "exec", "box", "sh", "-c", "ls"])
        );
        assert_eq!(
            build_exec_argv("box", "claude -p -", true, Some("/s"), None),
            sv(&[
                "docker",
                "exec",
                "-i",
                "-w",
                "/s",
                "box",
                "sh",
                "-c",
                "claude -p -"
            ])
        );
    }

    #[test]
    fn build_exec_argv_wraps_the_command_in_a_recorded_process_group() {
        let argv = build_exec_argv("box", "make setup", false, None, Some("/tmp/x.pgid"));
        let mut expected = sv(&["docker", "exec", "box"]);
        expected.extend(pgid_scoped_command(
            "/tmp/x.pgid",
            &sv(&["sh", "-c", "make setup"]),
        ));
        assert_eq!(argv, expected);
        assert_eq!(argv[3..5], ["/bin/sh", "-c"]);
        assert_eq!(
            argv[argv.len() - 4..],
            ["/tmp/x.pgid", "sh", "-c", "make setup"]
        );
    }

    #[test]
    fn exec_timeout_signals_the_in_container_group_before_killing_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let body = r#"case "$1" in exec) case "$*" in *flywheel-signal*) ;; *) exec sleep 30 ;; esac ;; esac"#;
        let (docker, log) = scripted_docker(dir.path(), body);
        let started = Instant::now();
        let err = docker
            .exec_in_container(
                "box",
                "make setup",
                ExecOptions {
                    timeout: Some(Duration::from_millis(300)),
                    kill_grace: Some(Duration::from_millis(100)),
                    ..ExecOptions::default()
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, DockerError::ExecTimeout { .. }));
        assert!(started.elapsed() < WALL_BUDGET);
        let calls = recorded_calls(&log);
        let execs: Vec<_> = calls.iter().filter(|call| call[0] == "exec").collect();
        assert_eq!(execs.len(), 3, "{calls:?}");
        assert!(execs.iter().all(|call| call[1] == "box"));
        let pgid_file = execs[0]
            .iter()
            .find(|arg| arg.starts_with("/tmp/flywheel-exec-"))
            .expect("the exec records its process group")
            .clone();
        let signals: Vec<&str> = calls
            .iter()
            .filter(|call| call.len() >= 3 && call[call.len() - 3] == "flywheel-signal")
            .map(|call| {
                assert_eq!(call[call.len() - 2], pgid_file);
                call[call.len() - 1].as_str()
            })
            .collect();
        assert_eq!(signals, ["TERM", "KILL"]);
    }

    #[test]
    fn volume_mount_flag_readonly() {
        assert_eq!(VolumeMount::new("/h", "/s").to_flag(), "/h:/s");
        assert_eq!(
            VolumeMount::new("/h", "/s").readonly().to_flag(),
            "/h:/s:ro"
        );
    }

    #[test]
    fn bounded_tail_retains_only_the_last_chars() {
        let mut tail = BoundedTail::new(5, "");
        tail.push("abcdef");
        tail.push("gh");
        assert_eq!(tail.into_string(), "defgh");
    }

    #[test]
    fn bounded_tail_joins_lines_with_separator() {
        let mut tail = BoundedTail::new(100, "\n");
        tail.push("one");
        tail.push("two");
        assert_eq!(tail.into_string(), "one\ntwo");
    }

    #[test]
    fn bounded_tail_counts_characters_not_bytes() {
        let mut tail = BoundedTail::new(3, "");
        tail.push("ab\u{e9}\u{e8}\u{ea}");
        assert_eq!(tail.into_string(), "\u{e9}\u{e8}\u{ea}");
    }

    #[test]
    fn selector_and_marker_share_one_identifier() {
        assert_eq!(OWNER_LABEL_SELECTOR, format!("label={OWNER_LABEL}"));
        assert!(OWNER_LABEL.starts_with("flywheel."));
    }

    fn flag_values_of<'a>(argv: &'a [String], flag: &str) -> Vec<&'a str> {
        argv.iter()
            .enumerate()
            .filter(|(_, token)| *token == flag)
            .map(|(index, _)| argv[index + 1].as_str())
            .collect()
    }

    fn labels_from_argv(argv: &[String]) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::new();
        for (index, token) in argv.iter().enumerate() {
            if token == "--label" {
                let (key, value) = argv[index + 1].split_once('=').unwrap();
                labels.insert(key.to_owned(), value.to_owned());
            }
        }
        labels
    }

    fn selects(selector: &str, labels: &BTreeMap<String, String>) -> bool {
        let rest = selector.strip_prefix("label=").unwrap();
        match rest.split_once('=') {
            Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
            None => labels.contains_key(rest),
        }
    }

    #[test]
    fn build_run_argv_emits_owner_label_before_image() {
        let spec = RunSpec::new("box", "img").with_labels(BTreeMap::from([(
            OWNER_LABEL.into(),
            OWNER_LABEL_VALUE.into(),
        )]));
        let argv = build_run_argv(&spec, None);
        let label_at = argv.iter().position(|t| t == "--label").unwrap();
        let image_at = argv.iter().position(|t| t == "img").unwrap();
        assert!(label_at < image_at);
        assert!(selects(OWNER_LABEL_SELECTOR, &labels_from_argv(&argv)));
    }

    #[test]
    fn start_container_always_carries_owner_marker() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HAPPY_BODY);
        let cid = docker
            .start_container(&RunSpec::new("flywheel-task-deadbeef", "img"), FAST)
            .unwrap();
        assert_eq!(cid, "cid-123");
        let calls = recorded_calls(&log);
        let labels = labels_from_argv(&calls[0]);
        assert_eq!(
            labels.get(OWNER_LABEL).map(String::as_str),
            Some(OWNER_LABEL_VALUE)
        );
        assert!(selects(OWNER_LABEL_SELECTOR, &labels));
        let me = OwnerIdentity::current();
        for (key, value) in me.labels() {
            assert_eq!(labels.get(&key), Some(&value), "{key}");
        }
    }

    #[test]
    fn start_container_owner_marker_survives_caller_labels() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HAPPY_BODY);
        let spec = RunSpec::new("flywheel-task-1", "img")
            .with_labels(BTreeMap::from([("com.example.app".into(), "x".into())]));
        docker.start_container(&spec, FAST).unwrap();
        let labels = labels_from_argv(&recorded_calls(&log)[0]);
        assert_eq!(
            labels.get(OWNER_LABEL).map(String::as_str),
            Some(OWNER_LABEL_VALUE)
        );
        assert_eq!(labels.get("com.example.app").map(String::as_str), Some("x"));
    }

    #[test]
    fn start_container_keeps_env_values_off_the_command_line() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HAPPY_BODY);
        let mut spec = RunSpec::new("flywheel-task-env", "img");
        spec.env
            .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "sk-ant-oat-secret".into());
        spec.env.insert("HOME".into(), "/home/agent".into());
        docker.start_container(&spec, FAST).unwrap();
        let calls = recorded_calls(&log);
        assert_eq!(calls.len(), 1);
        for token in &calls[0] {
            assert!(
                !token.contains("sk-ant-oat-secret") && !token.contains("/home/agent"),
                "env value on the docker argv: {token:?} in {:?}",
                calls[0]
            );
        }
        assert_eq!(
            recorded_env(&log),
            BTreeMap::from([
                (
                    "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
                    "sk-ant-oat-secret".to_owned()
                ),
                ("HOME".to_owned(), "/home/agent".to_owned()),
            ])
        );
        let file = flag_values_of(&calls[0], "--env-file");
        assert_eq!(file.len(), 1, "{:?}", calls[0]);
        assert!(
            !Path::new(file[0]).exists(),
            "the env file is removed once docker run returns"
        );
    }

    #[test]
    fn unmarked_and_foreign_labelled_containers_are_not_selected() {
        assert!(!selects(
            OWNER_LABEL_SELECTOR,
            &labels_from_argv(&build_run_argv(&RunSpec::new("other", "img"), None))
        ));
        let foreign = RunSpec::new("foreign", "img")
            .with_labels(BTreeMap::from([("com.example.owner".into(), "x".into())]));
        assert!(!selects(
            OWNER_LABEL_SELECTOR,
            &labels_from_argv(&build_run_argv(&foreign, None))
        ));
    }

    #[test]
    fn default_management_timeout_is_finite_and_matches_core() {
        let ceiling = default_management_timeout().unwrap();
        assert!(ceiling > Duration::ZERO);
        assert_eq!(
            ceiling,
            Duration::from_secs_f64(DEFAULT_DOCKER_MANAGEMENT_SECONDS)
        );
    }

    fn management_primitives(docker: &Docker) -> Vec<(&'static str, Result<(), DockerError>)> {
        vec![
            ("image_exists", docker.image_exists("img", TINY).map(|_| ())),
            ("check_image_uid", docker.check_image_uid("img", 1000, TINY)),
            (
                "network_exists",
                docker.network_exists("net", TINY).map(|_| ()),
            ),
            (
                "ensure_internal_network",
                docker.ensure_internal_network("net", TINY),
            ),
            ("remove_container", docker.remove_container("box", TINY)),
            (
                "force_remove_container",
                docker.force_remove_container("box", TINY),
            ),
            (
                "list_owned_containers",
                docker.list_owned_containers(TINY).map(|_| ()),
            ),
            (
                "reap_orphan_containers",
                docker
                    .reap_orphan_containers(&BTreeSet::new(), TINY)
                    .map(|_| ()),
            ),
        ]
    }

    #[test]
    fn management_primitives_surface_timeout_when_dockerd_hangs() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), HANG_BODY);
        for (name, outcome) in management_primitives(&docker) {
            let started = Instant::now();
            let err = outcome.expect_err(name);
            assert!(err.is_timeout(), "{name}: {err}");
            assert!(started.elapsed() < WALL_BUDGET, "{name} wedged");
        }
    }

    #[test]
    fn timeout_error_names_the_subcommand_and_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), HANG_BODY);
        let err = docker.image_exists("img", TINY).unwrap_err();
        assert_eq!(err.to_string(), "docker image timed out after 0.2s");
    }

    #[test]
    fn unbounded_opt_out_runs_without_a_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), HAPPY_BODY);
        assert!(docker.image_exists("img", None).unwrap());
        assert!(!docker.network_exists("net", None).unwrap());
    }

    #[test]
    fn start_container_timeout_bound_is_120s() {
        assert_eq!(DEFAULT_START_TIMEOUT, Duration::from_secs(120));
    }

    fn uid_docker(dir: &std::path::Path, user: &str) -> Docker {
        let body = format!("case \"$1 $2\" in \"image inspect\") echo \"{user}\" ;; esac");
        scripted_docker(dir, &body).0
    }

    #[test]
    fn check_image_uid_compares_numeric_user() {
        let dir = tempfile::tempdir().unwrap();
        let docker = uid_docker(dir.path(), "1000:1000");
        docker.check_image_uid("img", 1000, FAST).unwrap();
        let err = docker.check_image_uid("img", 1001, FAST).unwrap_err();
        assert!(matches!(
            err,
            DockerError::UidMismatch {
                image_uid: 1000,
                expected_uid: 1001,
                ..
            }
        ));
        assert!(err.to_string().contains("--build-arg AGENT_UID=1001"));
    }

    #[test]
    fn check_image_uid_allows_named_or_absent_user() {
        let dir = tempfile::tempdir().unwrap();
        uid_docker(dir.path(), "agent")
            .check_image_uid("img", 1, FAST)
            .unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        uid_docker(dir2.path(), "")
            .check_image_uid("img", 1, FAST)
            .unwrap();
    }

    #[test]
    fn check_image_uid_missing_image_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), "exit 1");
        let err = docker.check_image_uid("ghost", 1000, FAST).unwrap_err();
        assert!(matches!(err, DockerError::ImageNotFound { .. }));
        assert_eq!(
            err.to_string(),
            "image \"ghost\" not found locally; build it first"
        );
    }

    #[test]
    fn failed_run_reports_exit_code_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), "echo boom >&2; exit 7");
        let err = docker
            .run(sv(&["docker", "network", "create", "x"]), FAST)
            .unwrap_err();
        assert_eq!(err.to_string(), "docker network failed (exit 7): boom");
        assert!(!err.is_timeout());
    }

    #[test]
    fn list_owned_containers_is_empty_on_ordinary_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), "exit 1");
        assert!(docker.list_owned_containers(FAST).unwrap().is_empty());
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!pid_alive(pid));
        pid
    }

    #[test]
    fn reap_removes_only_containers_whose_owner_is_provably_dead() {
        let dir = tempfile::tempdir().unwrap();
        let host = local_hostname();
        let me = std::process::id();
        let my_start = process_start_time(me).unwrap_or_default();
        let ns = local_pid_namespace().unwrap_or_default();
        let dead = dead_pid();
        let listing = [
            "keep-legacy-active\t\t\t\t".to_owned(),
            "reap-legacy\t\t\t\t".to_owned(),
            format!("keep-other-host\t{host}-elsewhere\t{dead}\t\t{ns}"),
            format!("keep-other-pidns\t{host}\t{dead}\t\tpid:[1]{ns}"),
            format!("reap-dead-owner\t{host}\t{dead}\t\t{ns}"),
            format!("keep-live-owner\t{host}\t{me}\t{my_start}\t{ns}"),
            format!("keep-garbled-pid\t{host}\tnot-a-pid\t\t{ns}"),
        ];
        let listing_file = dir.path().join("ps.out");
        std::fs::write(&listing_file, listing.join("\n") + "\n").unwrap();
        let body = format!(
            r#"case "$1" in ps) cat '{}' ;; esac"#,
            listing_file.display()
        );
        let (docker, log) = scripted_docker(dir.path(), &body);
        let active = BTreeSet::from(["keep-legacy-active".to_owned()]);
        assert_eq!(
            docker.reap_orphan_containers(&active, FAST).unwrap(),
            vec!["reap-legacy", "reap-dead-owner"]
        );
        let calls = recorded_calls(&log);
        assert_eq!(
            &calls[0][..5],
            &sv(&["ps", "-a", "--filter", OWNER_LABEL_SELECTOR, "--format"])
        );
        assert_eq!(calls[1], sv(&["rm", "-f", "reap-legacy"]));
        assert_eq!(calls[2], sv(&["rm", "-f", "reap-dead-owner"]));
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn spawned_reap_returns_before_docker_answers_and_finishes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let ns = local_pid_namespace().unwrap_or_default();
        let listing_file = dir.path().join("ps.out");
        std::fs::write(
            &listing_file,
            format!(
                "reap-dead-owner\t{}\t{}\t\t{ns}\n",
                local_hostname(),
                dead_pid()
            ),
        )
        .unwrap();
        let body = format!(
            r#"case "$1" in ps) sleep 1; cat '{}' ;; esac"#,
            listing_file.display()
        );
        let (docker, log) = scripted_docker(dir.path(), &body);
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let started = Instant::now();
        let reap = spawn_container_orphan_reap_with(
            &docker,
            Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_owned())),
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "spawning the reap must not wait for docker ({:?})",
            started.elapsed()
        );
        drop(reap);
        let calls = recorded_calls(&log);
        assert_eq!(calls.last().unwrap(), &sv(&["rm", "-f", "reap-dead-owner"]));
        assert_eq!(
            *lines.lock().unwrap(),
            vec!["Reaped orphan container reap-dead-owner".to_owned()]
        );
    }

    #[test]
    fn owner_liveness_rules() {
        let container = |host: &str, pid: &str, start: &str| OwnedContainer {
            name: "c".to_owned(),
            owner_host: host.to_owned(),
            owner_pid: pid.to_owned(),
            owner_start: start.to_owned(),
            owner_pid_namespace: if host.is_empty() {
                String::new()
            } else {
                "ns".to_owned()
            },
        };
        let alive = |pid: u32| pid == 42;
        let start_of = |pid: u32| (pid == 42).then(|| "1000".to_owned());
        assert!(container("", "", "").owner_is_dead("h", "ns", &alive, &start_of));
        assert!(!container("other", "7", "").owner_is_dead("h", "ns", &alive, &start_of));
        assert!(container("h", "7", "").owner_is_dead("h", "ns", &alive, &start_of));
        assert!(!container("h", "42", "1000").owner_is_dead("h", "ns", &alive, &start_of));
        assert!(!container("h", "42", "").owner_is_dead("h", "ns", &alive, &start_of));
        assert!(container("h", "42", "999").owner_is_dead("h", "ns", &alive, &start_of));
        let mut foreign_ns = container("h", "7", "");
        foreign_ns.owner_pid_namespace = "other-ns".to_owned();
        assert!(!foreign_ns.owner_is_dead("h", "ns", &alive, &start_of));
        assert!(!container("h", "x", "").owner_is_dead("h", "ns", &alive, &start_of));
    }

    #[test]
    fn owner_identity_reads_this_process() {
        let me = OwnerIdentity::current();
        assert_eq!(me.pid, std::process::id());
        assert!(!me.host.is_empty());
        assert!(pid_alive(me.pid));
        if std::path::Path::new("/proc/self/stat").exists() {
            assert_eq!(me.start, process_start_time(me.pid));
            assert!(
                me.start
                    .as_deref()
                    .is_some_and(|s| s.parse::<u64>().is_ok())
            );
        }
        let labels = me.labels();
        assert_eq!(labels[OWNER_PID_LABEL], me.pid.to_string());
        assert_eq!(labels[OWNER_HOST_LABEL], me.host);
        if std::path::Path::new("/proc/self/ns/pid").exists() {
            assert!(labels[OWNER_PIDNS_LABEL].starts_with("pid:["));
        }
    }

    #[test]
    fn remove_container_issues_stop_then_rm_and_swallows_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), "exit 1");
        docker.remove_container("box", FAST).unwrap();
        assert_eq!(
            recorded_calls(&log),
            vec![sv(&["stop", "box"]), sv(&["rm", "box"])]
        );
    }

    #[test]
    fn remove_container_force_removes_when_the_stop_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) =
            scripted_docker(dir.path(), r#"case "$1" in stop) exec sleep 30 ;; esac"#);
        let started = Instant::now();
        docker.remove_container("box", TINY).unwrap();
        assert!(started.elapsed() < WALL_BUDGET);
        assert_eq!(
            recorded_calls(&log),
            vec![sv(&["stop", "box"]), sv(&["rm", "-f", "box"])]
        );
    }

    #[test]
    fn remove_container_reports_the_stop_timeout_when_the_force_remove_also_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HANG_BODY);
        let started = Instant::now();
        let err = docker.remove_container("box", TINY).unwrap_err();
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(err.is_timeout());
        assert!(err.to_string().contains("docker stop"), "{err}");
        assert_eq!(
            recorded_calls(&log),
            vec![sv(&["stop", "box"]), sv(&["rm", "-f", "box"])]
        );
    }

    #[test]
    fn cleanup_registry_flushes_registered_then_clears() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), "");
        let registry = CleanupRegistry::new();
        registry.register("c1", FAST);
        registry.register("c2", FAST);
        assert_eq!(
            registry.active_names(),
            BTreeSet::from(["c1".to_owned(), "c2".to_owned()])
        );
        let outcomes = registry.flush(&docker);
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|(_, outcome)| outcome.is_ok()));
        assert_eq!(
            recorded_calls(&log),
            vec![sv(&["rm", "-f", "c1"]), sv(&["rm", "-f", "c2"])]
        );
        assert!(registry.flush(&docker).is_empty());
        assert!(registry.active_names().is_empty());
    }

    #[test]
    fn unregister_drops_from_registry() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), "");
        let registry = CleanupRegistry::new();
        registry.register("c3", FAST);
        registry.unregister("c3");
        assert!(registry.flush(&docker).is_empty());
        assert!(recorded_calls(&log).is_empty());
    }

    #[test]
    fn flush_reports_a_timeout_instead_of_raising() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, _) = scripted_docker(dir.path(), HANG_BODY);
        let registry = CleanupRegistry::new();
        registry.register("wedged", TINY);
        let started = Instant::now();
        let outcomes = registry.flush(&docker);
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(outcomes[0].1.as_ref().unwrap_err().is_timeout());
    }

    #[test]
    fn global_registry_is_a_single_instance() {
        let a = CleanupRegistry::global();
        let b = CleanupRegistry::global();
        assert!(Arc::ptr_eq(&a, &b));
        register_container_cleanup("global-probe", FAST);
        assert!(active_container_names().contains("global-probe"));
        a.unregister("global-probe");
        assert!(!active_container_names().contains("global-probe"));
    }

    fn env_file_mode_body(out: &Path, run_tail: &str) -> String {
        format!(
            "prev=''\nfor arg in \"$@\"; do\n  if [ \"$prev\" = '--env-file' ]; then \
             ls -l \"$arg\" | cut -c1-10 > '{}'; fi\n  prev=\"$arg\"\ndone\n\
             case \"$1\" in run) {run_tail} ;; esac",
            out.display()
        )
    }

    #[test]
    fn start_container_env_file_is_readable_by_its_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let mode = dir.path().join("mode");
        let (docker, _) = scripted_docker(dir.path(), &env_file_mode_body(&mode, "echo cid-1"));
        let mut spec = RunSpec::new("flywheel-task-mode", "img");
        spec.env
            .insert("ANTHROPIC_API_KEY".into(), "sk-ant-x".into());
        docker.start_container(&spec, FAST).unwrap();
        assert_eq!(std::fs::read_to_string(&mode).unwrap().trim(), "-rw-------");
    }

    #[test]
    fn start_container_removes_the_env_file_when_docker_run_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mode = dir.path().join("mode");
        let (docker, log) = scripted_docker(
            dir.path(),
            &env_file_mode_body(&mode, "echo 'no such image' >&2; exit 125"),
        );
        let mut spec = RunSpec::new("flywheel-task-fail", "img");
        spec.env
            .insert("ANTHROPIC_API_KEY".into(), "sk-ant-x".into());
        let err = docker.start_container(&spec, FAST).unwrap_err();
        assert!(
            matches!(err, DockerError::Failed { exit_code: 125, .. }),
            "{err:?}"
        );
        let calls = recorded_calls(&log);
        let file = flag_values_of(&calls[0], "--env-file");
        assert_eq!(file.len(), 1, "{:?}", calls[0]);
        assert!(mode.exists(), "the client saw the env file");
        assert!(
            !Path::new(file[0]).exists(),
            "the env file outlived a failed docker run"
        );
    }

    #[test]
    fn start_container_without_env_passes_no_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(dir.path(), HAPPY_BODY);
        docker
            .start_container(&RunSpec::new("flywheel-task-noenv", "img"), FAST)
            .unwrap();
        let calls = recorded_calls(&log);
        assert!(
            flag_values_of(&calls[0], "--env-file").is_empty(),
            "{:?}",
            calls[0]
        );
    }

    #[test]
    fn owner_labels_carry_the_start_time_and_namespace_when_observable() {
        let me = OwnerIdentity::current();
        let labels = me.labels();
        assert_eq!(labels.get(OWNER_START_LABEL), me.start.as_ref());
        assert_eq!(labels.get(OWNER_PIDNS_LABEL), me.pid_namespace.as_ref());
        let identity = OwnerIdentity {
            host: "h".into(),
            pid: 7,
            start: Some("1234".into()),
            pid_namespace: Some("pid:[1]".into()),
        };
        assert_eq!(
            identity.labels(),
            BTreeMap::from([
                (OWNER_HOST_LABEL.to_owned(), "h".to_owned()),
                (OWNER_PID_LABEL.to_owned(), "7".to_owned()),
                (OWNER_START_LABEL.to_owned(), "1234".to_owned()),
                (OWNER_PIDNS_LABEL.to_owned(), "pid:[1]".to_owned()),
            ])
        );
    }

    #[test]
    fn process_start_time_reads_past_a_parenthesised_command_name() {
        use std::os::unix::process::CommandExt;
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let tricky = dir.path().join("x) 1 2 3 4 5 6");
        std::os::unix::fs::symlink("/bin/sleep", &tricky).unwrap();
        let mut plain = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut paren = std::process::Command::new(&tricky)
            .arg0("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WALL_BUDGET;
        while !std::fs::read_to_string(format!("/proc/{}/stat", paren.id()))
            .unwrap_or_default()
            .contains("(x) 1 2 3 4 5 6)")
        {
            assert!(Instant::now() < deadline, "exec never took effect");
            thread::sleep(Duration::from_millis(5));
        }
        let ticks = |pid: u32| -> u64 { process_start_time(pid).unwrap().parse().unwrap() };
        let mine = ticks(std::process::id());
        let plain_start = ticks(plain.id());
        let paren_start = ticks(paren.id());
        let _ = plain.kill();
        let _ = paren.kill();
        let _ = plain.wait();
        let _ = paren.wait();
        assert!(mine <= plain_start, "{mine} > {plain_start}");
        assert!(plain_start <= paren_start, "{plain_start} > {paren_start}");
    }

    #[test]
    fn pid_alive_counts_a_process_it_may_not_signal_and_never_pid_zero() {
        assert!(pid_alive(1));
        assert!(!pid_alive(0));
        assert!(!pid_alive(u32::MAX));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pid_alive_reads_an_unreaped_zombie_as_dead() {
        // SAFETY: the child only calls _exit(2), async-signal-safe.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: leave the child at once, running no Rust teardown.
            unsafe { libc::_exit(0) };
        }
        let upid = u32::try_from(pid).unwrap();
        let deadline = Instant::now() + WALL_BUDGET;
        let zombie = loop {
            if is_zombie(upid) {
                break true;
            }
            if Instant::now() > deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        };
        // SAFETY: probing a pid this test owns (not yet reaped).
        let probed = unsafe { libc::kill(pid, 0) };
        let alive = pid_alive(upid);
        let mut status = 0;
        // SAFETY: reap the child this test forked.
        unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert!(zombie, "the child never became a zombie");
        assert_eq!(probed, 0, "kill(pid, 0) answers for a zombie");
        assert!(!alive, "a zombie owner read as alive");
    }

    #[test]
    fn owner_liveness_keeps_partial_identities_and_unreadable_start_times() {
        let container = |host: &str, pid: &str, start: &str, ns: &str| OwnedContainer {
            name: "c".to_owned(),
            owner_host: host.to_owned(),
            owner_pid: pid.to_owned(),
            owner_start: start.to_owned(),
            owner_pid_namespace: ns.to_owned(),
        };
        let alive = |pid: u32| pid == 42;
        let unreadable = |_pid: u32| None;
        assert!(!container("", "7", "", "").owner_is_dead("h", "", &alive, &unreadable));
        assert!(!container("h", "", "", "ns").owner_is_dead("h", "ns", &alive, &unreadable));
        assert!(!container("h", "42", "1000", "ns").owner_is_dead("h", "ns", &alive, &unreadable));
    }

    #[test]
    fn is_timeout_covers_both_timeout_shapes_only() {
        assert!(
            DockerError::ExecTimeout {
                timeout: Duration::from_secs(1)
            }
            .is_timeout()
        );
        assert!(
            DockerError::Timeout {
                subcommand: "rm".into(),
                timeout: Duration::from_secs(1)
            }
            .is_timeout()
        );
        assert!(
            !DockerError::Failed {
                subcommand: "rm".into(),
                exit_code: 1,
                detail: String::new()
            }
            .is_timeout()
        );
    }

    #[test]
    fn ensure_internal_network_surfaces_a_failed_create() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) = scripted_docker(
            dir.path(),
            r#"case "$1 $2" in
  "network inspect") exit 1 ;;
  "network create") echo 'permission denied' >&2; exit 1 ;;
esac"#,
        );
        let err = docker
            .ensure_internal_network("flywheel-internal", FAST)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("docker network failed (exit 1): permission denied"),
            "{err}"
        );
        assert_eq!(
            recorded_calls(&log)[1],
            sv(&["network", "create", "--internal", "flywheel-internal"])
        );
    }

    #[test]
    fn remove_container_propagates_a_rm_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let (docker, log) =
            scripted_docker(dir.path(), r#"case "$1" in rm) exec sleep 30 ;; esac"#);
        let started = Instant::now();
        let err = docker.remove_container("box", TINY).unwrap_err();
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(err.is_timeout());
        assert!(err.to_string().starts_with("docker rm timed out"), "{err}");
        assert_eq!(
            recorded_calls(&log),
            vec![sv(&["stop", "box"]), sv(&["rm", "box"])]
        );
    }

    #[test]
    fn reap_propagates_a_force_remove_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let listing_file = dir.path().join("ps.out");
        std::fs::write(&listing_file, "reap-legacy\t\t\t\t\n").unwrap();
        let body = format!(
            r#"case "$1" in ps) cat '{}' ;; rm) exec sleep 30 ;; esac"#,
            listing_file.display()
        );
        let (docker, log) = scripted_docker(dir.path(), &body);
        let started = Instant::now();
        let err = docker
            .reap_orphan_containers(&BTreeSet::new(), TINY)
            .unwrap_err();
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(err.is_timeout(), "{err}");
        assert_eq!(recorded_calls(&log)[1], sv(&["rm", "-f", "reap-legacy"]));
    }

    const EXIT_FLUSH_CHILD_ENV: &str = "FLYWHEEL_TEST_EXIT_FLUSH_LOG";

    #[test]
    fn exit_flush_child_registers_a_container() {
        if std::env::var_os(EXIT_FLUSH_CHILD_ENV).is_some() {
            register_container_cleanup("exit-flush-probe", FAST);
        }
    }

    #[test]
    fn global_registry_is_flushed_at_process_exit() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = dir.path().join("docker.log");
        let script = bin.join("docker");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(
            &script,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "docker::tests::exit_flush_child_registers_a_container",
                "--test-threads=1",
            ])
            .env(EXIT_FLUSH_CHILD_ENV, &log)
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "rm -f exit-flush-probe\n"
        );
    }

    struct LiveContainer {
        docker: Docker,
        name: String,
    }

    impl LiveContainer {
        fn start(spec: RunSpec) -> Self {
            let docker = Docker::new();
            let name = spec.name.clone();
            docker
                .start_container(&spec, Some(DEFAULT_START_TIMEOUT))
                .unwrap();
            Self { docker, name }
        }

        fn alpine() -> Self {
            Self::start(
                RunSpec::new(unique_name("flywheel-test"), ALPINE)
                    .with_command(sv(&["sleep", "infinity"])),
            )
        }

        fn exec(&self, command: &str, options: ExecOptions) -> ExecResult {
            self.docker
                .exec_in_container(&self.name, command, options, None)
                .unwrap()
        }
    }

    impl Drop for LiveContainer {
        fn drop(&mut self) {
            let _ = self
                .docker
                .force_remove_container(&self.name, default_management_timeout());
        }
    }

    #[test]
    fn live_exec_streams_lines_and_returns_exit_code() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let mut lines = Vec::new();
        let mut observe = |line: &str| lines.push(line.to_owned());
        let result = container
            .docker
            .exec_in_container(
                &container.name,
                "printf 'a\\nb\\nc\\n'",
                ExecOptions::default(),
                Some(&mut observe),
            )
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(lines, vec!["a", "b", "c"]);
        assert_eq!(result.stdout, "a\nb\nc");
    }

    #[test]
    fn live_env_file_delivers_values_verbatim_into_the_container() {
        require_docker!();
        let _daemon = live_lock();
        let mut spec = RunSpec::new(unique_name("flywheel-test"), ALPINE)
            .with_command(sv(&["sleep", "infinity"]));
        spec.env
            .insert("FW_SECRET".into(), " a=b #c '$HOME\" ".into());
        spec.env.insert("FW_EMPTY".into(), String::new());
        let container = LiveContainer::start(spec);
        let result = container.exec(
            "printf '[%s][%s][%s]' \"$FW_SECRET\" \"$FW_EMPTY\" \"${FW_EMPTY+set}\"",
            ExecOptions::default(),
        );
        assert_eq!(result.stdout, "[ a=b #c '$HOME\" ][][set]");
    }

    #[test]
    fn live_exec_nonzero_exit_is_reported() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        assert_eq!(
            container.exec("exit 7", ExecOptions::default()).exit_code,
            7
        );
    }

    #[test]
    fn live_exec_pipes_stdin_and_captures_stderr() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let result = container.exec(
            "cat; echo oops >&2",
            ExecOptions {
                stdin: Some("piped-prompt".into()),
                ..ExecOptions::default()
            },
        );
        assert_eq!(result.stdout, "piped-prompt");
        assert_eq!(result.stderr.trim(), "oops");
    }

    #[test]
    fn live_exec_timeout_bounds_a_silent_hang() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let started = Instant::now();
        let err = container
            .docker
            .exec_in_container(
                &container.name,
                "sleep 30",
                ExecOptions {
                    timeout: Some(Duration::from_secs(2)),
                    ..ExecOptions::default()
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, DockerError::ExecTimeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn live_exec_timeout_terminates_the_in_container_tree() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let started = Instant::now();
        let err = container
            .docker
            .exec_in_container(
                &container.name,
                "(trap '' TERM; exec sleep 300) & echo $! > /tmp/exec-grandchild.pid; wait",
                ExecOptions {
                    timeout: Some(Duration::from_secs(2)),
                    kill_grace: Some(Duration::from_secs(1)),
                    ..ExecOptions::default()
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, DockerError::ExecTimeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(30));
        let grandchild = container.exec("cat /tmp/exec-grandchild.pid", ExecOptions::default());
        let grandchild = grandchild.stdout.trim().to_owned();
        assert!(!grandchild.is_empty());
        assert!(container_pid_gone(&container, &grandchild));
        let survivors = container.exec(
            "ps -o pid,args | grep -c '[s]leep 300' || true",
            ExecOptions::default(),
        );
        assert_eq!(survivors.stdout.trim(), "0");
        let leftover = container.exec(
            "ls /tmp | grep -c '^flywheel-exec-' || true",
            ExecOptions::default(),
        );
        assert_eq!(leftover.stdout.trim(), "1");
    }

    #[test]
    fn live_exec_normal_exit_removes_its_pgid_file() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        assert_eq!(
            container.exec("exit 4", ExecOptions::default()).exit_code,
            4
        );
        let leftover = container.exec(
            "ls /tmp | grep -c '^flywheel-exec-' || true",
            ExecOptions::default(),
        );
        assert_eq!(leftover.stdout.trim(), "1");
    }

    fn container_pid_gone(container: &LiveContainer, pid: &str) -> bool {
        let probe = container.exec(
            &format!("cat /proc/{pid}/stat 2>/dev/null || echo GONE"),
            ExecOptions::default(),
        );
        let out = probe.stdout.trim();
        out == "GONE"
            || out
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.split_whitespace().next() == Some("Z"))
    }

    fn wait_container_pid_gone(container: &LiveContainer, pid: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if container_pid_gone(container, pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    async fn spawn_container_tree(
        name: &str,
    ) -> (Box<dyn flywheel_agents::RunningProcess>, String) {
        use flywheel_agents::{DockerExecHost, ExecutionHost, ProcessPlan};
        let host = DockerExecHost::new(name);
        let mut process = host
            .spawn(ProcessPlan::new(sv(&[
                "/bin/sh",
                "-c",
                "(trap '' TERM; exec sleep 300) & echo $!; wait",
            ])))
            .await
            .unwrap();
        let pid = process.next_line().await.unwrap().unwrap();
        (process, pid.trim().to_owned())
    }

    #[test]
    fn live_docker_exec_kill_terminates_the_in_container_tree() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mut process, grandchild) = runtime.block_on(spawn_container_tree(&container.name));
        assert!(!container_pid_gone(&container, &grandchild));
        let started = Instant::now();
        let exit = runtime.block_on(async {
            process.kill(Duration::from_secs(1)).await;
            process.wait().await
        });
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(exit.returncode.is_some_and(|code| code != 0), "{exit:?}");
        assert!(container_pid_gone(&container, &grandchild));
        let leftover = container.exec(
            "ls /tmp | grep -c '^flywheel-agent-' || true",
            ExecOptions::default(),
        );
        assert_eq!(leftover.stdout.trim(), "0");
    }

    #[test]
    fn live_dropped_docker_exec_handle_terminates_the_in_container_tree() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (process, grandchild) = runtime.block_on(spawn_container_tree(&container.name));
        assert!(!container_pid_gone(&container, &grandchild));
        drop(process);
        assert!(wait_container_pid_gone(&container, &grandchild));
    }

    #[test]
    fn live_runtime_timeout_terminates_the_in_container_agent() {
        require_docker!();
        let _daemon = live_lock();
        let container = LiveContainer::alpine();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let script = "printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}'; \
                      (trap '' TERM; exec sleep 300) & echo $! > /tmp/agent-grandchild.pid; \
                      sleep 300";
        let mut configuration = flywheel_agents::AgentConfiguration::new("claude-code");
        configuration.command_override = Some(sv(&["/bin/sh", "-c", script]));
        let request = flywheel_agents::RunRequest {
            prompt: "p".into(),
            working_directory: std::path::PathBuf::from("/tmp"),
            configuration,
            timeout_seconds: Some(1.0),
        };
        let host: std::sync::Arc<dyn flywheel_agents::ExecutionHost> =
            std::sync::Arc::new(flywheel_agents::DockerExecHost::new(&container.name));
        let run = runtime
            .block_on(flywheel_agents::AgentRuntime::new().run(
                request,
                flywheel_agents::RunOptions::default().with_host(host),
            ))
            .unwrap();
        assert_eq!(run.failure.as_ref().unwrap().error_type, "timeout");
        let grandchild = container.exec("cat /tmp/agent-grandchild.pid", ExecOptions::default());
        let grandchild = grandchild.stdout.trim().to_owned();
        assert!(!grandchild.is_empty());
        assert!(container_pid_gone(&container, &grandchild));
    }

    #[test]
    fn live_bind_mount_uid_alignment() {
        require_docker!();
        let _daemon = live_lock();
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        // SAFETY: getuid/getgid are always-safe libc queries.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let container = LiveContainer::start(
            RunSpec::new(unique_name("flywheel-test"), ALPINE)
                .with_mounts(vec![VolumeMount::new(work.to_string_lossy(), "/work")])
                .with_workdir("/work")
                .with_user(format!("{uid}:{gid}"))
                .with_command(sv(&["sleep", "infinity"])),
        );
        let result = container.exec("echo written > /work/out.txt", ExecOptions::default());
        assert_eq!(result.exit_code, 0);
        let produced = work.join("out.txt");
        assert_eq!(
            std::fs::read_to_string(&produced).unwrap().trim(),
            "written"
        );
        assert_eq!(std::fs::metadata(&produced).unwrap().uid(), uid);
    }

    #[test]
    fn live_internal_network_blocks_egress() {
        require_docker!();
        let _daemon = live_lock();
        let docker = Docker::new();
        let net = unique_name("flywheel-test-net");
        docker
            .ensure_internal_network(&net, default_management_timeout())
            .unwrap();
        assert!(
            docker
                .network_exists(&net, default_management_timeout())
                .unwrap()
        );
        docker
            .ensure_internal_network(&net, default_management_timeout())
            .unwrap();
        {
            let container = LiveContainer::start(
                RunSpec::new(unique_name("flywheel-test"), ALPINE)
                    .with_networks(vec![net.clone()])
                    .with_command(sv(&["sleep", "infinity"])),
            );
            let result = container.exec(
                "wget -T 3 -t 1 -q -O /dev/null http://1.1.1.1/ ; echo $?",
                ExecOptions::default(),
            );
            assert_eq!(result.exit_code, 0);
            assert_ne!(result.stdout.trim().lines().last().unwrap(), "0");
        }
        let _ = docker.run(
            sv(&["docker", "network", "rm", &net]),
            default_management_timeout(),
        );
    }

    #[test]
    fn live_reap_spares_live_owners_and_removes_dead_ones() {
        require_docker!();
        let _daemon = live_lock();
        let docker = Docker::new();
        let timeout = default_management_timeout();
        let host = local_hostname();
        let namespace = format!("flywheel-test-pidns:{}", unique_name("reap"));
        let mut sibling = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let owned_by = |pid: u32, start: Option<String>| {
            OwnerIdentity {
                host: host.clone(),
                pid,
                start,
                pid_namespace: Some(namespace.clone()),
            }
            .labels()
        };
        let live_foreign = unique_name("flywheel-test");
        let dead_owner = unique_name("flywheel-test");
        let dead_but_active = unique_name("flywheel-test");
        let live_self = unique_name("flywheel-test");
        let mine = unique_name("flywheel-test");
        let start = |name: &str, labels: BTreeMap<String, String>| {
            docker
                .start_container(
                    &RunSpec::new(name, ALPINE)
                        .with_command(sv(&["sleep", "infinity"]))
                        .with_labels(labels),
                    Some(DEFAULT_START_TIMEOUT),
                )
                .unwrap();
        };
        let me = std::process::id();
        start(
            &live_foreign,
            owned_by(sibling.id(), process_start_time(sibling.id())),
        );
        start(&dead_owner, owned_by(dead_pid(), None));
        start(&dead_but_active, owned_by(dead_pid(), None));
        start(&live_self, owned_by(me, process_start_time(me)));
        start(&mine, BTreeMap::new());

        let owners = docker.list_owned_container_owners(timeout).unwrap();
        let ours = |name: &str| owners.iter().find(|c| c.name == name).cloned().unwrap();
        assert_eq!(ours(&mine).owner_pid, me.to_string());
        assert_eq!(ours(&mine).owner_host, host);
        assert_eq!(ours(&live_foreign).owner_pid, sibling.id().to_string());
        assert_eq!(ours(&dead_owner).owner_pid_namespace, namespace);

        let active = BTreeSet::from([dead_but_active.clone()]);
        let reaped = docker
            .reap_orphan_containers_in(&active, timeout, &host, &namespace)
            .unwrap();
        assert!(reaped.contains(&dead_owner), "{reaped:?}");
        let remaining = docker.list_owned_containers(timeout).unwrap();
        for kept in [&live_foreign, &dead_but_active, &live_self, &mine] {
            assert!(!reaped.contains(kept), "{kept}: {reaped:?}");
            assert!(remaining.contains(kept), "{kept}: {remaining:?}");
        }
        assert!(!remaining.contains(&dead_owner));

        let _ = sibling.kill();
        let _ = sibling.wait();
        for name in [&live_foreign, &dead_but_active, &live_self, &mine] {
            docker.remove_container(name, timeout).unwrap();
        }
        docker.remove_container(&dead_owner, timeout).unwrap();
    }

    #[test]
    fn live_remove_container_stops_and_removes_a_running_container() {
        require_docker!();
        let _daemon = live_lock();
        let docker = Docker::new();
        let timeout = default_management_timeout();
        let name = unique_name("flywheel-test");
        docker
            .start_container(
                &RunSpec::new(&name, ALPINE).with_command(sv(&["sleep", "infinity"])),
                Some(DEFAULT_START_TIMEOUT),
            )
            .unwrap();
        docker.remove_container(&name, timeout).unwrap();
        let gone = docker
            .run(
                sv(&["docker", "inspect", &name, "--format", "{{.Id}}"]),
                timeout,
            )
            .is_err();
        assert!(gone, "container {name} survived remove_container");
    }

    #[test]
    fn live_dead_container_stays_inspectable_until_teardown_removes_it() {
        require_docker!();
        let _daemon = live_lock();
        let docker = Docker::new();
        let timeout = default_management_timeout();
        let name = unique_name("flywheel-test");
        docker
            .start_container(
                &RunSpec::new(&name, ALPINE).with_command(sv(&["sh", "-c", "echo died; exit 3"])),
                Some(DEFAULT_START_TIMEOUT),
            )
            .unwrap();
        let format = "{{.State.Status}} {{.State.ExitCode}}";
        let deadline = Instant::now() + Duration::from_secs(30);
        let state = loop {
            let state = docker
                .run(
                    sv(&["docker", "inspect", &name, "--format", format]),
                    timeout,
                )
                .unwrap();
            if state.trim() == "exited 3" || Instant::now() > deadline {
                break state;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(state.trim(), "exited 3");
        let logs = docker.run(sv(&["docker", "logs", &name]), timeout).unwrap();
        assert_eq!(logs.trim(), "died");
        docker.remove_container(&name, timeout).unwrap();
        let gone = docker
            .run(
                sv(&["docker", "inspect", &name, "--format", "{{.Id}}"]),
                timeout,
            )
            .is_err();
        assert!(gone, "container {name} survived remove_container");
    }
}
