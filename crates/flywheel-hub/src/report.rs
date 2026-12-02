//! The status-report channel between agent sessions and the hub: a unix
//! socket in the (0700) state dir, mode 0600, so it is reachable only by
//! the hub's own user and never from the network, whatever `--bind` says.
//! On Windows (no unix sockets in Rust's std) it is a loopback TCP port,
//! written to `report.addr` in the state dir: local users can connect, so
//! the per-spawn secret below is all that authorizes a report there.
//!
//! Agent sessions are not handed the hub's access token. Each spawn of an
//! agent session gets its own random secret (in its environment, never on
//! a command line) that authorizes status reports for that one session and
//! nothing else -- not the API, not other sessions. That is not isolation:
//! a session runs as the hub's user and can read the state dir (the token,
//! `machines.json`'s peer credentials) like any process of that user.
//!
//! Protocol: the client connects, writes one JSON [`Report`] line, and
//! reads one JSON line back: `{"ok":true}` or `{"ok":false,"error":"..."}`.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(windows)]
use std::net::{TcpListener as Listener, TcpStream as Stream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg(unix)]
use crate::wake::Waker;

/// Socket file name inside the state dir.
#[cfg(unix)]
pub const SOCKET_FILE: &str = "report.sock";
/// Windows: the file holding the loopback address reports go to.
#[cfg(windows)]
pub const SOCKET_FILE: &str = "report.addr";
/// Environment of an agent session: the socket path and its secret
/// (`FLYWHEEL_HUB_SESSION` names the session).
pub const SOCKET_ENV: &str = "FLYWHEEL_HUB_REPORT_SOCKET";
pub const SECRET_ENV: &str = "FLYWHEEL_HUB_REPORT_SECRET";
pub const SESSION_ENV: &str = "FLYWHEEL_HUB_SESSION";
/// The event `fw hub role` sends: not a status, a question; the reply's
/// context is the session's role as JSON (see [`crate::hub::Role`]).
pub const ROLE_EVENT: &str = "role";
/// Largest report line accepted (hook payloads carry prompts and tool
/// input; they are cut, not refused, by the client).
pub const MAX_REPORT_BYTES: usize = 256 * 1024;
/// Pause after a failed accept (out of file descriptors, say): the
/// pending connection keeps the listener readable, so retrying at once
/// would spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// Longest socket path used as is (`sun_path` holds 108 bytes on Linux,
/// 104 on macOS, both including the NUL).
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 100;
/// Per-connection read/write deadline on both ends.
pub const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// One status report from an agent session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// The hub session id.
    pub session: String,
    /// The spawn's report secret.
    pub secret: String,
    /// Which agent sent it: `claude` or `codex`.
    pub source: String,
    /// The agent's event name (a Claude hook event, or `notify`).
    pub event: String,
    /// Event qualifier (a Claude notification type).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The agent's own JSON payload (hook stdin, notify argument).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} for {}", self.source, self.event, self.session)
    }
}

/// The hub's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the hook hands back to its agent (a `SessionStart` after a
    /// compaction: what the hub restores), printed by `fw hub report`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// Report-channel failures.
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

/// Handles one report: context for the agent, or an error message to send
/// back.
pub type Handler = dyn Fn(Report) -> Result<Option<String>, String> + Send + Sync;

/// The listening side: an accept thread that hands each report to the
/// handler on a short-lived thread.
pub struct ReportServer {
    path: PathBuf,
    stopping: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    listener: Arc<Listener>,
    control: Arc<Control>,
}

/// Pausing the server for a live handoff, and whether stopping it removes
/// the socket file.
#[derive(Debug)]
struct Control {
    /// Held while a connection is accepted and its handler counted, so a
    /// pause sees every accepted report.
    paused: Mutex<bool>,
    in_flight: Mutex<usize>,
    idle: Condvar,
    /// [`ReportServer::stop`] removes the socket file (off while another
    /// hub process may own it).
    unlink: AtomicBool,
    /// Wakes the accept loop out of `poll` on a stop, a pause or a
    /// resume (it waits for nothing else, so an idle hub costs no
    /// wakeups).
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
    /// Bind the state dir's report socket ([`socket_path`], 0600),
    /// replacing any socket file already there (one left by a crashed hub).
    /// The caller must hold the state dir's [`crate::remote::ServeLock`], so
    /// no live hub owns it.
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

    /// Serve an already listening socket at `path` (one a live handoff
    /// passed over), paused or not; stopping it never removes the file
    /// until [`ReportServer::set_unlink`] says so.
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

    /// The listening socket's descriptor (valid while the server lives).
    #[cfg(unix)]
    pub(crate) fn listener_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.listener.as_raw_fd()
    }

    /// Stop accepting reports (connections wait in the backlog) and wait
    /// up to `timeout` for the ones being handled; returns whether they
    /// all finished. Undone by [`ReportServer::resume`].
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

    /// Whether [`ReportServer::stop`] (and dropping it) removes the
    /// socket file.
    pub(crate) fn set_unlink(&self, unlink: bool) {
        self.control.unlink.store(unlink, Ordering::SeqCst);
    }

    /// Stop accepting and remove the socket file (unless another hub
    /// process owns it, see [`ReportServer::set_unlink`]). Does not depend
    /// on the socket file still existing (a removed state dir must not
    /// wedge it).
    pub fn stop(&mut self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        self.control.wake.signal();
        // Windows: the accept loop blocks in `accept`; one connection
        // wakes it to see the flag.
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

/// Where the hub with `state_dir` listens for reports:
/// `<state_dir>/report.sock`, or -- when that path is too long for a unix
/// socket -- `<tmp>/flywheel-hub-<uid>/<digest of state_dir>.sock`, in a
/// directory this user owns and nobody else can enter (created 0700).
#[cfg(unix)]
pub fn socket_path(state_dir: &Path) -> std::io::Result<PathBuf> {
    private_socket_path(state_dir, SOCKET_FILE, "")
}

/// Windows: the state dir's [`SOCKET_FILE`], which holds the address.
#[cfg(windows)]
pub fn socket_path(state_dir: &Path) -> std::io::Result<PathBuf> {
    Ok(state_dir.join(SOCKET_FILE))
}

/// [`socket_path`] for another of the state dir's sockets: `file` in it,
/// or `<digest><suffix>.sock` in the private temp dir.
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

/// Create `dir` (0700) or check that the existing one is a real directory
/// owned by `uid` that no one else can use.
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

/// Block until `listener` has a connection pending (true) or `wake` is
/// signalled (false, the signal consumed: re-check stop and pause).
/// Without a listener (paused: connections wait in the backlog), only
/// `wake` ends the wait.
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
        // EINTR (or a failed poll): the caller re-checks and waits again.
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
    // Poll rather than block in accept, so `stop` never needs to connect:
    // it signals `control.wake`, as do pause and resume.
    while !stopping.load(Ordering::SeqCst) {
        let is_paused = *control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Paused for a handoff: connections wait in the backlog for
        // whichever hub carries on, so only a resume or stop matters.
        if !wait_ready((!is_paused).then_some(listener), &control.wake) {
            continue;
        }
        let paused = control
            .paused
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *paused {
            // Paused while this connection arrived: leave it queued.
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

/// Windows: block in `accept` (nothing pauses the server there: a live
/// handoff is unix-only); [`ReportServer::stop`] connects once to wake it.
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

/// Serve one accepted (and counted) connection on its own thread.
fn handle(stream: Stream, handler: &Arc<Handler>, control: &Arc<Control>) {
    // Accepted sockets must block (the listener's mode is not inherited
    // on every platform, but be explicit).
    let _ = stream.set_nonblocking(false);
    let handler = Arc::clone(handler);
    let finished = Arc::clone(control);
    let spawned = std::thread::Builder::new()
        .name("hub-report-conn".into())
        .spawn(move || {
            serve_connection(stream, &*handler);
            finished.finish();
        });
    if spawned.is_err() {
        // Out of threads: the report is lost, the hub carries on.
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
}

fn serve_connection(stream: Stream, handler: &Handler) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let reply = match read_line(&stream) {
        Ok(line) => match serde_json::from_slice::<Report>(&line) {
            Ok(report) => handler(report),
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

/// One newline-terminated line of at most [`MAX_REPORT_BYTES`].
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

/// Send one report to the hub listening on `socket` and wait for its
/// answer: the context it hands the agent, if any.
pub fn send(socket: &Path, report: &Report) -> Result<Option<String>, ReportError> {
    let io = |source| ReportError::Io {
        path: socket.to_path_buf(),
        source,
    };
    #[cfg(unix)]
    let mut stream = Stream::connect(socket).map_err(io)?;
    #[cfg(windows)]
    let mut stream = {
        let addr: std::net::SocketAddr = std::fs::read_to_string(socket)
            .map_err(io)?
            .trim()
            .parse()
            .map_err(|e| io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        Stream::connect_timeout(&addr, IO_TIMEOUT).map_err(io)?
    };
    stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(io)?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(io)?;
    let mut line = serde_json::to_vec(report).map_err(|e| ReportError::BadReply(e.to_string()))?;
    line.push(b'\n');
    stream.write_all(&line).map_err(io)?;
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

/// Shrink an agent payload to fit a report: long strings (prompts, tool
/// output) are cut until the JSON is under `budget` bytes.
pub fn fit_payload(mut payload: serde_json::Value, budget: usize) -> serde_json::Value {
    let mut limit = 4096;
    while serde_json::to_vec(&payload).map_or(0, |v| v.len()) > budget && limit >= 16 {
        truncate_strings(&mut payload, limit);
        limit /= 4;
    }
    if serde_json::to_vec(&payload).map_or(0, |v| v.len()) > budget {
        // Still too big (a huge structure): keep only the scalar fields.
        if let serde_json::Value::Object(map) = &mut payload {
            map.retain(|_, v| !v.is_array() && !v.is_object());
        }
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

    /// A raw connection to the server whose [`ReportServer::path`] is `path`.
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

        // Garbage and oversized lines get an error reply, not a hang.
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
    /// The accept loop blocks with no timeout: a pause, a resume and a
    /// stop each wake it. A report sent while paused waits in the backlog
    /// and is handled once resumed.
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
        // Idle first, so the loop is asleep in poll.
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
        // Another state dir gets another socket.
        let other = dir.path().join("y".repeat(120));
        assert_ne!(socket_path(&other).unwrap(), path);
        drop(server);
        assert!(!path.exists());
    }

    /// Set in the child process of `accept_errors_back_off_not_spin`.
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
    /// With every file descriptor in use, a pending report cannot be
    /// accepted: the accept loop must wait, not spin, and serve it once a
    /// descriptor frees up. Runs in its own process (it lowers the fd
    /// limit).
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
        // The client's socket exists before the limit drops; it connects
        // after, so the hub cannot accept it in between.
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
    fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let stale = UnixListener::bind(dir.path().join(SOCKET_FILE)).unwrap();
        drop(stale); // the file stays, nothing listens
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
