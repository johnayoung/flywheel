use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(windows)]
use std::net::{TcpListener as Listener, TcpStream as Stream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::wake::Waker;

#[cfg(unix)]
pub const SOCKET_FILE: &str = "report.sock";
#[cfg(windows)]
pub const SOCKET_FILE: &str = "report.addr";
pub const SOCKET_ENV: &str = "FLYWHEEL_HUB_REPORT_SOCKET";
pub const SECRET_ENV: &str = "FLYWHEEL_HUB_REPORT_SECRET";
pub const SESSION_ENV: &str = "FLYWHEEL_HUB_SESSION";
pub const ROLE_EVENT: &str = "role";
pub const MAX_REPORT_BYTES: usize = 256 * 1024;
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;
pub const IO_TIMEOUT: Duration = Duration::from_secs(4);
const KEEP_ANSWERED: Duration = IO_TIMEOUT.saturating_mul(2);
pub const LOST_AFTER: Duration = Duration::from_secs(10);
const REPLY_MARGIN: Duration = Duration::from_millis(500);
const MAX_ANSWERED: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub session: String,
    pub secret: String,
    pub source: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct Outgoing<'a> {
    #[serde(flatten)]
    report: &'a Report,
    attempt: &'a str,
}

#[derive(Deserialize)]
struct Incoming {
    #[serde(flatten)]
    report: Report,
    #[serde(default)]
    attempt: Option<String>,
}

type Answer = Result<Option<String>, String>;

type ReportDigest = [u8; 32];

#[derive(Debug)]
struct Attempt {
    report: ReportDigest,
    answer: Mutex<Option<Answer>>,
    done: Condvar,
}

#[derive(Debug, Default)]
struct Attempts {
    by_id: HashMap<String, Arc<Attempt>>,
    answered: VecDeque<(Instant, String)>,
}

impl Attempts {
    fn prune(&mut self, now: Instant) {
        while let Some((at, _)) = self.answered.front()
            && (now.saturating_duration_since(*at) >= KEEP_ANSWERED
                || self.answered.len() > MAX_ANSWERED)
        {
            if let Some((_, id)) = self.answered.pop_front() {
                self.by_id.remove(&id);
            }
        }
    }
}

fn digest(report: &Report) -> ReportDigest {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(report).unwrap_or_else(|e| e.to_string().into_bytes());
    Sha256::digest(bytes).into()
}

struct Settle<'a> {
    control: &'a Control,
    id: String,
    attempt: Arc<Attempt>,
    settled: bool,
}

impl Settle<'_> {
    fn settle(mut self, answer: Answer) -> Answer {
        self.record(answer.clone());
        answer
    }

    fn record(&mut self, answer: Answer) {
        self.settled = true;
        *self
            .attempt
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(answer);
        self.attempt.done.notify_all();
        let now = Instant::now();
        let mut attempts = self
            .control
            .attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        attempts
            .answered
            .push_back((now, std::mem::take(&mut self.id)));
        attempts.prune(now);
    }
}

impl Drop for Settle<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.record(Err("the report handler failed".into()));
        }
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} for {}", self.source, self.event, self.session)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("report socket {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("hub refused the report: {0}")]
    Refused(String),
    #[error("bad reply from the hub: {0}")]
    BadReply(String),
}

pub type Handler = dyn Fn(Report) -> Result<Option<String>, String> + Send + Sync;

pub struct ReportServer {
    path: PathBuf,
    stopping: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    listener: Arc<Listener>,
    control: Arc<Control>,
}

#[derive(Debug)]
struct Control {
    paused: Mutex<bool>,
    in_flight: Mutex<usize>,
    idle: Condvar,
    unlink: AtomicBool,
    attempts: Mutex<Attempts>,
    #[cfg(unix)]
    wake: Waker,
}

impl std::fmt::Debug for ReportServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportServer")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ReportServer {
    pub fn bind(state_dir: &Path, handler: Arc<Handler>) -> Result<Self, ReportError> {
        let path = socket_path(state_dir).map_err(|source| ReportError::Io {
            path: state_dir.join(SOCKET_FILE),
            source,
        })?;
        let io = |source| ReportError::Io {
            path: path.clone(),
            source,
        };
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        #[cfg(unix)]
        let listener = {
            use std::os::unix::fs::PermissionsExt;
            let listener = Listener::bind(&path).map_err(io)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
            listener
        };
        #[cfg(windows)]
        let listener = {
            let listener = Listener::bind(("127.0.0.1", 0)).map_err(io)?;
            let addr = listener.local_addr().map_err(io)?;
            let staged = path.with_extension("addr.tmp");
            std::fs::write(&staged, addr.to_string()).map_err(io)?;
            std::fs::rename(&staged, &path).map_err(io)?;
            listener
        };
        Self::serve(path, listener, handler, false, true)
    }

    #[cfg(unix)]
    pub(crate) fn adopt(
        path: PathBuf,
        listener: Listener,
        handler: Arc<Handler>,
        paused: bool,
    ) -> Result<Self, ReportError> {
        Self::serve(path, listener, handler, paused, false)
    }

    fn serve(
        path: PathBuf,
        listener: Listener,
        handler: Arc<Handler>,
        paused: bool,
        unlink: bool,
    ) -> Result<Self, ReportError> {
        let io = |source| ReportError::Io {
            path: path.clone(),
            source,
        };
        let listener = Arc::new(listener);
        let control = Arc::new(Control {
            paused: Mutex::new(paused),
            in_flight: Mutex::new(0),
            idle: Condvar::new(),
            unlink: AtomicBool::new(unlink),
            attempts: Mutex::new(Attempts::default()),
            #[cfg(unix)]
            wake: Waker::new().map_err(io)?,
        });
        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let accepting = Arc::clone(&listener);
        let accept_control = Arc::clone(&control);
        let accept = std::thread::Builder::new()
            .name("hub-report".into())
            .spawn(move || accept_loop(&accepting, handler, &stop_flag, &accept_control))
            .map_err(io)?;
        Ok(Self {
            path,
            stopping,
            accept: Some(accept),
            listener,
            control,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(unix)]
    pub(crate) fn listener_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.listener.as_raw_fd()
    }

    #[cfg(unix)]
    pub(crate) fn pause(&self, timeout: Duration) -> bool {
        *self
            .control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.control.wake.signal();
        let in_flight = self
            .control
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (in_flight, _) = self
            .control
            .idle
            .wait_timeout_while(in_flight, timeout, |n| *n > 0)
            .unwrap_or_else(PoisonError::into_inner);
        *in_flight == 0
    }

    #[cfg(unix)]
    pub(crate) fn resume(&self) {
        *self
            .control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.control.wake.signal();
    }

    pub(crate) fn set_unlink(&self, unlink: bool) {
        self.control.unlink.store(unlink, Ordering::SeqCst);
    }

    pub fn stop(&mut self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        self.control.wake.signal();
        #[cfg(windows)]
        if let Ok(addr) = self.listener.local_addr() {
            let _ = Stream::connect_timeout(&addr, IO_TIMEOUT);
        }
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        if self.control.unlink.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for ReportServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
pub fn socket_path(state_dir: &Path) -> std::io::Result<PathBuf> {
    private_socket_path(state_dir, SOCKET_FILE, "")
}

#[cfg(windows)]
pub fn socket_path(state_dir: &Path) -> std::io::Result<PathBuf> {
    Ok(state_dir.join(SOCKET_FILE))
}

#[cfg(unix)]
pub(crate) fn private_socket_path(
    state_dir: &Path,
    file: &str,
    suffix: &str,
) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let direct = state_dir.join(file);
    if direct.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH {
        return Ok(direct);
    }
    let name = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(state_dir.as_os_str().as_bytes());
        let hex: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
        format!("{hex}{suffix}.sock")
    };
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let mut roots = vec![std::env::temp_dir()];
    roots.push(PathBuf::from("/tmp"));
    for root in roots {
        let dir = root.join(format!("flywheel-hub-{uid}"));
        let path = dir.join(&name);
        if path.as_os_str().as_bytes().len() > MAX_SOCKET_PATH {
            continue;
        }
        private_socket_dir(&dir, uid)?;
        return Ok(path);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "state dir path is too long for a unix socket, and so is the temp dir's",
    ))
}

#[cfg(unix)]
fn private_socket_dir(dir: &Path, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a private directory of this user (want a 0700 dir, not a link)",
                dir.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn wait_ready(listener: Option<&Listener>, wake: &Waker) -> bool {
    use std::os::fd::AsRawFd;
    let mut fds = [
        libc::pollfd {
            fd: wake.fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: listener.map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let count = if listener.is_some() { 2 } else { 1 };
    // SAFETY: `fds` holds `count` valid pollfds for the duration of the
    // call; both descriptors outlive it.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), count, -1) };
    if ready <= 0 {
        return false;
    }
    if fds[0].revents != 0 {
        wake.drain();
        return false;
    }
    fds[1].revents & libc::POLLIN != 0
}

#[cfg(unix)]
fn accept_loop(
    listener: &Listener,
    handler: Arc<Handler>,
    stopping: &AtomicBool,
    control: &Arc<Control>,
) {
    while !stopping.load(Ordering::SeqCst) {
        let is_paused = *control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !wait_ready((!is_paused).then_some(listener), &control.wake) {
            continue;
        }
        let paused = control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *paused {
            continue;
        }
        let Ok((stream, _)) = listener.accept() else {
            drop(paused);
            std::thread::sleep(ACCEPT_BACKOFF);
            continue;
        };
        *control
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        drop(paused);
        handle(stream, &handler, control);
    }
}

#[cfg(windows)]
fn accept_loop(
    listener: &Listener,
    handler: Arc<Handler>,
    stopping: &AtomicBool,
    control: &Arc<Control>,
) {
    while !stopping.load(Ordering::SeqCst) {
        let accepted = listener.accept();
        if stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok((stream, _)) = accepted else {
            std::thread::sleep(ACCEPT_BACKOFF);
            continue;
        };
        *control
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        handle(stream, &handler, control);
    }
}

fn handle(stream: Stream, handler: &Arc<Handler>, control: &Arc<Control>) {
    let _ = stream.set_nonblocking(false);
    let handler = Arc::clone(handler);
    let finished = Arc::clone(control);
    let spawned = std::thread::Builder::new()
        .name("hub-report-conn".into())
        .spawn(move || {
            serve_connection(stream, &*handler, &finished);
            finished.finish();
        });
    if spawned.is_err() {
        control.finish();
    }
}

impl Control {
    fn finish(&self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *in_flight = in_flight.saturating_sub(1);
        if *in_flight == 0 {
            self.idle.notify_all();
        }
    }

    fn answer(&self, incoming: Incoming, handler: &Handler) -> Answer {
        let Some(id) = incoming.attempt else {
            return handler(incoming.report);
        };
        let report = digest(&incoming.report);
        let (attempt, first) = {
            let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
            attempts.prune(Instant::now());
            match attempts.by_id.get(&id) {
                Some(seen) if seen.report == report => (Arc::clone(seen), false),
                Some(_) => return Err("this report attempt id belongs to another report".into()),
                None => {
                    let attempt = Arc::new(Attempt {
                        report,
                        answer: Mutex::new(None),
                        done: Condvar::new(),
                    });
                    attempts.by_id.insert(id.clone(), Arc::clone(&attempt));
                    (attempt, true)
                }
            }
        };
        if first {
            let settle = Settle {
                control: self,
                id,
                attempt,
                settled: false,
            };
            return settle.settle(handler(incoming.report));
        }
        let deadline = Instant::now() + IO_TIMEOUT.saturating_sub(REPLY_MARGIN);
        let mut answer = attempt
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(answer) = answer.as_ref() {
                return answer.clone();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the first try of this report is still being handled".into());
            }
            answer = attempt
                .done
                .wait_timeout(answer, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

fn serve_connection(stream: Stream, handler: &Handler, control: &Control) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let reply = match read_line(&stream) {
        Ok(line) => match serde_json::from_slice::<Incoming>(&line) {
            Ok(incoming) => control.answer(incoming, handler),
            Err(e) => Err(format!("malformed report: {e}")),
        },
        Err(e) => Err(e),
    };
    let reply = match reply {
        Ok(context) => Reply {
            ok: true,
            error: None,
            context,
        },
        Err(error) => Reply {
            ok: false,
            error: Some(error),
            context: None,
        },
    };
    let mut stream = stream;
    if let Ok(mut line) = serde_json::to_vec(&reply) {
        line.push(b'\n');
        let _ = stream.write_all(&line);
    }
}

fn read_line(stream: &Stream) -> Result<Vec<u8>, String> {
    let mut reader = BufReader::new(stream.take(MAX_REPORT_BYTES as u64 + 1));
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|e| format!("reading the report: {e}"))?;
    if line.last() != Some(&b'\n') {
        return Err(if line.len() > MAX_REPORT_BYTES {
            format!("report exceeds {MAX_REPORT_BYTES} bytes")
        } else {
            "report ended before its newline".to_owned()
        });
    }
    line.pop();
    Ok(line)
}

pub fn send(socket: &Path, report: &Report) -> Result<Option<String>, ReportError> {
    send_within(socket, report, IO_TIMEOUT)
}

fn send_within(
    socket: &Path,
    report: &Report,
    timeout: Duration,
) -> Result<Option<String>, ReportError> {
    let attempt = uuid::Uuid::new_v4().simple().to_string();
    let mut line = serde_json::to_vec(&Outgoing {
        report,
        attempt: &attempt,
    })
    .map_err(|e| ReportError::BadReply(e.to_string()))?;
    line.push(b'\n');
    match exchange(socket, &line, timeout) {
        Err(ReportError::Io { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            exchange(socket, &line, timeout)
        }
        other => other,
    }
}

fn exchange(socket: &Path, line: &[u8], timeout: Duration) -> Result<Option<String>, ReportError> {
    let io = |source| ReportError::Io {
        path: socket.to_path_buf(),
        source,
    };
    let deadline = Instant::now() + timeout;
    #[cfg(unix)]
    let stream = connect_within(socket, timeout).map_err(io)?;
    #[cfg(windows)]
    let stream = {
        let addr: std::net::SocketAddr = std::fs::read_to_string(socket)
            .map_err(io)?
            .trim()
            .parse()
            .map_err(|e| io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        Stream::connect_timeout(&addr, timeout).map_err(io)?
    };
    let mut stream = Deadlined { stream, deadline };
    stream.write_all(line).map_err(io)?;
    let mut answer = String::new();
    BufReader::new(stream.take(64 * 1024))
        .read_line(&mut answer)
        .map_err(io)?;
    let reply: Reply = serde_json::from_str(answer.trim_end())
        .map_err(|e| ReportError::BadReply(format!("{e}: {answer:?}")))?;
    if reply.ok {
        Ok(reply.context)
    } else {
        Err(ReportError::Refused(reply.error.unwrap_or_default()))
    }
}

const WRITE_SLICE: usize = 16 * 1024;

struct Deadlined {
    stream: Stream,
    deadline: Instant,
}

impl Deadlined {
    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "report deadline passed",
            ));
        }
        Ok(left)
    }
}

impl Read for Deadlined {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl Write for Deadlined {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(&buf[..buf.len().min(WRITE_SLICE)])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(unix)]
fn connect_within(socket: &Path, timeout: Duration) -> std::io::Result<Stream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    if timeout.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "report deadline passed",
        ));
    }
    let path = socket.as_os_str().as_bytes();
    // SAFETY: an all-zero sockaddr_un is a valid empty address.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= addr.sun_path.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in addr.sun_path.iter_mut().zip(path) {
        *slot = *byte as libc::c_char;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: plain socket(2); the result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: raw is a fresh descriptor this function alone owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    // SAFETY: fd is a valid open descriptor.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let micros = timeout
        .subsec_micros()
        .max(u32::from(timeout.as_secs() == 0));
    let limit = libc::timeval {
        tv_sec: timeout.as_secs().try_into().unwrap_or(libc::time_t::MAX),
        tv_usec: micros as libc::suseconds_t,
    };
    // SAFETY: fd is valid and limit is a timeval of the size passed.
    let set = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const limit).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if set < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd is valid and addr is a sockaddr_un of the size passed.
    let connected = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if connected < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Stream::from(fd))
}

pub fn fit_payload(mut payload: serde_json::Value, budget: usize) -> serde_json::Value {
    let mut limit = 4096;
    while serde_json::to_vec(&payload).map_or(0, |v| v.len()) > budget && limit >= 16 {
        truncate_strings(&mut payload, limit);
        limit /= 4;
    }
    if serde_json::to_vec(&payload).map_or(0, |v| v.len()) > budget
        && let serde_json::Value::Object(map) = &mut payload
    {
        map.retain(|_, v| !v.is_array() && !v.is_object());
    }
    payload
}

fn truncate_strings(value: &mut serde_json::Value, limit: usize) {
    match value {
        serde_json::Value::String(s) if s.len() > limit => {
            let mut cut = limit;
            while !s.is_char_boundary(cut) {
                cut -= 1;
            }
            s.truncate(cut);
        }
        serde_json::Value::Array(items) => {
            items.iter_mut().for_each(|v| truncate_strings(v, limit));
        }
        serde_json::Value::Object(map) => {
            map.values_mut().for_each(|v| truncate_strings(v, limit));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Mutex;

    fn connect_raw(path: &Path) -> Stream {
        #[cfg(unix)]
        return Stream::connect(path).unwrap();
        #[cfg(windows)]
        return Stream::connect(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    }

    fn report(event: &str) -> Report {
        Report {
            session: "s1".into(),
            secret: "k".into(),
            source: "claude".into(),
            event: event.into(),
            detail: None,
            payload: Some(serde_json::json!({ "session_id": "abc" })),
        }
    }

    #[test]
    fn reports_round_trip_and_refusals_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut server = ReportServer::bind(
            dir.path(),
            Arc::new(move |r: Report| {
                if r.event == "Bad" {
                    return Err("nope".into());
                }
                sink.lock().unwrap().push(r);
                Ok(None)
            }),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(server.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        send(server.path(), &report("Stop")).unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), &[report("Stop")]);
        match send(server.path(), &report("Bad")) {
            Err(ReportError::Refused(message)) => assert_eq!(message, "nope"),
            other => panic!("{other:?}"),
        }

        let mut raw = connect_raw(server.path());
        raw.write_all(b"not json\n").unwrap();
        let mut answer = String::new();
        BufReader::new(&raw).read_line(&mut answer).unwrap();
        assert!(answer.contains("malformed report"), "{answer}");
        let mut raw = connect_raw(server.path());
        let _ = raw.write_all(&vec![b'x'; MAX_REPORT_BYTES + 10]);
        let mut answer = String::new();
        BufReader::new(&raw).read_line(&mut answer).unwrap();
        assert!(answer.contains("exceeds"), "{answer}");

        let path = server.path().to_path_buf();
        server.stop();
        assert!(!path.exists());
        assert!(send(&path, &report("Stop")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pause_resume_and_stop_wake_the_accept_loop() {
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut server = ReportServer::bind(
            dir.path(),
            Arc::new(move |r: Report| {
                sink.lock().unwrap().push(r);
                Ok(None)
            }),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(server.pause(Duration::from_secs(5)));
        let path = server.path().to_path_buf();
        let sender = std::thread::spawn(move || send(&path, &report("Stop")));
        std::thread::sleep(Duration::from_millis(300));
        assert!(seen.lock().unwrap().is_empty(), "handled while paused");
        server.resume();
        sender.join().unwrap().unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), &[report("Stop")]);
        std::thread::sleep(Duration::from_millis(50));
        let started = std::time::Instant::now();
        server.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn long_state_dirs_get_a_short_private_socket() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            socket_path(dir.path()).unwrap(),
            dir.path().join(SOCKET_FILE)
        );
        let long = dir.path().join("x".repeat(120));
        std::fs::create_dir_all(&long).unwrap();
        let server = ReportServer::bind(&long, Arc::new(|_| Ok(None))).unwrap();
        let path = server.path().to_path_buf();
        assert!(path.as_os_str().len() <= MAX_SOCKET_PATH, "{path:?}");
        assert!(!path.starts_with(&long));
        assert_eq!(socket_path(&long).unwrap(), path);
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        send(&path, &report("Stop")).unwrap();
        let other = dir.path().join("y".repeat(120));
        assert_ne!(socket_path(&other).unwrap(), path);
        drop(server);
        assert!(!path.exists());
    }

    const EMFILE_CHILD: &str = "FLYWHEEL_HUB_TEST_EMFILE_CHILD";

    #[cfg(unix)]
    fn cpu_time() -> Duration {
        // SAFETY: a zeroed rusage is a valid out-parameter.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: RUSAGE_SELF with a valid pointer.
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let tv = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        tv(usage.ru_utime) + tv(usage.ru_stime)
    }

    #[cfg(unix)]
    #[test]
    fn accept_errors_back_off_not_spin() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "report::tests::emfile_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(EMFILE_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "run by accept_errors_back_off_not_spin in a child process"]
    fn emfile_child() {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        if std::env::var_os(EMFILE_CHILD).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let served = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&served);
        let server = ReportServer::bind(
            dir.path(),
            Arc::new(move |_| {
                flag.store(true, Ordering::SeqCst);
                Ok(None)
            }),
        )
        .unwrap();
        // SAFETY: plain socket(2).
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);
        // SAFETY: we own the new fd.
        let client = unsafe { UnixStream::from_raw_fd(fd) };
        let lowest_free = std::fs::File::open("/dev/null").unwrap().as_raw_fd();
        // SAFETY: zeroed rlimit is a valid out-parameter.
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let full = libc::rlimit {
            rlim_cur: lowest_free as libc::rlim_t,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: valid pointer.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &full) }, 0);
        assert!(std::fs::File::open("/dev/null").is_err(), "fds still free");

        // SAFETY: a zeroed sockaddr_un, then its path.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (slot, byte) in addr
            .sun_path
            .iter_mut()
            .zip(server.path().as_os_str().as_bytes())
        {
            *slot = *byte as libc::c_char;
        }
        // SAFETY: a valid sockaddr_un of the given size.
        let connected = unsafe {
            libc::connect(
                client.as_raw_fd(),
                (&raw const addr).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        assert_eq!(connected, 0);

        std::thread::sleep(Duration::from_millis(300));
        let before = cpu_time();
        std::thread::sleep(Duration::from_secs(1));
        let spent = cpu_time() - before;
        assert!(
            spent < Duration::from_millis(300),
            "spun: {spent:?} CPU in 1s"
        );
        assert!(!served.load(Ordering::SeqCst));

        // SAFETY: valid pointer.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut client = client;
        client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut line = serde_json::to_vec(&report("Stop")).unwrap();
        line.push(b'\n');
        client.write_all(&line).unwrap();
        let mut answer = String::new();
        BufReader::new(&client).read_line(&mut answer).unwrap();
        assert!(answer.contains("\"ok\":true"), "{answer}");
        assert!(served.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn a_timed_out_send_is_retried_once_with_the_same_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stall.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let read = |stream: &UnixStream| {
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            line
        };
        let stalling = std::thread::scope(|s| {
            let served = s.spawn(|| {
                let (first, _) = listener.accept().unwrap();
                let first_line = read(&first);
                let (mut second, _) = listener.accept().unwrap();
                let second_line = read(&second);
                second
                    .write_all(b"{\"ok\":true,\"context\":\"second\"}\n")
                    .unwrap();
                (first, first_line, second_line)
            });
            let answer = send_within(&path, &report("Stop"), Duration::from_millis(200));
            assert_eq!(answer.unwrap().as_deref(), Some("second"));
            served.join().unwrap()
        });
        let (_first, first_line, second_line) = stalling;
        assert_eq!(first_line, second_line);
        assert!(first_line.contains("\"attempt\":\""), "{first_line}");

        let held = std::thread::scope(|s| {
            let served = s.spawn(|| {
                let (first, _) = listener.accept().unwrap();
                read(&first);
                let (second, _) = listener.accept().unwrap();
                read(&second);
                (first, second)
            });
            match send_within(&path, &report("Stop"), Duration::from_millis(200)) {
                Err(ReportError::Io { source, .. }) => assert!(
                    matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ),
                    "{source}"
                ),
                other => panic!("{other:?}"),
            }
            served.join().unwrap()
        });
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a third try was made"
        );
        drop(held);
    }

    #[test]
    fn a_retried_report_reaches_the_handler_once() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let server = ReportServer::bind(
            dir.path(),
            Arc::new(move |r: Report| {
                let n = {
                    let mut calls = seen.lock().unwrap();
                    calls.push(r.event.clone());
                    calls.len()
                };
                if n == 1 {
                    let _ = released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(30));
                }
                if r.event == "Bad" {
                    return Err("nope".into());
                }
                Ok(Some(format!("call {n}")))
            }),
        )
        .unwrap();
        let path = server.path().to_path_buf();
        let client =
            std::thread::spawn(move || send_within(&path, &report("Stop"), Duration::from_secs(1)));
        let deadline = Instant::now() + Duration::from_secs(30);
        while *server.control.in_flight.lock().unwrap() < 2 {
            assert!(Instant::now() < deadline, "the send was never retried");
            std::thread::sleep(Duration::from_millis(5));
        }
        release.send(()).unwrap();
        assert_eq!(client.join().unwrap().unwrap().as_deref(), Some("call 1"));
        assert_eq!(calls.lock().unwrap().as_slice(), ["Stop"]);

        let mut line = serde_json::to_vec(&Outgoing {
            report: &report("Bad"),
            attempt: "a1",
        })
        .unwrap();
        line.push(b'\n');
        let ask = |line: &[u8]| {
            let mut raw = connect_raw(server.path());
            raw.write_all(line).unwrap();
            let mut answer = String::new();
            BufReader::new(&raw).read_line(&mut answer).unwrap();
            answer
        };
        let refused = ask(&line);
        assert!(refused.contains("nope"), "{refused}");
        assert_eq!(ask(&line), refused);
        assert_eq!(calls.lock().unwrap().as_slice(), ["Stop", "Bad"]);

        let mut other = serde_json::to_vec(&Outgoing {
            report: &report("Stop"),
            attempt: "a1",
        })
        .unwrap();
        other.push(b'\n');
        assert!(ask(&other).contains("another report"));
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn both_tries_fit_inside_the_claude_hook_timeout() {
        let hook = Duration::from_secs(crate::agent::claude::HOOK_TIMEOUT_SECS);
        assert!(IO_TIMEOUT * 2 < hook, "{IO_TIMEOUT:?} x2 vs {hook:?}");
        assert!(KEEP_ANSWERED >= IO_TIMEOUT * 2);
        assert!(LOST_AFTER > IO_TIMEOUT * 2);
        assert!(REPLY_MARGIN < IO_TIMEOUT);
    }

    #[cfg(unix)]
    fn assert_send_gives_up_within(path: &Path, report: &Report, timeout: Duration) -> Duration {
        let (path, report) = (path.to_path_buf(), report.clone());
        let (sent, result) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let _ = sent.send(send_within(&path, &report, timeout));
        });
        let result = result
            .recv_timeout(timeout * 2 + Duration::from_secs(5))
            .expect("send hung past its deadline");
        let took = started.elapsed();
        match result {
            Err(ReportError::Io { source, .. }) => assert!(
                matches!(
                    source.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
                "{source}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(took >= timeout * 2, "gave up early: {took:?}");
        assert!(
            took < timeout * 2 + Duration::from_secs(2),
            "{took:?} for two tries of {timeout:?}"
        );
        took
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_backlog_bounds_the_connect() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("full.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: listener is a valid listening socket.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        // SAFETY: an all-zero sockaddr_un is a valid empty address.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (slot, byte) in addr.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
            *slot = *byte as libc::c_char;
        }
        let mut queued = Vec::new();
        loop {
            assert!(queued.len() < 4096, "the backlog never filled");
            // SAFETY: plain socket(2); the result is checked before use.
            let raw =
                unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
            assert!(raw >= 0);
            // SAFETY: raw is a fresh descriptor owned here.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: fd is valid and addr is a sockaddr_un of the size passed.
            let connected = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&raw const addr).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            };
            if connected < 0 {
                let error = std::io::Error::last_os_error();
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
                break;
            }
            queued.push(fd);
        }
        let took = assert_send_gives_up_within(&path, &report("Stop"), Duration::from_millis(300));
        eprintln!("full backlog: {took:?}");
        drop(queued);
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_peer_cannot_stretch_a_try_past_its_deadline() {
        let timeout = Duration::from_millis(300);
        let dir = tempfile::tempdir().unwrap();
        let drip = |slow_reply: bool| {
            let path = dir.path().join(format!("drip-{slow_reply}.sock"));
            let listener = UnixListener::bind(&path).unwrap();
            let done = AtomicBool::new(false);
            let mut big = report("Stop");
            big.payload = Some(serde_json::json!({ "pad": "x".repeat(16 * 1024 * 1024) }));
            let took = std::thread::scope(|s| {
                let done = &done;
                let listener = &listener;
                s.spawn(move || {
                    for _ in 0..2 {
                        let (mut peer, _) = listener.accept().unwrap();
                        s.spawn(move || {
                            if slow_reply {
                                let mut line = String::new();
                                BufReader::new(&peer).read_line(&mut line).unwrap();
                                for byte in b"{\"ok\":true,\"context\":\"".iter().cycle() {
                                    if done.load(Ordering::SeqCst)
                                        || peer.write_all(&[*byte]).is_err()
                                    {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                            } else {
                                let mut chunk = vec![0u8; 64 * 1024];
                                while !done.load(Ordering::SeqCst)
                                    && peer.read(&mut chunk).is_ok_and(|n| n > 0)
                                {
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                            }
                        });
                    }
                });
                let took = assert_send_gives_up_within(&path, &big, timeout);
                done.store(true, Ordering::SeqCst);
                took
            });
            eprintln!("slow reply {slow_reply}: {took:?}");
        };
        drip(false);
        drip(true);
    }

    #[test]
    fn an_unanswered_attempt_outlives_any_number_of_newer_ones() {
        let dir = tempfile::tempdir().unwrap();
        let server = ReportServer::bind(dir.path(), Arc::new(|_| Ok(None))).unwrap();
        let control = Arc::clone(&server.control);
        let held_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::clone(&held_calls);
        let (entered, entering) = std::sync::mpsc::channel::<()>();
        let entered = Mutex::new(entered);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let handler = move |r: Report| {
            if r.event == "Held" {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                entered.lock().unwrap().send(()).unwrap();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap();
                return Ok(Some(format!("held {n}")));
            }
            Ok(Some(r.event))
        };
        let ask = |event: &str, id: &str| {
            control.answer(
                Incoming {
                    report: report(event),
                    attempt: Some(id.to_owned()),
                },
                &handler,
            )
        };
        let (first, retry) = std::thread::scope(|s| {
            let first = s.spawn(|| ask("Held", "held"));
            entering.recv_timeout(Duration::from_secs(30)).unwrap();
            for i in 0..MAX_ANSWERED + 300 {
                assert_eq!(
                    ask("Stop", &format!("n{i}")).unwrap().as_deref(),
                    Some("Stop")
                );
            }
            {
                let mut attempts = control.attempts.lock().unwrap();
                assert!(attempts.answered.len() <= MAX_ANSWERED);
                assert!(attempts.by_id.contains_key("held"));
                attempts.prune(Instant::now() + KEEP_ANSWERED);
                assert!(attempts.answered.is_empty());
                assert_eq!(attempts.by_id.len(), 1);
                assert!(attempts.by_id.contains_key("held"));
            }
            let retry = s.spawn(|| ask("Held", "held"));
            release.send(()).unwrap();
            (first.join().unwrap(), retry.join().unwrap())
        });
        assert_eq!(first.unwrap().as_deref(), Some("held 1"));
        assert_eq!(retry.unwrap().as_deref(), Some("held 1"));
        assert_eq!(held_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            ask("Held", "held").unwrap().as_deref(),
            Some("held 1"),
            "an answered attempt is kept for its retry window"
        );
        assert_eq!(held_calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let stale = UnixListener::bind(dir.path().join(SOCKET_FILE)).unwrap();
        drop(stale);
        let server = ReportServer::bind(dir.path(), Arc::new(|_| Ok(None))).unwrap();
        send(server.path(), &report("Stop")).unwrap();
    }

    #[test]
    fn payloads_are_cut_to_fit() {
        let big = serde_json::json!({
            "session_id": "abc",
            "prompt": "p".repeat(100_000),
            "tool_input": { "content": "é".repeat(50_000) },
        });
        let fitted = fit_payload(big, 16 * 1024);
        assert!(serde_json::to_vec(&fitted).unwrap().len() <= 16 * 1024);
        assert_eq!(fitted["session_id"], "abc");
        let small = serde_json::json!({ "a": "b" });
        assert_eq!(fit_payload(small.clone(), 1024), small);
    }
}
