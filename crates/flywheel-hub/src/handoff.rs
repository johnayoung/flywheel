pub(crate) use crate::daemon::process_alive;
use crate::gate::{FREEZE_TIMEOUT, Gate};
use crate::hub::Hub;
use crate::hub::handoff::{Frozen, Incoming, IncomingSession};
use crate::pty::handoff::{Adopt, PtyExport, PtyMeta};
use crate::status::handoff::BoardExport;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PROTOCOL: u32 = 1;
pub const SOCKET_FILE: &str = "handoff.sock";
pub const EXIT_REFUSED: i32 = 4;
pub const EXIT_BUSY: i32 = 5;
pub const EXIT_NO_HUB: i32 = crate::endpoint::EXIT_NOT_RUNNING;

const MAX_JSON: usize = 64 * 1024 * 1024;
const MAX_BIN: usize = 512 * 1024 * 1024;
const MAX_FDS: usize = 4;
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_STEP_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

pub fn socket_path(state_dir: &Path) -> std::io::Result<PathBuf> {
    crate::report::private_socket_path(state_dir, SOCKET_FILE, "-handoff")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Msg {
    Describe,
    Description(Description),
    Hello {
        protocol: u32,
        version: String,
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_secs: Option<u64>,
    },
    Refused {
        reason: String,
        #[serde(default)]
        kind: Refusal,
    },
    Offer {
        version: String,
        pid: u32,
        listen: SocketAddr,
        report_path: Option<PathBuf>,
        board: BoardExport,
        sessions: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        typing: Vec<crate::queue::TypingExport>,
        #[serde(default)]
        perms: crate::perms::PendingExport,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service: Option<crate::systemd::Service>,
    },
    Session {
        id: String,
        pty: PtyMeta,
        snapshot_len: usize,
        pidfd: bool,
    },
    Ready,
    Failed {
        reason: String,
    },
    Commit,
    Resuming,
    Abort {
        reason: String,
    },
    Started {
        pid: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
    pub serve_args: Vec<String>,
    pub log_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<crate::systemd::Service>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    Protocol,
    #[default]
    Busy,
    Unsupported,
}

#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error("{0}")]
    NoHub(String),
    #[error("the running hub refused the handoff: {reason}")]
    Refused { reason: String, kind: Refusal },
    #[error("{0}")]
    Failed(String),
}

fn io_failed(context: &str) -> impl Fn(std::io::Error) -> HandoffError + '_ {
    move |e| HandoffError::Failed(format!("{context}: {e}"))
}

fn send_frame(sock: &UnixStream, msg: &Msg, bin: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let json = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    let mut header = [0u8; 8];
    header[..4].copy_from_slice(
        &u32::try_from(json.len())
            .map_err(std::io::Error::other)?
            .to_be_bytes(),
    );
    header[4..].copy_from_slice(
        &u32::try_from(bin.len())
            .map_err(std::io::Error::other)?
            .to_be_bytes(),
    );
    let sent = send_with_fds(sock, &header, fds)?;
    let mut writer = sock;
    writer.write_all(&header[sent..])?;
    writer.write_all(&json)?;
    writer.write_all(bin)?;
    writer.flush()
}

pub(crate) fn send_with_fds(
    sock: &impl AsRawFd,
    data: &[u8],
    fds: &[RawFd],
) -> std::io::Result<usize> {
    assert!(fds.len() <= MAX_FDS && !data.is_empty());
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let fd_bytes = std::mem::size_of_val(fds);
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(u32::try_from(fd_bytes).unwrap_or(0)) } as usize;
    let mut control = vec![0u8; space.max(1)];
    // SAFETY: an all-zero msghdr is valid; the fields set below point at
    // live buffers for the duration of the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: `msg` has a control buffer of CMSG_SPACE(fd_bytes) bytes,
        // so the first header and its data fit.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(u32::try_from(fd_bytes).unwrap_or(0)) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fd_bytes,
            );
        }
    }
    loop {
        // SAFETY: `msg` and everything it points at are valid for the call.
        let sent = unsafe { libc::sendmsg(sock.as_raw_fd(), &raw const msg, 0) };
        if sent >= 0 {
            return Ok(usize::try_from(sent).unwrap_or(0));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn recv_frame(sock: &UnixStream) -> std::io::Result<(Msg, Vec<u8>, Vec<OwnedFd>)> {
    let mut header = [0u8; 8];
    let (got, fds) = recv_with_fds(sock, &mut header)?;
    if got == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the other hub closed the connection",
        ));
    }
    let mut reader = sock;
    reader.read_exact(&mut header[got..])?;
    let json_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let bin_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if json_len > MAX_JSON || bin_len > MAX_BIN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "oversized handoff frame",
        ));
    }
    let mut json = vec![0u8; json_len];
    reader.read_exact(&mut json)?;
    let mut bin = vec![0u8; bin_len];
    reader.read_exact(&mut bin)?;
    let msg = serde_json::from_slice(&json).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unexpected handoff message (another protocol version?): {e}"),
        )
    })?;
    Ok((msg, bin, fds))
}

fn recv_with_fds(sock: &UnixStream, buf: &mut [u8]) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let fd_bytes = MAX_FDS * std::mem::size_of::<RawFd>();
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(u32::try_from(fd_bytes).unwrap_or(0)) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: an all-zero msghdr is valid; the fields set below point at
    // live buffers for the duration of the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    let got = loop {
        // SAFETY: `msg` and everything it points at are valid for the call.
        let got = unsafe { libc::recvmsg(sock.as_raw_fd(), &raw mut msg, flags) };
        if got >= 0 {
            break usize::try_from(got).unwrap_or(0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: walking the control buffer the kernel filled, with the
    // CMSG_* accessors, within `msg_controllen`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for i in 0..len / std::mem::size_of::<RawFd>() {
                    let fd = std::ptr::read_unaligned(data.cast::<RawFd>().add(i));
                    let fd = OwnedFd::from_raw_fd(fd);
                    #[cfg(not(target_os = "linux"))]
                    libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(fd);
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "handoff descriptors were truncated",
        ));
    }
    Ok((got, fds))
}

fn peer_uid(sock: &UnixStream) -> std::io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()).unwrap_or(0);
        // SAFETY: SO_PEERCRED writes one `ucred` into the buffer given.
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: getpeereid writes the two ids.
        if unsafe { libc::getpeereid(sock.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(uid)
    }
}

fn same_user(sock: &UnixStream) -> std::io::Result<()> {
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let peer = peer_uid(sock)?;
    if peer != me {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("handoff peer runs as uid {peer}, not {me}"),
        ));
    }
    Ok(())
}

fn version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

pub struct Source {
    pub hub: Arc<Hub>,
    pub gate: Gate,
    pub listener_fd: RawFd,
    pub listen: SocketAddr,
    pub serve_args: Vec<String>,
    pub log_file: Option<PathBuf>,
}

#[derive(Debug)]
pub struct HandoffServer {
    path: PathBuf,
}

impl HandoffServer {
    pub fn start(source: Source) -> std::io::Result<Self> {
        let path = socket_path(source.hub.state_dir())?;
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(&path)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        let source = Arc::new(source);
        let busy = Arc::new(Mutex::new(()));
        std::thread::Builder::new()
            .name("hub-handoff".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    let source = Arc::clone(&source);
                    let busy = Arc::clone(&busy);
                    let _ = std::thread::Builder::new()
                        .name("hub-handoff-conn".into())
                        .spawn(move || serve_peer(&source, &busy, &stream));
                }
            })?;
        Ok(Self { path })
    }

    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn blocker() -> Option<String> {
    crate::systemd::current().and_then(|service| service.blocker())
}

pub fn systemd_unit(pid: u32) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    if !environ
        .split(|&b| b == 0)
        .any(|entry| entry.starts_with(b"INVOCATION_ID="))
    {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ppid = crate::systemd::parse_parent(&stat)?;
    let comm = std::fs::read_to_string(format!("/proc/{ppid}/comm")).ok()?;
    if comm.trim() != "systemd" {
        return None;
    }
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    cgroup
        .lines()
        .filter_map(|line| line.rsplit('/').next())
        .find(|unit| unit.ends_with(".service"))
        .map(str::to_owned)
}

fn serve_peer(source: &Source, busy: &Mutex<()>, stream: &UnixStream) {
    if let Err(e) = same_user(stream) {
        eprintln!("fw hub: handoff connection refused: {e}");
        return;
    }
    let _ = stream.set_read_timeout(Some(FIRST_FRAME_TIMEOUT));
    let _ = stream.set_write_timeout(Some(STEP_TIMEOUT));
    let Ok((msg, _, _)) = recv_frame(stream) else {
        return;
    };
    match msg {
        Msg::Describe => {
            let description = Description {
                protocol: PROTOCOL,
                version: version(),
                pid: std::process::id(),
                serve_args: source.serve_args.clone(),
                log_file: source.log_file.clone(),
                binary: std::env::current_exe().ok(),
                unsupported: blocker(),
                service: crate::systemd::current(),
            };
            let _ = send_frame(stream, &Msg::Description(description), &[], &[]);
        }
        Msg::Hello {
            protocol,
            version: theirs,
            pid,
            step_secs,
        } => {
            let refuse = |reason: String, kind: Refusal| {
                eprintln!("fw hub: refused a handoff to pid {pid}: {reason}");
                let _ = send_frame(stream, &Msg::Refused { reason, kind }, &[], &[]);
            };
            if protocol != PROTOCOL {
                return refuse(
                    format!(
                        "this hub (pid {}, flywheel {}) speaks handoff protocol {PROTOCOL}; the new one \
                     (flywheel {theirs}) speaks {protocol}",
                        std::process::id(),
                        version()
                    ),
                    Refusal::Protocol,
                );
            }
            if let Some(reason) = blocker() {
                return refuse(reason, Refusal::Unsupported);
            }
            let Ok(_one) = busy.try_lock() else {
                return refuse("another handoff is under way".into(), Refusal::Busy);
            };
            let step = step_secs.map_or(STEP_TIMEOUT, |secs| {
                Duration::from_secs(secs).clamp(MIN_STEP_TIMEOUT, STEP_TIMEOUT)
            });
            hand_off(source, stream, pid, step);
        }
        _ => {}
    }
}

fn hand_off(source: &Source, stream: &UnixStream, peer: u32, step: Duration) {
    eprintln!("fw hub: handing off to pid {peer}");
    let spawner = crate::systemd::parent_of(peer);
    source.gate.set_handing_off(true);
    source.gate.set_open(false);
    let rollback = |reason: &str, frozen: bool, resumed: bool| {
        if frozen {
            source.hub.handoff_thaw(resumed);
        }
        source.gate.set_restarting(false);
        source.gate.set_open(true);
        source.gate.set_handing_off(false);
        eprintln!("fw hub: handoff to pid {peer} failed, still serving: {reason}");
    };
    if !source.gate.drain(FREEZE_TIMEOUT) {
        let reason = "requests were still running";
        let _ = send_frame(
            stream,
            &Msg::Refused {
                reason: reason.into(),
                kind: Refusal::Busy,
            },
            &[],
            &[],
        );
        return rollback(reason, false, false);
    }
    source.gate.set_restarting(true);
    let frozen = match source.hub.handoff_freeze(FREEZE_TIMEOUT) {
        Ok(frozen) => frozen,
        Err(reason) => {
            let _ = send_frame(
                stream,
                &Msg::Refused {
                    reason: reason.clone(),
                    kind: Refusal::Busy,
                },
                &[],
                &[],
            );
            return rollback(&reason, false, false);
        }
    };
    if let Err(e) = send_offer(source, stream, &frozen) {
        return rollback(&format!("sending the sessions: {e}"), true, false);
    }
    let _ = stream.set_read_timeout(Some(step));
    match recv_frame(stream) {
        Ok((Msg::Ready, _, _)) => {
            if let Some(reason) =
                crate::systemd::current().and_then(|service| service.outsider(peer))
            {
                let _ = send_frame(
                    stream,
                    &Msg::Abort {
                        reason: reason.clone(),
                    },
                    &[],
                    &[],
                );
                return rollback(&reason, true, false);
            }
        }
        Ok((Msg::Failed { reason }, _, _)) => {
            return rollback(&format!("the new hub failed: {reason}"), true, false);
        }
        Ok((other, _, _)) => {
            let reason = format!("unexpected answer {other:?}");
            let _ = send_frame(
                stream,
                &Msg::Abort {
                    reason: reason.clone(),
                },
                &[],
                &[],
            );
            return rollback(&reason, true, false);
        }
        Err(e) => {
            let reason = format!("no answer from the new hub within {}s: {e}", step.as_secs());
            let _ = send_frame(
                stream,
                &Msg::Abort {
                    reason: reason.clone(),
                },
                &[],
                &[],
            );
            return rollback(&reason, true, false);
        }
    }
    if let Err(e) = send_frame(stream, &Msg::Commit, &[], &[]) {
        return rollback(&format!("the new hub went away: {e}"), true, false);
    }
    let mut resumed = false;
    let started = loop {
        match recv_frame(stream) {
            Ok((Msg::Resuming, _, _)) => resumed = true,
            Ok((Msg::Started { .. }, _, _)) => break true,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break process_alive(peer);
            }
            _ => break false,
        }
    };
    if !started {
        return rollback("the new hub died while starting", true, resumed);
    }
    source.hub.handoff_release();
    hand_service(peer, spawner);
    eprintln!(
        "fw hub: handed off {} session{} to pid {peer}; exiting",
        frozen.sessions.len(),
        if frozen.sessions.len() == 1 { "" } else { "s" }
    );
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::thread::sleep(Duration::from_millis(200));
    std::process::exit(0);
}

fn hand_service(peer: u32, spawner: Option<u32>) {
    let Some(service) = crate::systemd::current() else {
        return;
    };
    let Some(socket) = service.notify_socket.as_deref() else {
        return;
    };
    let unit = service.unit();
    let manager = std::os::unix::process::parent_id();
    crate::systemd::wait_orphaned(peer, spawner, crate::systemd::ORPHAN_TIMEOUT);
    if !crate::systemd::is_child_of(peer, manager) {
        eprintln!(
            "fw hub: pid {peer} is not a child of the service manager (pid {manager}): systemd \
             will supervise it but kill it without SIGTERM on stop; `systemctl --user restart \
             {unit}` when convenient"
        );
    }
    match crate::systemd::hand_main_pid(socket, peer, crate::systemd::BARRIER_TIMEOUT) {
        Ok(()) => eprintln!("fw hub: systemd now tracks pid {peer} as the main process of {unit}"),
        Err(e) => {
            eprintln!(
                "fw hub: systemd did not confirm pid {peer} as the main process of {unit}: {e}; \
                 this process stays so the unit keeps its sessions (`systemctl --user restart \
                 {unit}` when convenient)"
            );
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }
}

fn send_offer(source: &Source, stream: &UnixStream, frozen: &Frozen) -> std::io::Result<()> {
    let fds = source.hub.handoff_fds();
    let report_path = fds.report.map(|_| source.hub.report_socket());
    let mut passed = vec![source.listener_fd, fds.serve_lock];
    passed.extend(fds.report);
    send_frame(
        stream,
        &Msg::Offer {
            version: version(),
            pid: std::process::id(),
            listen: source.listen,
            report_path,
            board: frozen.board.clone(),
            sessions: frozen.sessions.len(),
            typing: frozen.typing.clone(),
            perms: frozen.perms.clone(),
            service: crate::systemd::current(),
        },
        &[],
        &passed,
    )?;
    for frozen in &frozen.sessions {
        let master = frozen.session.master_fd();
        if master.is_none() && frozen.export.meta.exit.is_none() {
            return Err(std::io::Error::other(format!(
                "session {} has no terminal descriptor",
                frozen.id
            )));
        }
        let pidfd = master.and_then(|_| frozen.session.pidfd());
        let mut fds: Vec<RawFd> = master.into_iter().collect();
        fds.extend(pidfd);
        let PtyExport {
            meta,
            snapshot,
            held_input,
        } = &frozen.export;
        let mut bin = Vec::with_capacity(snapshot.len() + held_input.len());
        bin.extend_from_slice(snapshot);
        bin.extend_from_slice(held_input);
        send_frame(
            stream,
            &Msg::Session {
                id: frozen.id.clone(),
                pty: meta.clone(),
                snapshot_len: snapshot.len(),
                pidfd: pidfd.is_some(),
            },
            &bin,
            &fds,
        )?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct Received {
    pub(crate) incoming: Incoming,
    pub listener: std::net::TcpListener,
    pub old_pid: u32,
    pub old_version: String,
    pub sessions: usize,
    pub service: Option<crate::systemd::Service>,
    link: UnixStream,
}

pub fn describe(state_dir: &Path) -> Result<Description, HandoffError> {
    describe_within(state_dir, FIRST_FRAME_TIMEOUT)
}

pub fn describe_within(state_dir: &Path, timeout: Duration) -> Result<Description, HandoffError> {
    let stream = connect(state_dir)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    send_frame(&stream, &Msg::Describe, &[], &[]).map_err(io_failed("asking the hub"))?;
    match recv_frame(&stream) {
        Ok((Msg::Description(description), _, _)) => Ok(description),
        Ok((other, _, _)) => Err(HandoffError::Failed(format!(
            "unexpected answer from the hub: {other:?}"
        ))),
        Err(e) => Err(HandoffError::Failed(format!("asking the hub: {e}"))),
    }
}

fn connect(state_dir: &Path) -> Result<UnixStream, HandoffError> {
    let path = socket_path(state_dir).map_err(io_failed("handoff socket"))?;
    let stream = UnixStream::connect(&path).map_err(|e| {
        HandoffError::NoHub(format!(
            "no hub answers on {} ({e}): none is running for state dir {}, or it predates live \
             handoff",
            path.display(),
            state_dir.display()
        ))
    })?;
    same_user(&stream).map_err(io_failed("handoff socket"))?;
    Ok(stream)
}

pub fn receive(
    state_dir: &Path,
    scrollback_lines: usize,
    step: Option<Duration>,
) -> Result<Received, HandoffError> {
    let stream = connect(state_dir)?;
    let _ = stream.set_write_timeout(Some(STEP_TIMEOUT));
    let _ = stream.set_read_timeout(Some(STEP_TIMEOUT));
    send_frame(
        &stream,
        &Msg::Hello {
            protocol: PROTOCOL,
            version: version(),
            pid: std::process::id(),
            step_secs: step.map(|step| step.as_secs()),
        },
        &[],
        &[],
    )
    .map_err(io_failed("greeting the running hub"))?;
    let (msg, _, fds) = recv_frame(&stream).map_err(io_failed("waiting for the running hub"))?;
    let (old_version, old_pid, report_path, board, count, typing, perms, service) = match msg {
        Msg::Offer {
            version,
            pid,
            report_path,
            board,
            sessions,
            typing,
            perms,
            service,
            ..
        } => (
            version,
            pid,
            report_path,
            board,
            sessions,
            typing,
            perms,
            service,
        ),
        Msg::Refused { reason, kind } => return Err(HandoffError::Refused { reason, kind }),
        other => {
            return Err(HandoffError::Failed(format!(
                "unexpected message from the running hub: {other:?}"
            )));
        }
    };
    let mut fds = fds.into_iter();
    let (Some(tcp), Some(lock)) = (fds.next(), fds.next()) else {
        return Err(HandoffError::Failed(
            "the running hub sent no listening socket or serve lock".into(),
        ));
    };
    let report = match (report_path, fds.next()) {
        (Some(path), Some(fd)) => Some((path, UnixListener::from(fd))),
        (None, None) => None,
        _ => {
            return Err(HandoffError::Failed(
                "the running hub's report socket did not arrive".into(),
            ));
        }
    };
    let serve_lock = crate::remote::ServeLock::adopt(std::fs::File::from(lock))
        .map_err(io_failed("serve lock"))?;
    let listener = std::net::TcpListener::from(tcp);
    let mut sessions = Vec::with_capacity(count);
    for _ in 0..count {
        let (msg, bin, fds) = recv_frame(&stream).map_err(io_failed("receiving the sessions"))?;
        let Msg::Session {
            id,
            pty,
            snapshot_len,
            pidfd,
        } = msg
        else {
            return Err(HandoffError::Failed(format!(
                "expected a session, got {msg:?}"
            )));
        };
        let mut fds = fds.into_iter();
        let master = fds.next();
        if master.is_none() && pty.exit.is_none() {
            return Err(HandoffError::Failed(format!(
                "session {id}: no terminal descriptor arrived"
            )));
        }
        let pidfd = if pidfd { fds.next() } else { None };
        if snapshot_len > bin.len() {
            return Err(HandoffError::Failed(format!(
                "session {id}: truncated snapshot"
            )));
        }
        let mut snapshot = bin;
        let held_input = snapshot.split_off(snapshot_len);
        sessions.push(IncomingSession {
            id,
            adopt: Adopt {
                master,
                pidfd,
                export: PtyExport {
                    meta: pty,
                    snapshot,
                    held_input,
                },
                scrollback_lines,
            },
        });
    }
    Ok(Received {
        incoming: Incoming {
            serve_lock,
            report,
            board,
            sessions,
            typing,
            perms,
        },
        listener,
        old_pid,
        old_version,
        sessions: count,
        service,
        link: stream,
    })
}

#[derive(Debug)]
pub struct Link {
    stream: UnixStream,
    old_pid: u32,
}

impl Received {
    pub fn running(&self) -> usize {
        self.incoming
            .sessions
            .iter()
            .filter(|s| s.adopt.export.meta.exit.is_none())
            .count()
    }

    pub(crate) fn take(self) -> (Incoming, std::net::TcpListener, Link) {
        (
            self.incoming,
            self.listener,
            Link {
                stream: self.link,
                old_pid: self.old_pid,
            },
        )
    }
}

impl Link {
    pub fn fail(self, reason: &str) {
        let _ = send_frame(
            &self.stream,
            &Msg::Failed {
                reason: reason.to_owned(),
            },
            &[],
            &[],
        );
    }

    pub fn ready(self, hub: &Arc<Hub>) -> Result<(), HandoffError> {
        send_frame(&self.stream, &Msg::Ready, &[], &[])
            .map_err(io_failed("telling the running hub"))?;
        match recv_frame(&self.stream) {
            Ok((Msg::Commit, _, _)) => {}
            Ok((Msg::Abort { reason }, _, _)) => {
                return Err(HandoffError::Failed(format!(
                    "the running hub called the handoff off: {reason}"
                )));
            }
            Ok((other, _, _)) => {
                return Err(HandoffError::Failed(format!(
                    "unexpected message from the running hub: {other:?}"
                )));
            }
            Err(e) if process_alive(self.old_pid) => {
                return Err(HandoffError::Failed(format!(
                    "the running hub did not let go: {e}"
                )));
            }
            Err(_) => {
                eprintln!(
                    "fw hub: the old hub (pid {}) is gone; taking over",
                    self.old_pid
                );
            }
        }
        let _ = send_frame(&self.stream, &Msg::Resuming, &[], &[]);
        hub.handoff_commit();
        let _ = send_frame(
            &self.stream,
            &Msg::Started {
                pid: std::process::id(),
            },
            &[],
            &[],
        );
        Ok(())
    }
}

pub fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while process_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blocker_follows_the_hubs_service() {
        let simple = crate::systemd::Service {
            notify_socket: None,
            cgroup: Some("/app.slice/hub.service".into()),
        };
        crate::systemd::set(Some(simple.clone()));
        assert_eq!(crate::systemd::current(), Some(simple));
        assert!(blocker().unwrap().contains("hub.service"));
        let notify = crate::systemd::Service {
            notify_socket: Some("/run/notify".into()),
            cgroup: None,
        };
        crate::systemd::set(Some(notify.clone()));
        assert_eq!(crate::systemd::current(), Some(notify));
        assert_eq!(blocker(), None);
        crate::systemd::set(None);
        assert_eq!(crate::systemd::current(), None);
        assert_eq!(blocker(), None);
    }

    #[test]
    fn frames_carry_json_binary_and_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let (mut pipe_read, pipe_write) = std::io::pipe().unwrap();
        let bin: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let writer = std::thread::spawn(move || {
            send_frame(
                &a,
                &Msg::Abort {
                    reason: "because".into(),
                },
                &bin,
                &[pipe_write.as_raw_fd()],
            )
            .unwrap();
            send_frame(&a, &Msg::Commit, &[], &[]).unwrap();
            bin
        });
        let (msg, got, fds) = recv_frame(&b).unwrap();
        let bin = writer.join().unwrap();
        assert!(matches!(msg, Msg::Abort { reason } if reason == "because"));
        assert_eq!(got, bin);
        assert_eq!(fds.len(), 1);
        // SAFETY: fcntl on a descriptor we own.
        let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        std::fs::File::from(fds.into_iter().next().unwrap())
            .write_all(b"through")
            .unwrap();
        let mut buf = [0u8; 7];
        pipe_read.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"through");
        let (msg, got, fds) = recv_frame(&b).unwrap();
        assert!(matches!(msg, Msg::Commit) && got.is_empty() && fds.is_empty());
    }

    #[test]
    fn a_closed_peer_and_a_foreign_message_are_errors() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(a);
        assert_eq!(
            recv_frame(&b).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        let (a, b) = UnixStream::pair().unwrap();
        let json = br#"{"type":"from_the_future"}"#;
        let mut header = [0u8; 8];
        header[..4].copy_from_slice(&u32::try_from(json.len()).unwrap().to_be_bytes());
        (&a).write_all(&header).unwrap();
        (&a).write_all(json).unwrap();
        let error = recv_frame(&b).unwrap_err();
        assert!(error.to_string().contains("protocol version"), "{error}");
    }

    #[test]
    fn peers_must_be_this_user() {
        let (a, _b) = UnixStream::pair().unwrap();
        same_user(&a).unwrap();
    }
}
