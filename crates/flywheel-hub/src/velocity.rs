use crate::git::git_answer;
use crate::hub::{Hub, HubError};
use chrono::{Datelike, Local, NaiveDate, TimeZone};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

pub const DEFAULT_DAYS: u32 = 30;
pub const MAX_DAYS: u32 = 90;
const DAY: i64 = 86_400;
const REWORK_WINDOW: i64 = 14 * DAY;
const ESCAPE_AFTER: i64 = DAY;
const MIN_LINES: u32 = 3;
const CACHE_CAP: usize = 20_000;
const PREFETCH_THREADS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Feature,
    Fix,
    Other,
}

#[derive(Debug, Clone, Default)]
struct Side {
    shas: Vec<String>,
    feat: Option<String>,
    fix: Option<String>,
    revert: bool,
    reverts: Vec<String>,
}

#[derive(Debug)]
struct Landing {
    sha: String,
    parent: Option<String>,
    time: i64,
    subject: String,
    kind: Kind,
    revert: bool,
    reverts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Matured {
    pub features: usize,
    pub escaped: usize,
    pub within_24h: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Week {
    pub start: String,
    pub landings: usize,
    pub features: usize,
    pub fixes: usize,
    pub escaped: usize,
    pub within_24h: usize,
    pub maturing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Touch {
    pub sha: String,
    pub subject: String,
    pub lag_hours: i64,
    pub lines: u32,
    pub revert: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reworked {
    pub sha: String,
    pub subject: String,
    pub landed_at: i64,
    pub escaped: bool,
    pub fixes: Vec<Touch>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Velocity {
    pub repo: String,
    pub branch: String,
    pub days: u32,
    pub since: String,
    pub landings: usize,
    pub features: usize,
    pub fixes: usize,
    pub reverts: usize,
    pub matured: Matured,
    pub weeks: Vec<Week>,
    pub reworked: Vec<Reworked>,
}

type Blamed = Arc<HashMap<String, u32>>;
type Cache<V> = Mutex<HashMap<(PathBuf, String), V>>;

fn blame_cache() -> &'static Cache<Blamed> {
    static CACHE: OnceLock<Cache<Blamed>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn side_cache() -> &'static Cache<Arc<Side>> {
    static CACHE: OnceLock<Cache<Arc<Side>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cached<V: Clone>(
    cache: &Cache<V>,
    repo: &Path,
    sha: &str,
    make: impl FnOnce() -> Result<V, String>,
) -> Result<V, String> {
    let key = (repo.to_path_buf(), sha.to_owned());
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return Ok(hit.clone());
    }
    let value = make()?;
    let mut map = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() >= CACHE_CAP {
        map.clear();
    }
    map.insert(key, value.clone());
    Ok(value)
}

fn invalid(message: impl Into<String>) -> HubError {
    HubError::State(crate::state::StateError::Invalid(message.into()))
}

impl Hub {
    pub fn velocity(
        &self,
        workspace: &str,
        folder: Option<usize>,
        days: Option<u32>,
    ) -> Result<Velocity, HubError> {
        let workspace = self.workspace(workspace)?;
        let folder = workspace
            .folders
            .get(folder.unwrap_or(0))
            .ok_or_else(|| invalid("no such folder in the workspace"))?;
        let (repo, _) = crate::git::main_worktree(&folder.path).map_err(invalid)?;
        let branch = crate::sweep::default_branch(&repo)
            .map_err(invalid)?
            .ok_or_else(|| invalid(format!("{} has no default branch", repo.display())))?;
        let now = crate::telemetry::now_ms() / 1000;
        velocity(&repo, &branch, days.unwrap_or(DEFAULT_DAYS), now).map_err(invalid)
    }
}

pub fn conventional(subject: &str) -> Option<&'static str> {
    let subject = subject.trim_start();
    if subject.starts_with("Revert \"") {
        return Some("revert");
    }
    let head = subject.split_once(':')?.0;
    let head = head.strip_suffix('!').unwrap_or(head);
    let kind = match head.split_once('(') {
        Some((kind, scope)) if scope.ends_with(')') && !scope[..scope.len() - 1].contains(')') => {
            kind
        }
        Some(_) => return None,
        None => head,
    };
    match kind.to_ascii_lowercase().as_str() {
        "feat" => Some("feat"),
        "fix" => Some("fix"),
        "revert" => Some("revert"),
        _ => None,
    }
}

fn revert_targets(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("This reverts commit ") {
        rest = &rest[at + "This reverts commit ".len()..];
        let sha: String = rest
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect::<String>()
            .to_ascii_lowercase();
        if sha.len() >= 7 {
            out.push(sha);
        }
    }
    out
}

fn records(out: &str) -> impl Iterator<Item = Vec<&str>> {
    out.split('\x1e')
        .map(|r| r.trim_start_matches('\n'))
        .filter(|r| !r.is_empty())
        .map(|r| r.splitn(5, '\0').collect::<Vec<&str>>())
}

fn log(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_answer(repo, args).map(|(_, out)| out)
}

fn side(repo: &Path, merge: &str) -> Result<Arc<Side>, String> {
    cached(side_cache(), repo, merge, || {
        let range = format!("{merge}^1..{merge}");
        let out = log(
            repo,
            &["log", "--reverse", "--format=%H%x00%s%x00%b%x1e", &range],
        )?;
        let mut found = Side::default();
        for fields in records(&out) {
            let [sha, subject, body] = fields[..] else {
                continue;
            };
            found.shas.push(sha.to_owned());
            match conventional(subject) {
                Some("feat") if found.feat.is_none() => found.feat = Some(subject.to_owned()),
                Some("fix") if found.fix.is_none() => found.fix = Some(subject.to_owned()),
                Some("revert") => {
                    found.revert = true;
                    if found.fix.is_none() {
                        found.fix = Some(subject.to_owned());
                    }
                }
                _ => {}
            }
            found.reverts.extend(revert_targets(body));
        }
        Ok(Arc::new(found))
    })
}

fn old_ranges(diff: &str) -> Vec<(String, Vec<(u32, u32)>)> {
    let mut out: Vec<(String, Vec<(u32, u32)>)> = Vec::new();
    let mut header = false;
    let mut current: Option<usize> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            header = true;
            current = None;
            continue;
        }
        if header && let Some(path) = line.strip_prefix("--- ") {
            current = path.strip_prefix("a/").map(|p| {
                out.push((p.to_owned(), Vec::new()));
                out.len() - 1
            });
            continue;
        }
        let Some(hunk) = line.strip_prefix("@@ -") else {
            continue;
        };
        header = false;
        let Some(at) = current else { continue };
        let old = hunk.split(' ').next().unwrap_or("");
        let (start, count) = match old.split_once(',') {
            Some((s, n)) => (s.parse::<u32>(), n.parse::<u32>()),
            None => (old.parse::<u32>(), Ok(1)),
        };
        if let (Ok(start), Ok(count)) = (start, count)
            && count > 0
            && start > 0
        {
            out[at].1.push((start, start + count - 1));
        }
    }
    out.retain(|(_, ranges)| !ranges.is_empty());
    out
}

fn is_sha(word: &str) -> bool {
    (word.len() == 40 || word.len() == 64) && word.bytes().all(|b| b.is_ascii_hexdigit())
}

fn count_porcelain(out: &str, counts: &mut HashMap<String, u32>) {
    let mut sha = "";
    for line in out.lines() {
        if line.starts_with('\t') {
            if !sha.is_empty() {
                *counts.entry(sha.to_owned()).or_default() += 1;
            }
            continue;
        }
        let word = line.split(' ').next().unwrap_or("");
        if is_sha(word) {
            sha = word;
        }
    }
}

fn is_doc(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".md")
}

fn blamed(repo: &Path, sha: &str, parent: &str) -> Result<Blamed, String> {
    cached(blame_cache(), repo, sha, || {
        let (_, diff) = git_answer(
            repo,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "-M",
                parent,
                sha,
            ],
        )?;
        let mut counts = HashMap::new();
        for (path, ranges) in old_ranges(&diff) {
            if is_doc(&path) {
                continue;
            }
            let mut args = vec!["blame".to_owned(), "--porcelain".to_owned()];
            for (a, b) in ranges {
                args.push("-L".to_owned());
                args.push(format!("{a},{b}"));
            }
            args.extend([parent.to_owned(), "--".to_owned(), path]);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if let Ok((true, out)) = git_answer(repo, &args) {
                count_porcelain(&out, &mut counts);
            }
        }
        Ok(Arc::new(counts))
    })
}

fn prefetch(repo: &Path, found: &[(Landing, Arc<Side>)]) {
    let fixes: Vec<(&str, &str)> = found
        .iter()
        .filter(|(l, _)| l.kind == Kind::Fix)
        .filter_map(|(l, _)| Some((l.sha.as_str(), l.parent.as_deref()?)))
        .collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..PREFETCH_THREADS.min(fixes.len()) {
            scope.spawn(|| {
                while let Some((sha, parent)) = fixes.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = blamed(repo, sha, parent);
                }
            });
        }
    });
}

fn landings(repo: &Path, branch: &str, since: i64) -> Result<Vec<(Landing, Arc<Side>)>, String> {
    let since_arg = format!("--since=@{since}");
    let out = log(
        repo,
        &[
            "log",
            "--first-parent",
            "--format=%H%x00%P%x00%ct%x00%s%x00%b%x1e",
            &since_arg,
            branch,
            "--",
        ],
    )?;
    let mut found = Vec::new();
    for fields in records(&out) {
        let [sha, parents, time, subject, body] = fields[..] else {
            continue;
        };
        let Ok(time) = time.trim().parse::<i64>() else {
            continue;
        };
        if time < since {
            continue;
        }
        let parents: Vec<&str> = parents.split_whitespace().collect();
        let landing = |kind, subject: &str, revert, reverts| Landing {
            sha: sha.to_owned(),
            parent: parents.first().map(|p| (*p).to_owned()),
            time,
            subject: subject.to_owned(),
            kind,
            revert,
            reverts,
        };
        if parents.len() > 1 {
            let merged = side(repo, sha)?;
            let (kind, shown) = match (&merged.feat, &merged.fix) {
                (Some(feat), _) => (Kind::Feature, feat.as_str()),
                (None, Some(fix)) => (Kind::Fix, fix.as_str()),
                _ => (Kind::Other, subject),
            };
            found.push((
                landing(kind, shown, merged.revert, merged.reverts.clone()),
                merged,
            ));
        } else {
            let (kind, revert) = match conventional(subject) {
                Some("feat") => (Kind::Feature, false),
                Some("fix") => (Kind::Fix, false),
                Some("revert") => (Kind::Fix, true),
                _ => (Kind::Other, false),
            };
            let own = Arc::new(Side {
                shas: vec![sha.to_owned()],
                ..Side::default()
            });
            found.push((landing(kind, subject, revert, revert_targets(body)), own));
        }
    }
    found.reverse();
    Ok(found)
}

fn local_date(t: i64) -> NaiveDate {
    Local
        .timestamp_opt(t, 0)
        .earliest()
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

fn monday(date: NaiveDate) -> NaiveDate {
    date - chrono::Days::new(u64::from(date.weekday().num_days_from_monday()))
}

pub fn velocity(repo: &Path, branch: &str, days: u32, now: i64) -> Result<Velocity, String> {
    let days = days.clamp(1, MAX_DAYS);
    let since = now - i64::from(days) * DAY;
    let found = landings(repo, branch, since)?;
    let mut owner: HashMap<&str, usize> = HashMap::new();
    for (i, (_, side)) in found.iter().enumerate() {
        for sha in &side.shas {
            owner.insert(sha.as_str(), i);
        }
    }
    let lookup = |target: &str| -> Option<usize> {
        owner.get(target).copied().or_else(|| {
            owner
                .iter()
                .find(|(sha, _)| sha.starts_with(target))
                .map(|(_, i)| *i)
        })
    };
    prefetch(repo, &found);
    let mut touches: BTreeMap<usize, Vec<(usize, u32, bool)>> = BTreeMap::new();
    for (l, (fix, _)) in found.iter().enumerate() {
        if fix.kind != Kind::Fix {
            continue;
        }
        let in_window = |f: usize| {
            let feature = &found[f].0;
            let lag = fix.time - feature.time;
            f != l && feature.kind == Kind::Feature && lag > 0 && lag <= REWORK_WINDOW
        };
        let mut lines: HashMap<usize, u32> = HashMap::new();
        if let Some(parent) = &fix.parent {
            for (sha, n) in blamed(repo, &fix.sha, parent)?.iter() {
                if let Some(f) = owner.get(sha.as_str()).copied()
                    && in_window(f)
                {
                    *lines.entry(f).or_default() += n;
                }
            }
        }
        let mut linked: Vec<usize> = fix
            .reverts
            .iter()
            .filter_map(|t| lookup(t))
            .filter(|f| in_window(*f))
            .collect();
        linked.sort_unstable();
        linked.dedup();
        for (f, n) in &lines {
            if *n >= MIN_LINES && !linked.contains(f) {
                touches.entry(*f).or_default().push((l, *n, false));
            }
        }
        for f in linked {
            let n = lines.get(&f).copied().unwrap_or(0);
            touches.entry(f).or_default().push((l, n, true));
        }
    }
    let escaped_of = |f: usize| {
        touches.get(&f).map(|ts| {
            ts.iter()
                .any(|(l, _, _)| found[*l].0.time - found[f].0.time > ESCAPE_AFTER)
        })
    };
    let matured_at = now - REWORK_WINDOW;
    let mut matured = Matured {
        features: 0,
        escaped: 0,
        within_24h: 0,
    };
    let mut weeks: BTreeMap<NaiveDate, Week> = BTreeMap::new();
    let last = monday(local_date(now));
    let mut start = monday(local_date(since));
    let maturing_after = local_date(matured_at);
    while start <= last {
        weeks.insert(
            start,
            Week {
                start: start.format("%Y-%m-%d").to_string(),
                landings: 0,
                features: 0,
                fixes: 0,
                escaped: 0,
                within_24h: 0,
                maturing: start + chrono::Days::new(7) > maturing_after,
            },
        );
        start = start + chrono::Days::new(7);
    }
    for (i, (landing, _)) in found.iter().enumerate() {
        let Some(week) = weeks.get_mut(&monday(local_date(landing.time))) else {
            continue;
        };
        week.landings += 1;
        match landing.kind {
            Kind::Fix => week.fixes += 1,
            Kind::Feature => {
                week.features += 1;
                let verdict = escaped_of(i);
                week.escaped += usize::from(verdict == Some(true));
                week.within_24h += usize::from(verdict == Some(false));
                if landing.time <= matured_at {
                    matured.features += 1;
                    matured.escaped += usize::from(verdict == Some(true));
                    matured.within_24h += usize::from(verdict == Some(false));
                }
            }
            Kind::Other => {}
        }
    }
    let mut reworked: Vec<Reworked> = touches
        .iter()
        .map(|(f, ts)| {
            let feature = &found[*f].0;
            let mut fixes: Vec<Touch> = ts
                .iter()
                .map(|(l, lines, revert)| {
                    let fix = &found[*l].0;
                    Touch {
                        sha: fix.sha.clone(),
                        subject: fix.subject.clone(),
                        lag_hours: (fix.time - feature.time) / 3600,
                        lines: *lines,
                        revert: *revert,
                    }
                })
                .collect();
            fixes.sort_by_key(|t| t.lag_hours);
            Reworked {
                sha: feature.sha.clone(),
                subject: feature.subject.clone(),
                landed_at: feature.time,
                escaped: escaped_of(*f) == Some(true),
                fixes,
            }
        })
        .collect();
    reworked.sort_by(|a, b| {
        b.fixes
            .len()
            .cmp(&a.fixes.len())
            .then(b.landed_at.cmp(&a.landed_at))
    });
    let count = |kind| found.iter().filter(|(l, _)| l.kind == kind).count();
    Ok(Velocity {
        repo: repo.display().to_string(),
        branch: branch
            .strip_prefix("refs/heads/")
            .or_else(|| branch.strip_prefix("refs/remotes/"))
            .unwrap_or(branch)
            .to_owned(),
        days,
        since: local_date(since).format("%Y-%m-%d").to_string(),
        landings: found.len(),
        features: count(Kind::Feature),
        fixes: count(Kind::Fix),
        reverts: found.iter().filter(|(l, _)| l.revert).count(),
        matured,
        weeks: weeks.into_values().collect(),
        reworked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600;

    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        now: i64,
    }

    fn git(dir: &Path, at: i64, args: &[&str]) -> String {
        let date = format!("@{at} +0000");
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn lines(prefix: &str, n: usize) -> String {
        (1..=n).map(|i| format!("{prefix} line {i}\n")).collect()
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("app");
            std::fs::create_dir_all(&repo).unwrap();
            let now = crate::telemetry::now_ms() / 1000;
            let fixture = Fixture {
                _tmp: tmp,
                repo,
                now,
            };
            git(&fixture.repo, now, &["init", "-q", "-b", "main"]);
            fixture.commit("README", "hi\n", "chore: init", now - 60 * DAY);
            fixture
        }

        fn commit(&self, path: &str, content: &str, message: &str, at: i64) -> String {
            let file = self.repo.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
            git(&self.repo, at, &["add", "-A"]);
            git(&self.repo, at, &["commit", "-q", "-m", message]);
            git(&self.repo, at, &["rev-parse", "HEAD"])
        }

        fn run(&self, days: u32) -> Velocity {
            velocity(&self.repo, "refs/heads/main", days, self.now).unwrap()
        }
    }

    fn edit(content: &str, n: usize) -> String {
        content
            .lines()
            .enumerate()
            .map(|(i, l)| {
                if i < n {
                    format!("{l} changed\n")
                } else {
                    format!("{l}\n")
                }
            })
            .collect()
    }

    fn feat_then_fix(touched: usize, lag: i64, path: &str) -> (Fixture, String, String) {
        let f = Fixture::new();
        let at = f.now - 20 * DAY;
        let body = lines("a", 10);
        let feat = f.commit(path, &body, "feat(app): add a", at);
        let fix = f.commit(path, &edit(&body, touched), "fix(app): mend a", at + lag);
        (f, feat, fix)
    }

    #[test]
    fn a_fix_after_a_day_marks_the_feature_escaped() {
        let (f, feat, fix) = feat_then_fix(3, 25 * HOUR, "src/a.rs");
        let v = f.run(30);
        assert_eq!((v.landings, v.features, v.fixes), (2, 1, 1));
        assert_eq!(v.reworked.len(), 1);
        let r = &v.reworked[0];
        assert_eq!((r.sha.as_str(), r.escaped), (feat.as_str(), true));
        assert_eq!(r.fixes[0].sha, fix);
        assert_eq!((r.fixes[0].lag_hours, r.fixes[0].lines), (25, 3));
        assert_eq!(
            (v.matured.features, v.matured.escaped, v.matured.within_24h),
            (1, 1, 0)
        );
    }

    #[test]
    fn a_fix_within_a_day_only_counts_within_24h() {
        let (f, _, _) = feat_then_fix(3, 2 * HOUR, "src/a.rs");
        let v = f.run(30);
        assert_eq!(v.reworked.len(), 1);
        assert!(!v.reworked[0].escaped);
        assert_eq!((v.matured.escaped, v.matured.within_24h), (0, 1));
        let week: usize = v.weeks.iter().map(|w| w.within_24h).sum();
        assert_eq!(week, 1);
    }

    #[test]
    fn a_two_line_touch_is_not_rework() {
        let (f, _, _) = feat_then_fix(2, 25 * HOUR, "src/a.rs");
        let v = f.run(30);
        assert!(v.reworked.is_empty());
        assert_eq!((v.matured.features, v.matured.escaped), (1, 0));
    }

    #[test]
    fn a_docs_only_touch_is_not_rework() {
        let (f, _, _) = feat_then_fix(5, 25 * HOUR, "docs/a.md");
        assert!(f.run(30).reworked.is_empty());
    }

    #[test]
    fn a_fix_past_fourteen_days_is_not_rework() {
        let f = Fixture::new();
        let body = lines("a", 10);
        f.commit("src/a.rs", &body, "feat: add a", f.now - 25 * DAY);
        f.commit("src/a.rs", &edit(&body, 5), "fix: mend a", f.now - 10 * DAY);
        let v = f.run(30);
        assert_eq!((v.features, v.fixes), (1, 1));
        assert!(v.reworked.is_empty());
    }

    #[test]
    fn a_merge_lands_its_side_and_owns_its_lines() {
        let f = Fixture::new();
        let at = f.now - 20 * DAY;
        git(&f.repo, at, &["checkout", "-q", "-b", "side"]);
        let body = lines("m", 10);
        f.commit("src/m.rs", &body, "feat(m): add m", at);
        f.commit("src/n.rs", "n\n", "chore: tidy", at + 60);
        git(&f.repo, at, &["checkout", "-q", "main"]);
        f.commit("README", "hello\n", "docs: readme", at + 120);
        git(
            &f.repo,
            at + 180,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "Merge branch 'side'",
                "side",
            ],
        );
        let merge = git(&f.repo, at, &["rev-parse", "HEAD"]);
        let fix = f.commit("src/m.rs", &edit(&body, 4), "fix: mend m", at + 30 * HOUR);
        let v = f.run(30);
        assert_eq!((v.landings, v.features, v.fixes), (3, 1, 1));
        assert_eq!(v.reworked.len(), 1);
        assert_eq!(v.reworked[0].sha, merge);
        assert_eq!(v.reworked[0].subject, "feat(m): add m");
        assert_eq!(v.reworked[0].fixes[0].sha, fix);
        assert_eq!(v.reworked[0].fixes[0].lines, 4);
        assert!(v.reworked[0].escaped);
    }

    #[test]
    fn a_revert_links_the_commit_it_names() {
        let f = Fixture::new();
        let at = f.now - 20 * DAY;
        let feat = f.commit("src/r.rs", "one\ntwo\n", "feat: add r", at);
        std::fs::remove_file(f.repo.join("src/r.rs")).unwrap();
        git(&f.repo, at + 3 * DAY, &["add", "-A"]);
        let message = format!("Revert \"feat: add r\"\n\nThis reverts commit {feat}.");
        git(&f.repo, at + 3 * DAY, &["commit", "-q", "-m", &message]);
        let v = f.run(30);
        assert_eq!((v.fixes, v.reverts), (1, 1));
        assert_eq!(v.reworked.len(), 1);
        let touch = &v.reworked[0].fixes[0];
        assert!(touch.revert);
        assert_eq!(touch.lines, 2);
        assert!(v.reworked[0].escaped);
    }

    #[test]
    fn a_fix_that_renames_blames_the_old_path() {
        let f = Fixture::new();
        let at = f.now - 20 * DAY;
        let body = lines("r", 20);
        let feat = f.commit("src/old.rs", &body, "feat: add old", at);
        std::fs::remove_file(f.repo.join("src/old.rs")).unwrap();
        let fix = f.commit(
            "src/new.rs",
            &edit(&body, 3),
            "fix: rename and mend",
            at + 2 * DAY,
        );
        let v = f.run(30);
        assert_eq!(v.reworked.len(), 1);
        assert_eq!(v.reworked[0].sha, feat);
        assert_eq!(v.reworked[0].fixes[0].sha, fix);
        assert_eq!(v.reworked[0].fixes[0].lines, 3);
    }

    #[test]
    fn no_conventional_landings_count_nothing() {
        let f = Fixture::new();
        f.commit("a.rs", "a\n", "add a", f.now - 2 * DAY);
        let v = f.run(7);
        assert_eq!((v.landings, v.features, v.fixes), (1, 0, 0));
        assert!(v.weeks.iter().all(|w| w.maturing));
    }

    #[test]
    fn conventional_types_parse() {
        assert_eq!(conventional("feat(hub)!: x"), Some("feat"));
        assert_eq!(conventional("fix: x"), Some("fix"));
        assert_eq!(conventional("Revert \"feat: x\""), Some("revert"));
        assert_eq!(conventional("revert(a): x"), Some("revert"));
        assert_eq!(conventional("chore: x"), None);
        assert_eq!(conventional("feature: x"), None);
        assert_eq!(conventional("fix(a)b: x"), None);
    }
}
