pub fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

pub fn ancestors(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut at = pid;
    while let Some(up) = parent(at) {
        if up == 0 || up == at || found.contains(&up) || found.len() >= 256 {
            break;
        }
        found.push(up);
        at = up;
    }
    found
}

pub fn is_within(pid: u32, ancestor: u32) -> bool {
    pid == ancestor || ancestors(pid).contains(&ancestor)
}

pub fn command(pid: u32, max: usize) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let text = raw
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    Some(if text.chars().count() > max {
        let cut: String = text.chars().take(max.saturating_sub(3)).collect();
        format!("{cut}...")
    } else {
        text
    })
}

pub fn describe(pid: u32) -> String {
    match command(pid, 160) {
        Some(cmd) => format!("pid {pid} ({cmd})"),
        None => format!("pid {pid}"),
    }
}

pub fn wchan(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/wchan")).ok()?;
    let text = text.trim();
    (!text.is_empty() && text != "0").then(|| text.to_owned())
}

fn parents() -> Vec<(u32, u32)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, parent(pid)?)))
        .collect()
}

pub fn tree(pid: u32, max: usize) -> Vec<String> {
    let all = parents();
    let mut lines = Vec::new();
    let mut left = 0usize;
    let mut stack = vec![(pid, 0usize)];
    while let Some((at, depth)) = stack.pop() {
        if lines.len() >= max {
            left += 1;
            continue;
        }
        let Some(cmd) = command(at, 120) else {
            continue;
        };
        let waiting = wchan(at)
            .filter(|w| w.contains("lock") || w.contains("futex"))
            .map(|w| format!(" [waiting in {w}]"))
            .unwrap_or_default();
        lines.push(format!("{}{at} {cmd}{waiting}", "  ".repeat(depth)));
        let mut kids: Vec<u32> = all
            .iter()
            .filter(|(_, up)| *up == at)
            .map(|(p, _)| *p)
            .collect();
        kids.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(kids.into_iter().map(|k| (k, depth + 1)));
    }
    if left > 0 {
        lines.push(format!("... {left} more"));
    }
    lines
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_child_sees_this_process_among_its_ancestors() {
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let me = std::process::id();
        let child = Reap(
            std::process::Command::new("sleep")
                .arg("5")
                .spawn()
                .unwrap(),
        );
        let child = &child.0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !command(child.id(), 100).is_some_and(|c| c.starts_with("sleep 5")) {
            assert!(std::time::Instant::now() < deadline, "sleep never ran");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(parent(child.id()), Some(me));
        assert!(is_within(child.id(), me));
        assert!(!is_within(me, child.id()));
        assert!(command(child.id(), 100).unwrap().starts_with("sleep 5"));
        let shown = tree(me, 400);
        assert!(shown[0].starts_with(&format!("{me} ")), "{shown:?}");
        assert!(
            shown
                .iter()
                .any(|l| l.starts_with(&format!("  {} sleep 5", child.id()))),
            "{shown:?}"
        );
        assert!(!ancestors(me).is_empty());
        assert!(describe(me).starts_with(&format!("pid {me} (")));
    }
}
