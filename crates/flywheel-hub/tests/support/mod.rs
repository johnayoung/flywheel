#![allow(dead_code)]

mod script;

#[allow(unused_imports)]
pub use script::write_script;

use flywheel_hub::{Hub, HubError, HubOptions};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn open_hub(options: HubOptions) -> Arc<Hub> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Hub::open(options.clone()) {
            Err(HubError::InUse(_)) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result.unwrap(),
        }
    }
}

pub fn child_reaped(pid: i32) -> bool {
    // SAFETY: kill(2) with signal 0 only probes for existence.
    let probed = unsafe { libc::kill(pid, 0) };
    probed != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub fn orphan_exited(pid: i32) -> bool {
    if child_reaped(pid) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let mut fields = stat.rsplit(')').next().unwrap_or("").split_whitespace();
                let state = fields.next();
                let ppid: Option<u32> = fields.next().and_then(|p| p.parse().ok());
                matches!(state, Some("Z" | "X" | "x")) && ppid != Some(std::process::id())
            }
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}
