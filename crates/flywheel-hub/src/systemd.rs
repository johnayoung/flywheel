use serde::{Deserialize, Serialize};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";
pub const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);
pub const ORPHAN_TIMEOUT: Duration = Duration::from_secs(30);
const CGROUP_ROOTS: [&str; 2] = ["/sys/fs/cgroup", "/sys/fs/cgroup/unified"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
}

static CURRENT: Mutex<Option<Service>> = Mutex::new(None);

pub fn set(service: Option<Service>) {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = service;
}

pub fn current() -> Option<Service> {
    CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub fn detect(detached: bool, notify_socket: Option<String>) -> Option<Service> {
    if detached {
        return None;
    }
    let cgroup = own_cgroup();
    if notify_socket.is_some() {
        return Some(Service {
            notify_socket,
            cgroup,
        });
    }
    std::env::var_os("INVOCATION_ID")?;
    let parent = std::os::unix::process::parent_id();
    let comm = std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap_or_default();
    is_manager(&comm).then_some(Service {
        notify_socket: None,
        cgroup,
    })
}

impl Service {
    pub fn unit(&self) -> String {
        self.cgroup
            .as_deref()
            .and_then(unit_of)
            .unwrap_or_else(|| "flywheel-hub.service".to_owned())
    }

    pub fn blocker(&self) -> Option<String> {
        let unit = self.unit();
        self.notify_socket.is_none().then(|| {
            format!(
                "this hub runs as the systemd service {unit} without sd_notify (a Type=simple \
                 unit), so its sessions would end with the old process; rerun `fw hub \
                 install-service --force` with the flags it was installed with, then \
                 `systemctl --user daemon-reload && systemctl --user restart {unit}` once: after \
                 that `fw hub upgrade` hands off live"
            )
        })
    }

    pub fn outsider(&self, pid: u32) -> Option<String> {
        self.notify_socket.as_ref()?;
        let cgroup = self.cgroup.as_deref()?;
        (cgroup_of(pid).as_deref() != Some(cgroup)).then(|| {
            format!(
                "the new hub (pid {pid}) is not in the cgroup of the systemd service {}, so \
                 systemd could not make it the main process",
                self.unit()
            )
        })
    }

    pub fn adopt(&self) -> Result<(), String> {
        if self.notify_socket.is_none() {
            return Err(format!(
                "the running hub is the systemd service {} without sd_notify",
                self.unit()
            ));
        }
        if let Some(cgroup) = &self.cgroup {
            join(cgroup).map_err(|e| {
                format!(
                    "cannot join the cgroup of the systemd service {} ({cgroup}): {e}; run `fw hub \
                     upgrade` from a shell inside the hub",
                    self.unit()
                )
            })?;
        }
        set(Some(self.clone()));
        Ok(())
    }
}

pub fn parent_of(pid: u32) -> Option<u32> {
    parse_parent(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn is_manager(comm: &str) -> bool {
    comm.trim() == "systemd"
}

pub fn wait_orphaned(pid: u32, spawner: Option<u32>, timeout: Duration) -> bool {
    crate::daemon::wait_until(timeout, || parent_of(pid) != spawner)
}

pub fn is_child_of(pid: u32, parent: u32) -> bool {
    parent_of(pid) == Some(parent)
}

pub fn parse_parent(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

pub fn unit_of(cgroup: &str) -> Option<String> {
    cgroup
        .rsplit('/')
        .find(|part| part.ends_with(".service"))
        .map(str::to_owned)
}

pub fn parse_cgroup(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
        .filter(|path| path.starts_with('/'))
        .map(str::to_owned)
}

pub fn own_cgroup() -> Option<String> {
    parse_cgroup(&std::fs::read_to_string("/proc/self/cgroup").ok()?)
}

pub fn cgroup_of(pid: u32) -> Option<String> {
    parse_cgroup(&std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

fn procs_file(roots: &[&str], cgroup: &str) -> Option<PathBuf> {
    roots
        .iter()
        .map(|root| {
            Path::new(root)
                .join(cgroup.trim_start_matches('/'))
                .join("cgroup.procs")
        })
        .find(|path| path.exists())
}

pub fn join(cgroup: &str) -> std::io::Result<()> {
    if own_cgroup().as_deref() == Some(cgroup) {
        return Ok(());
    }
    let procs = procs_file(&CGROUP_ROOTS, cgroup).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no cgroup v2 directory for it",
        )
    })?;
    std::fs::write(&procs, std::process::id().to_string())
        .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", procs.display())))?;
    match own_cgroup() {
        Some(now) if now == cgroup => Ok(()),
        now => Err(std::io::Error::other(format!(
            "still in cgroup {}",
            now.unwrap_or_default()
        ))),
    }
}

fn connect(socket: &str) -> std::io::Result<UnixDatagram> {
    let sock = UnixDatagram::unbound()?;
    if let Some(name) = socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            sock.connect_addr(&addr)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "abstract sockets are linux-only",
            ));
        }
    } else if socket.starts_with('/') {
        sock.connect(socket)?;
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{NOTIFY_SOCKET}={socket:?} is neither a path nor an abstract socket"),
        ));
    }
    Ok(sock)
}

pub fn notify(socket: &str, state: &str) -> std::io::Result<()> {
    let sent = connect(socket)?.send(state.as_bytes())?;
    if sent == state.len() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "sent {sent} of {} bytes",
            state.len()
        )))
    }
}

pub fn barrier(socket: &str, timeout: Duration) -> std::io::Result<()> {
    let sock = connect(socket)?;
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two descriptors into a two-element array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 just opened both descriptors and nothing else owns them.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    crate::handoff::send_with_fds(&sock, b"BARRIER=1", &[write.as_raw_fd()])?;
    drop(write);
    wait_hangup(&read, timeout)
}

fn wait_hangup(fd: &OwnedFd, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        let ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one valid pollfd lives for the duration of the call.
        let rc = unsafe { libc::poll(&raw mut poll, 1, ms) };
        if rc > 0 {
            return if poll.revents & libc::POLLHUP != 0 {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "unexpected poll events {:#x}",
                    poll.revents
                )))
            };
        }
        if rc < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "systemd did not process the message within {}s",
                    timeout.as_secs()
                ),
            ));
        }
    }
}

pub fn ready() -> std::io::Result<bool> {
    let Some(socket) = current().and_then(|s| s.notify_socket) else {
        return Ok(false);
    };
    notify(&socket, "READY=1")?;
    Ok(true)
}

pub fn hand_main_pid(socket: &str, pid: u32, timeout: Duration) -> std::io::Result<()> {
    notify(socket, &format!("MAINPID={pid}"))?;
    barrier(socket, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recv_text(sock: &UnixDatagram) -> String {
        let mut buf = [0u8; 256];
        let n = sock.recv(&mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[test]
    fn notify_reaches_a_path_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        notify(path.to_str().unwrap(), "READY=1").unwrap();
        assert_eq!(recv_text(&listener), "READY=1");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notify_reaches_an_abstract_socket() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("fw-hub-notify-test-{}", std::process::id());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixDatagram::bind_addr(&addr).unwrap();
        notify(&format!("@{name}"), "MAINPID=42").unwrap();
        assert_eq!(recv_text(&listener), "MAINPID=42");
    }

    #[test]
    fn a_relative_socket_is_refused() {
        let error = notify("notify", "READY=1").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(notify("/nonexistent/fw-notify", "READY=1").is_err());
    }

    #[test]
    fn main_pid_waits_for_the_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let listener = UnixDatagram::bind(&path).unwrap();
        let socket = path.to_str().unwrap().to_owned();
        let reader = std::thread::spawn(move || (recv_text(&listener), recv_text(&listener)));
        hand_main_pid(&socket, 4242, Duration::from_secs(5)).unwrap();
        assert_eq!(
            reader.join().unwrap(),
            ("MAINPID=4242".to_owned(), "BARRIER=1".to_owned())
        );
    }

    #[test]
    fn an_unread_barrier_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let _listener = UnixDatagram::bind(&path).unwrap();
        let started = Instant::now();
        let error = barrier(path.to_str().unwrap(), Duration::from_millis(300)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn the_parent_is_read_past_a_command_name_with_parens() {
        assert_eq!(parse_parent("42 (a) b) S 7 42 42 0"), Some(7));
        assert_eq!(parse_parent("42 (fw) S"), None);
        assert_eq!(parse_parent("garbage"), None);
        assert_eq!(
            parent_of(std::process::id()),
            Some(std::os::unix::process::parent_id())
        );
    }

    #[test]
    fn only_the_service_manager_counts_as_systemd() {
        assert!(is_manager("systemd\n"));
        assert!(!is_manager("systemd-run\n"));
        assert!(!is_manager("bash\n"));
    }

    #[test]
    fn a_process_is_orphaned_once_its_spawner_exits() {
        let me = std::process::id();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo $!; read _"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let spawner = child.id();
        assert!(is_child_of(spawner, me));
        assert!(!is_child_of(me, spawner));
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        let sleeper: u32 = line.trim().parse().unwrap();
        assert!(is_child_of(sleeper, spawner));
        assert!(!wait_orphaned(
            sleeper,
            Some(spawner),
            Duration::from_millis(200)
        ));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(wait_orphaned(
            sleeper,
            Some(spawner),
            Duration::from_secs(5)
        ));
        assert!(!is_child_of(sleeper, spawner));
        // SAFETY: kill(2) only sends a signal to the sleep this test started.
        unsafe {
            libc::kill(libc::pid_t::try_from(sleeper).unwrap(), libc::SIGKILL);
        }
    }

    #[test]
    fn cgroups_and_units_parse() {
        let text = "12:cpu:/x\n0::/user.slice/user@1000.service/app.slice/flywheel-hub.service\n";
        let cgroup = parse_cgroup(text).unwrap();
        assert_eq!(
            cgroup,
            "/user.slice/user@1000.service/app.slice/flywheel-hub.service"
        );
        assert_eq!(unit_of(&cgroup).as_deref(), Some("flywheel-hub.service"));
        assert_eq!(unit_of("/user.slice/session-2.scope"), None);
        assert_eq!(parse_cgroup("1:name=systemd:/x\n"), None);
        assert_eq!(parse_cgroup("0::relative\n"), None);
    }

    #[test]
    fn the_procs_file_is_found_under_the_first_root_that_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(b.join("app.slice/x.service")).unwrap();
        std::fs::write(b.join("app.slice/x.service/cgroup.procs"), "").unwrap();
        let roots = [a.to_str().unwrap(), b.to_str().unwrap()];
        assert_eq!(
            procs_file(&roots, "/app.slice/x.service"),
            Some(b.join("app.slice/x.service/cgroup.procs"))
        );
        assert_eq!(procs_file(&roots, "/app.slice/y.service"), None);
    }

    #[test]
    fn joining_the_cgroup_one_is_in_is_a_no_op() {
        if let Some(own) = own_cgroup() {
            assert!(own.starts_with('/'));
            join(&own).unwrap();
            assert_eq!(own_cgroup(), Some(own));
        }
        let error = join("/fw-hub-no-such.slice/x.service").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn only_a_unit_without_a_notify_socket_blocks_a_handoff() {
        let simple = Service {
            notify_socket: None,
            cgroup: Some("/app.slice/my-hub.service".into()),
        };
        let reason = simple.blocker().unwrap();
        assert!(reason.contains("my-hub.service"), "{reason}");
        assert!(reason.contains("install-service --force"), "{reason}");
        assert!(reason.contains("restart my-hub.service"), "{reason}");
        assert!(simple.adopt().is_err());
        let notify = Service {
            notify_socket: Some("/run/notify".into()),
            cgroup: None,
        };
        assert_eq!(notify.blocker(), None);
        assert_eq!(notify.unit(), "flywheel-hub.service");
    }

    #[test]
    fn only_a_process_outside_the_units_cgroup_is_an_outsider() {
        let mut service = Service {
            notify_socket: Some("/run/notify".into()),
            cgroup: own_cgroup(),
        };
        let me = std::process::id();
        if service.cgroup.is_some() {
            assert_eq!(service.outsider(me), None);
            let reason = service.outsider(u32::MAX).unwrap();
            assert!(reason.contains("not in the cgroup"), "{reason}");
        }
        service.cgroup = Some("/elsewhere/x.service".into());
        assert!(service.outsider(me).unwrap().contains("x.service"));
        service.notify_socket = None;
        assert_eq!(service.outsider(me), None);
        service.notify_socket = Some("/run/notify".into());
        service.cgroup = None;
        assert_eq!(service.outsider(me), None);
    }

    #[test]
    fn a_detached_hub_is_never_a_service() {
        assert_eq!(detect(true, Some("/run/notify".into())), None);
        let service = detect(false, Some("/run/notify".into())).unwrap();
        assert_eq!(service.notify_socket.as_deref(), Some("/run/notify"));
        assert_eq!(service.cgroup, own_cgroup());
    }
}
