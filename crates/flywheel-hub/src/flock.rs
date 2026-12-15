use std::fs::File;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const HELD_ENV: &str = "FLYWHEEL_FLOCKS_HELD";

const POLL: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct Held {
    file: File,
    path: PathBuf,
}

impl Held {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn child_env(&self) -> String {
        let mine = format!("{} {}", std::process::id(), self.path.display());
        match std::env::var(HELD_ENV) {
            Ok(up) if !up.trim().is_empty() => format!("{}\n{mine}", up.trim_end()),
            _ => mine,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn hold(
    path: &Path,
    wait: Duration,
    label: &str,
    waiting: &mut dyn FnMut(&str),
) -> Result<Held, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(ancestor) = held_by_ancestor(path) {
        return Err(format!(
            "the lock {} is already held by your ancestor {}: this process runs inside that \
             hold, so waiting for it would wait on itself (nested scripts/check.sh runs: \
             FLYWHEEL_CHECK_LOCK=0)",
            path.display(),
            crate::procs::describe(ancestor)
        ));
    }
    wait_for(&file, path, wait, waiting)?;
    note_holder(&file, label);
    Ok(Held {
        file,
        path: path.to_path_buf(),
    })
}

pub fn wait_for(
    file: &File,
    path: &Path,
    wait: Duration,
    waiting: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    let mut told = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("lock {}: {e}", path.display()));
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "waited {} for the lock {}, held by {}",
                span(wait),
                path.display(),
                holder(path)
            ));
        }
        if !told {
            waiting(&holder(path));
            told = true;
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn note_holder(file: &File, label: &str) {
    let mut file = file;
    let _ = file.set_len(0);
    let _ = std::io::Seek::rewind(&mut file);
    let _ = writeln!(file, "{} {label}", std::process::id());
}

pub fn holder(path: &Path) -> String {
    if let Some(pid) = lock_pids(path)
        .into_iter()
        .find(|p| crate::procs::command(*p, 1).is_some())
    {
        return crate::procs::describe(pid);
    }
    if let Some(pid) = topmost_with_lock(path) {
        return crate::procs::describe(pid);
    }
    let note = std::fs::read_to_string(path).unwrap_or_default();
    let mut words = note.lines().next().unwrap_or("").splitn(2, ' ');
    match words.next().and_then(|p| p.parse::<u32>().ok()) {
        Some(pid) => {
            let label = words.next().unwrap_or("").trim();
            format!("pid {pid} ({label}), as its file says")
        }
        None => "an unknown process".to_owned(),
    }
}

fn topmost_with_lock(path: &Path) -> Option<u32> {
    let holders: Vec<u32> = std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| crate::doctor::running::hub_holds_lock(*pid, path) == Some(true))
        .collect();
    holders
        .iter()
        .copied()
        .find(|pid| crate::procs::parent(*pid).is_none_or(|up| !holders.contains(&up)))
}

pub fn held_by_ancestor(path: &Path) -> Option<u32> {
    let me = std::process::id();
    let ancestors = crate::procs::ancestors(me);
    let marked = std::env::var(HELD_ENV).unwrap_or_default();
    let named = marked
        .lines()
        .filter_map(|line| {
            let (pid, held) = line.trim().split_once(' ')?;
            Some((pid.parse::<u32>().ok()?, PathBuf::from(held)))
        })
        .filter(|(_, held)| same_file(held, path))
        .map(|(pid, _)| pid)
        .find(|pid| ancestors.contains(pid));
    named.or_else(|| {
        ancestors
            .iter()
            .copied()
            .find(|up| crate::doctor::running::hub_holds_lock(*up, path) == Some(true))
    })
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (crate::util::canonical(a), crate::util::canonical(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(not(unix))]
pub fn lock_pids(_path: &Path) -> Vec<u32> {
    Vec::new()
}

#[cfg(unix)]
pub fn lock_pids(path: &Path) -> Vec<u32> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let dev = meta.dev();
    let want = format!(
        "{:02x}:{:02x}:{}",
        libc::major(dev as libc::dev_t),
        libc::minor(dev as libc::dev_t),
        meta.ino()
    );
    let table = std::fs::read_to_string("/proc/locks").unwrap_or_default();
    locks_on(&table, &want)
}

#[cfg_attr(not(unix), allow(dead_code))]
fn locks_on(table: &str, want: &str) -> Vec<u32> {
    table
        .lines()
        .filter(|l| !l.contains("->"))
        .filter_map(|l| {
            let fields: Vec<&str> = l.split_whitespace().collect();
            let at = fields.iter().position(|f| *f == "FLOCK")?;
            let pid = fields.get(at + 3)?.parse().ok()?;
            (*fields.get(at + 4)? == want).then_some(pid)
        })
        .collect()
}

pub fn span(d: Duration) -> String {
    let secs = d.as_secs();
    match (secs / 3600, secs % 3600 / 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h{m}m"),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn proc_locks_lines_name_their_holders_not_their_waiters() {
        let table = "1: FLOCK  ADVISORY  WRITE 120208 08:20:1234 0 EOF\n\
                     1: -> FLOCK  ADVISORY  WRITE 999 08:20:1234 0 EOF\n\
                     2: POSIX  ADVISORY  WRITE 77 08:20:1234 0 EOF\n\
                     3: FLOCK  ADVISORY  WRITE 55 08:20:99 0 EOF\n";
        assert_eq!(locks_on(table, "08:20:1234"), vec![120_208]);
    }

    #[test]
    fn a_held_lock_is_waited_for_only_as_long_as_asked_and_its_holder_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/check.lock");
        let held = hold(
            &path,
            Duration::from_secs(1),
            "scripts/check.sh",
            &mut |_| {},
        )
        .unwrap();
        let started = Instant::now();
        let mut heard = String::new();
        let e = hold(&path, Duration::from_secs(1), "second", &mut |h| {
            heard = h.to_owned();
        })
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        let me = std::process::id();
        assert!(
            e.contains("waited 1s for the lock") && e.contains(&format!("pid {me}")),
            "{e}"
        );
        assert!(heard.contains(&format!("pid {me}")), "{heard}");
        drop(held);
        hold(&path, Duration::from_secs(1), "third", &mut |_| {}).unwrap();
    }

    #[test]
    fn a_child_asking_for_its_ancestors_lock_fails_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("check.lock");
        let held = hold(&path, Duration::from_secs(1), "check.sh", &mut |_| {}).unwrap();
        let exe = std::env::current_exe().unwrap();
        for marked in [true, false] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--ignored",
                "--exact",
                "flock::tests::child_takes_the_lock",
                "--nocapture",
            ])
            .env("FLYWHEEL_TEST_LOCK", &path)
            .env_remove(HELD_ENV);
            if marked {
                cmd.env(HELD_ENV, held.child_env());
            }
            let started = Instant::now();
            let out = cmd.output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the child waited"
            );
            assert!(
                text.contains("CHILD: the lock") && text.contains("already held by your ancestor"),
                "marked {marked}: {text}"
            );
        }
    }

    #[test]
    #[ignore = "run by a_child_asking_for_its_ancestors_lock_fails_at_once"]
    fn child_takes_the_lock() {
        let Some(path) = std::env::var_os("FLYWHEEL_TEST_LOCK") else {
            return;
        };
        match hold(
            Path::new(&path),
            Duration::from_secs(3600),
            "child",
            &mut |_| {},
        ) {
            Ok(_) => println!("CHILD: took it"),
            Err(e) => println!("CHILD: {e}"),
        }
    }
}
