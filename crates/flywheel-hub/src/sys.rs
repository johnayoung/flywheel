//! The native Windows hub's process, disk, host, and console calls: what
//! the unix code reaches through `libc` (kill, statvfs, gethostname,
//! termios). Unix keeps its own calls at their call sites.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    TerminateProcess,
};

/// An open process handle, closed on drop.
struct Process(HANDLE);

impl Process {
    fn open(pid: u32, access: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        // SAFETY: OpenProcess takes plain values; a null return is checked.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `Process::open` and not closed.
        unsafe { CloseHandle(self.0) };
    }
}

/// Whether `pid` names a running process. One this user may not query
/// (access denied) exists, so it counts as running.
pub fn process_alive(pid: u32) -> bool {
    let Some(process) = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return std::io::Error::last_os_error().raw_os_error()
            == Some(windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32);
    };
    let mut code = 0u32;
    // SAFETY: `code` is a valid out pointer for the call; the handle is open.
    let ok = unsafe { GetExitCodeProcess(process.0, &raw mut code) } != 0;
    ok && code == STILL_ACTIVE as u32
}

/// End `pid` at once (exit code 1). Windows has no catchable termination
/// signal for a console-less process: this is both SIGTERM and SIGKILL.
pub fn terminate(pid: u32) -> std::io::Result<()> {
    let process =
        Process::open(pid, PROCESS_TERMINATE).ok_or_else(std::io::Error::last_os_error)?;
    // SAFETY: the handle is open with PROCESS_TERMINATE.
    if unsafe { TerminateProcess(process.0, 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Every process descended from `pid` (children, their children, ...),
/// from one snapshot of the process table. Parent ids are recycled on
/// Windows, so a process whose parent exited before it started can be
/// listed under a later process of that id; callers end trees they own.
pub fn descendants(pid: u32) -> Vec<u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: a snapshot of every process; checked against the invalid value.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    // SAFETY: PROCESSENTRY32W is plain data; dwSize is set before use.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX);
    // SAFETY: `entry` is a valid, sized PROCESSENTRY32W; the snapshot is open.
    let mut more = unsafe { Process32FirstW(snapshot, &raw mut entry) } != 0;
    while more {
        pairs.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &raw mut entry) } != 0;
    }
    // SAFETY: the snapshot handle is open and ours.
    unsafe { CloseHandle(snapshot) };
    let mut found = Vec::new();
    let mut frontier = vec![pid];
    while let Some(parent) = frontier.pop() {
        for &(child, of) in &pairs {
            if of == parent && child != pid && child != 0 && !found.contains(&child) {
                found.push(child);
                frontier.push(child);
            }
        }
    }
    found
}

/// End `pid` and everything descended from it, deepest first. Returns
/// whether anything was ended.
pub fn terminate_tree(pid: u32) -> bool {
    let mut ended = false;
    for child in descendants(pid).into_iter().rev() {
        ended |= terminate(child).is_ok();
    }
    ended | terminate(pid).is_ok()
}

/// How long ago this process was created (`GetProcessTimes`).
pub fn process_age() -> Option<std::time::Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
    // SAFETY: the pseudo handle needs no closing; the out pointers are
    // valid FILETIMEs for the calls.
    unsafe {
        if GetProcessTimes(
            GetCurrentProcess(),
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        ) == 0
        {
            return None;
        }
        GetSystemTimeAsFileTime(&raw mut now);
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // FILETIME counts 100 ns intervals.
    let age = ticks(now).checked_sub(ticks(created))?;
    Some(std::time::Duration::from_nanos(age.saturating_mul(100)))
}

/// This machine's DNS host name.
pub fn hostname() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut len = u32::try_from(buf.len()).unwrap_or(0);
    // SAFETY: `buf` holds `len` u16s; the call writes at most that many.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &raw mut len) } == 0 {
        return None;
    }
    let name = String::from_utf16_lossy(&buf[..usize::try_from(len).ok()?]);
    (!name.is_empty()).then_some(name)
}

/// A volume's space, in bytes.
#[derive(Debug, Clone, Copy)]
pub struct DiskSpace {
    /// Free to this user (quotas applied).
    pub available: u64,
    pub total: u64,
    /// Free on the volume.
    pub total_free: u64,
}

/// The space of the volume holding `path`.
pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut available, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the three are valid out pointers.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut available,
            &raw mut total,
            &raw mut total_free,
        )
    } != 0;
    ok.then_some(DiskSpace {
        available,
        total,
        total_free,
    })
}

/// Bytes free to this user on the volume holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    disk_space(path).map(|space| space.available)
}

/// Turn the console's input echo off (`false`) or back on; returns the
/// previous mode to restore, or `None` when stdin is not a console.
pub fn set_stdin_echo(on: bool) -> Option<u32> {
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };
    // SAFETY: GetStdHandle takes a constant; the mode calls take the
    // returned handle and a valid out pointer.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(handle, &raw mut mode) == 0 {
            return None;
        }
        let next = if on {
            mode | ENABLE_ECHO_INPUT
        } else {
            mode & !ENABLE_ECHO_INPUT
        };
        SetConsoleMode(handle, next);
        Some(mode)
    }
}

/// Put back a console input mode [`set_stdin_echo`] returned.
pub fn restore_stdin_mode(mode: u32) {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};
    // SAFETY: as in `set_stdin_echo`.
    unsafe {
        SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mode);
    }
}
