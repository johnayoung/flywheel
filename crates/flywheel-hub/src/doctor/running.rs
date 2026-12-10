use super::{Check, Level};
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Running {
    pub pid: u32,
    pub listen: SocketAddr,
    pub port: u16,
    pub version: Option<String>,
    pub binary: Option<PathBuf>,
    pub path: Option<OsString>,
    pub unit: Option<String>,
    pub live_handoff: bool,
}

pub(crate) fn running_hub(dir: &Path) -> Option<Running> {
    let info = crate::remote::RuntimeInfo::read(dir).ok().flatten()?;
    let held = match hub_holds_lock(info.pid, &dir.join(crate::remote::LOCK_FILE)) {
        Some(held) => held,
        None => crate::daemon::process_alive(info.pid),
    };
    if !held {
        return None;
    }
    #[cfg(unix)]
    let description = crate::handoff::describe_within(dir, Duration::from_secs(2)).ok();
    #[cfg(unix)]
    let unit = description
        .as_ref()
        .and_then(|d| d.service.as_ref())
        .map(crate::systemd::Service::unit)
        .or_else(|| crate::handoff::systemd_unit(info.pid));
    #[cfg(unix)]
    let live_handoff = description
        .as_ref()
        .is_some_and(|d| d.unsupported.is_none());
    #[cfg(unix)]
    let (version, binary) = description.map_or((None, None), |d| (Some(d.version), d.binary));
    #[cfg(not(unix))]
    let (version, binary, unit, live_handoff) = (None, None, None, false);
    Some(Running {
        pid: info.pid,
        listen: info.listen,
        port: info.listen.port(),
        version,
        binary,
        path: process_path(info.pid),
        unit,
        live_handoff,
    })
}

#[cfg(not(unix))]
pub(crate) fn hub_holds_lock(_pid: u32, _path: &Path) -> Option<bool> {
    None
}

#[cfg(unix)]
pub(crate) fn hub_holds_lock(pid: u32, path: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let target = std::fs::metadata(path).ok()?;
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    for fd in fds.flatten() {
        let Ok(meta) = std::fs::metadata(fd.path()) else {
            continue;
        };
        if meta.dev() != target.dev() || meta.ino() != target.ino() {
            continue;
        }
        let info = std::fs::read_to_string(format!(
            "/proc/{pid}/fdinfo/{}",
            fd.file_name().to_string_lossy()
        ))
        .ok()?;
        if fdinfo_has_flock(&info) {
            return Some(true);
        }
    }
    Some(false)
}

pub fn fdinfo_has_flock(info: &str) -> bool {
    info.lines().any(|line| {
        line.strip_prefix("lock:")
            .is_some_and(|rest| rest.split_whitespace().nth(1) == Some("FLOCK"))
    })
}

#[cfg(not(unix))]
fn process_path(_pid: u32) -> Option<OsString> {
    None
}

#[cfg(unix)]
fn process_path(pid: u32) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    environ
        .split(|b| *b == 0)
        .find_map(|entry| entry.strip_prefix(b"PATH="))
        .map(|value| OsStr::from_bytes(value).to_os_string())
}

pub(crate) fn hub_check(hub: &Option<Running>, exe: Option<&Path>, dir: &Path) -> Check {
    let id = "hub";
    let Some(hub) = hub else {
        return Check::new(id, Level::Info, crate::endpoint::no_hub_message(dir))
            .fix("`fw hub start` (detached) or `fw hub serve` (foreground)");
    };
    let version = hub
        .version
        .as_deref()
        .map_or_else(String::new, |v| format!(" flywheel {v}"));
    let mut check = Check::new(
        id,
        Level::Ok,
        format!("running (pid {}{version}) on {}", hub.pid, hub.listen),
    );
    if let Some(binary) = &hub.binary {
        check = check.detail(format!("binary: {}", binary.display()));
    }
    let skew = hub
        .version
        .as_deref()
        .is_some_and(|v| v != env!("CARGO_PKG_VERSION"));
    if skew {
        check.level = Level::Warn;
        check.summary.push_str(&format!(
            "; this CLI is flywheel {}",
            env!("CARGO_PKG_VERSION")
        ));
        check = check.fix(match exe {
            Some(exe) => format!(
                "`fw hub upgrade --binary {}` (live handoff: no session restarts)",
                exe.display()
            ),
            None => "`fw hub upgrade` (live handoff: no session restarts)".to_owned(),
        });
    }
    check
}
