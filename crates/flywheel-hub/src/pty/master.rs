//! The PTY master a session holds, and the pidfd a live handoff passes on
//! (unix).

use portable_pty::{MasterPty, PtySize};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

/// The PTY master a session holds: portable-pty's for a session this
/// process spawned, a plain descriptor for an adopted one.
pub(crate) enum Master {
    Spawned(Box<dyn MasterPty + Send>),
    #[cfg(unix)]
    Adopted(OwnedFd),
}

impl Master {
    pub(crate) fn resize(&self, size: PtySize) -> std::io::Result<()> {
        match self {
            Self::Spawned(master) => master
                .resize(size)
                .map_err(|e| std::io::Error::other(e.to_string())),
            #[cfg(unix)]
            Self::Adopted(fd) => set_winsize(fd.as_raw_fd(), size),
        }
    }

    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> Option<RawFd> {
        match self {
            Self::Spawned(master) => master.as_raw_fd(),
            Self::Adopted(fd) => Some(fd.as_raw_fd()),
        }
    }
}

#[cfg(unix)]
pub(crate) fn set_winsize(fd: RawFd, size: PtySize) -> std::io::Result<()> {
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };
    // SAFETY: TIOCSWINSZ reads one `winsize`, valid for the call; `fd` is
    // the open master this session owns.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &raw const winsize) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A pidfd for process `pid` (Linux 5.3+); `None` elsewhere, on older
/// kernels, or when the process is gone. Close-on-exec.
#[cfg(target_os = "linux")]
pub(crate) fn pidfd_open(pid: u32) -> Option<OwnedFd> {
    use std::os::fd::FromRawFd;
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: pidfd_open(2) takes a pid and flags and returns a new
    // descriptor or -1; it touches no memory of ours.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    let fd = RawFd::try_from(fd).ok().filter(|&fd| fd >= 0)?;
    // SAFETY: the kernel just returned this descriptor, owned by nobody else.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn pidfd_open(_pid: u32) -> Option<OwnedFd> {
    None
}
