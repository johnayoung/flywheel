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

#[derive(Debug, Clone, Default)]
struct Side {
    shas: Vec<String>,
    feat: Option<String>,
    fix: Option<String>,
    fixes: Vec<String>,
    revert: bool,
    reverts: Vec<String>,
}

#[derive(Debug)]
struct Landing {
    sha: String,
    parent: Option<String>,
    time: i64,
    subject: String,
    fix_subject: String,
    feature: bool,
    fix: bool,
    merge: bool,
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
    pub partial: bool,
    pub spend_usd: Option<f64>,
    pub verify_usd: Option<f64>,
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
    pub tip: String,
    pub days: u32,
    pub since: String,
    pub landings: usize,
    pub features: usize,
    pub fixes: usize,
    pub reverts: usize,
    pub matured: Matured,
    pub weeks: Vec<Week>,
    pub reworked: Vec<Reworked>,
    pub rules: Rules,
    pub spend: Option<crate::velocity_perf::SpendShare>,
    pub scorecard: Option<crate::velocity_perf::Scorecard>,
    #[serde(skip)]
    pub landed: Vec<i64>,
    #[serde(skip)]
    pub escapes: Vec<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Rules {
    pub before: usize,
    pub now: usize,
    pub steps: Vec<RuleStep>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleStep {
    pub date: String,
    pub total: usize,
    pub added: usize,
    pub retired: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleMark {
    pub at: i64,
    pub session: String,
    pub key: String,
    pub enforced: bool,
}

fn rule_key(body: &serde_json::Value, session: &str) -> String {
    let field = |name: &str| {
        body.get(name)
            .and_then(serde_json::Value::as_str)
            .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|v| !v.is_empty())
    };
    match (field("topic"), field("text")) {
        (Some(topic), _) => format!("topic:{}", topic.to_lowercase()),
        (None, Some(text)) => format!("text:{text}"),
        (None, None) => format!(
            "ruling:{session}/{}",
            body.get("ruling")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
        ),
    }
}

pub fn rule_mark(kind: &str, session: &str, ts_ms: i64, body: &serde_json::Value) -> RuleMark {
    let enforced = kind != crate::rulings::RETIRED_EVENT
        && body
            .get("enforced_by")
            .and_then(|e| e.get("kind"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind != crate::rulings::EnforcementKind::Judgment.as_str());
    RuleMark {
        at: ts_ms.div_euclid(1000),
        session: session.to_owned(),
        key: rule_key(body, session),
        enforced,
    }
}

fn lineage_root<'a>(parent: &HashMap<&'a str, &'a str>, session: &'a str) -> &'a str {
    let mut at = session;
    let mut hops = 0;
    while let Some(up) = parent.get(at) {
        if *up == at || hops > parent.len() {
            break;
        }
        at = up;
        hops += 1;
    }
    at
}

pub fn enforced_rules(
    marks: &[RuleMark],
    lineage: &[(String, String)],
    since: NaiveDate,
    now: i64,
) -> Rules {
    let mut parent: HashMap<&str, &str> = HashMap::new();
    for (from, to) in lineage {
        let (a, b) = (
            lineage_root(&parent, from.as_str()),
            lineage_root(&parent, to.as_str()),
        );
        if a != b {
            parent.insert(b, a);
        }
    }
    let mut ordered: Vec<&RuleMark> = marks.iter().filter(|m| m.at <= now).collect();
    ordered.sort_by_key(|m| m.at);
    let mut state: HashMap<String, bool> = HashMap::new();
    let mut by_day: BTreeMap<NaiveDate, (usize, usize)> = BTreeMap::new();
    let mut before = 0usize;
    for mark in ordered {
        let key = if mark.key.starts_with("ruling:") {
            mark.key.clone()
        } else {
            format!("{}\u{1f}{}", lineage_root(&parent, &mark.session), mark.key)
        };
        let was = state.insert(key, mark.enforced).unwrap_or(false);
        if was == mark.enforced {
            continue;
        }
        let day = local_date(mark.at);
        if day < since {
            before = if mark.enforced {
                before + 1
            } else {
                before.saturating_sub(1)
            };
        } else {
            let (added, retired) = by_day.entry(day).or_default();
            if mark.enforced {
                *added += 1;
            } else {
                *retired += 1;
            }
        }
    }
    let mut total = before;
    let steps = by_day
        .into_iter()
        .map(|(day, (added, retired))| {
            total = (total + added).saturating_sub(retired);
            RuleStep {
                date: day.format("%Y-%m-%d").to_string(),
                total,
                added,
                retired,
            }
        })
        .collect();
    Rules {
        before,
        now: total,
        steps,
    }
}

type RuleMarks = (Vec<RuleMark>, Vec<(String, String)>);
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
        let branch = read_branch(&repo)
            .map_err(invalid)?
            .ok_or_else(|| invalid(format!("{} has no default branch", repo.display())))?;
        let now = crate::telemetry::now_ms() / 1000;
        let mut found =
            velocity(&repo, &branch, days.unwrap_or(DEFAULT_DAYS), now).map_err(invalid)?;
        let since = NaiveDate::parse_from_str(&found.since, "%Y-%m-%d")
            .map_err(|e| invalid(e.to_string()))?;
        let (marks, lineage) = self.rule_marks(&workspace.id)?;
        found.rules = enforced_rules(&marks, &lineage, since, now);
        self.add_perf(&workspace.id, workspace.folders.len(), &mut found, now)?;
        Ok(found)
    }

    fn rule_marks(&self, workspace: &str) -> Result<RuleMarks, HubError> {
        let events = self.telemetry().ruling_events()?;
        let store = self.store();
        let mut marks = Vec::new();
        let mut lineage = Vec::new();
        for event in &events {
            if event.kind == crate::rulings::INHERITED_EVENT {
                if let Some(from) = event.body.get("from").and_then(serde_json::Value::as_str) {
                    lineage.push((from.to_owned(), event.session.clone()));
                }
                continue;
            }
            let here = match event
                .body
                .get("workspace")
                .and_then(serde_json::Value::as_str)
            {
                Some(id) => id == workspace,
                None => store
                    .session(&event.session)
                    .is_ok_and(|r| r.workspace_id == workspace),
            };
            if here {
                marks.push(rule_mark(
                    &event.kind,
                    &event.session,
                    event.ts,
                    &event.body,
                ));
            }
        }
        Ok((marks, lineage))
    }
}

pub fn read_branch(repo: &Path) -> Result<Option<String>, String> {
    let Some(branch) = crate::sweep::default_branch(repo)? else {
        return Ok(None);
    };
    let Some(name) = branch.strip_prefix("refs/heads/") else {
        return Ok(Some(branch));
    };
    let remote = format!("refs/remotes/origin/{name}");
    if git_answer(repo, &["show-ref", "--verify", "-q", &remote])?.0
        && git_answer(repo, &["merge-base", "--is-ancestor", &branch, &remote])?.0
    {
        return Ok(Some(remote));
    }
    Ok(Some(branch))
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
                Some("feat") => {
                    found.feat.get_or_insert_with(|| subject.to_owned());
                }
                Some(kind @ ("fix" | "revert")) => {
                    found.revert |= kind == "revert";
                    found.fix.get_or_insert_with(|| subject.to_owned());
                    found.fixes.push(sha.to_owned());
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

fn fix_diffs(landing: &Landing, side: &Side) -> Vec<(String, String)> {
    if !landing.fix {
        return Vec::new();
    }
    if landing.feature && landing.merge {
        return side
            .fixes
            .iter()
            .map(|sha| (sha.clone(), format!("{sha}^1")))
            .collect();
    }
    landing
        .parent
        .iter()
        .map(|parent| (landing.sha.clone(), parent.clone()))
        .collect()
}

fn prefetch(repo: &Path, found: &[(Landing, Arc<Side>)]) {
    let fixes: Vec<(String, String)> = found
        .iter()
        .flat_map(|(l, side)| fix_diffs(l, side))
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
        let merge = parents.len() > 1;
        let merged = if merge {
            side(repo, sha)?
        } else {
            let kind = conventional(subject);
            Arc::new(Side {
                shas: vec![sha.to_owned()],
                feat: (kind == Some("feat")).then(|| subject.to_owned()),
                fix: matches!(kind, Some("fix" | "revert")).then(|| subject.to_owned()),
                fixes: Vec::new(),
                revert: kind == Some("revert"),
                reverts: revert_targets(body),
            })
        };
        let shown = merged.feat.as_deref().or(merged.fix.as_deref());
        found.push((
            Landing {
                sha: sha.to_owned(),
                parent: parents.first().map(|p| (*p).to_owned()),
                time,
                subject: shown.unwrap_or(subject).to_owned(),
                fix_subject: merged.fix.as_deref().unwrap_or(subject).to_owned(),
                feature: merged.feat.is_some(),
                fix: merged.fix.is_some(),
                merge,
                revert: merged.revert,
                reverts: merged.reverts.clone(),
            },
            merged,
        ));
    }
    found.reverse();
    Ok(found)
}

pub(crate) fn local_date(t: i64) -> NaiveDate {
    Local
        .timestamp_opt(t, 0)
        .earliest()
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

pub(crate) fn monday(date: NaiveDate) -> NaiveDate {
    date - chrono::Days::new(u64::from(date.weekday().num_days_from_monday()))
}

pub(crate) fn local_midnight(date: NaiveDate) -> i64 {
    Local
        .from_local_datetime(&date.and_time(chrono::NaiveTime::MIN))
        .earliest()
        .map_or_else(
            || date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp(),
            |d| d.timestamp(),
        )
}

pub fn velocity(repo: &Path, branch: &str, days: u32, now: i64) -> Result<Velocity, String> {
    let days = days.clamp(1, MAX_DAYS);
    let since_date = local_date(now) - chrono::Days::new(u64::from(days));
    let since = local_midnight(since_date);
    let tip = log(
        repo,
        &["rev-parse", "--short", &format!("{branch}^{{commit}}")],
    )?
    .trim()
    .to_owned();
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
    for (l, (fix, side)) in found.iter().enumerate() {
        if !fix.fix {
            continue;
        }
        let in_window = |f: usize| {
            let feature = &found[f].0;
            let lag = fix.time - feature.time;
            f != l && feature.feature && lag > 0 && lag <= REWORK_WINDOW
        };
        let mut lines: HashMap<usize, u32> = HashMap::new();
        for (sha, parent) in fix_diffs(fix, side) {
            for (sha, n) in blamed(repo, &sha, &parent)?.iter() {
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
    let first = monday(since_date);
    let mut start = first;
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
                partial: start == last || (start == first && first < since_date),
                spend_usd: None,
                verify_usd: None,
            },
        );
        start = start + chrono::Days::new(7);
    }
    for (i, (landing, _)) in found.iter().enumerate() {
        let Some(week) = weeks.get_mut(&monday(local_date(landing.time))) else {
            continue;
        };
        week.landings += 1;
        week.fixes += usize::from(landing.fix);
        if landing.feature {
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
    }
    if weeks
        .first_key_value()
        .is_some_and(|(_, w)| w.partial && w.landings == 0 && first < since_date && first != last)
    {
        weeks.pop_first();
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
                        subject: fix.fix_subject.clone(),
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
    let mut escapes: Vec<usize> = touches
        .iter()
        .flat_map(|(f, ts)| {
            ts.iter()
                .filter(|(l, _, _)| found[*l].0.time - found[*f].0.time > ESCAPE_AFTER)
                .map(|(l, _, _)| *l)
        })
        .collect();
    escapes.sort_unstable();
    escapes.dedup();
    reworked.sort_by(|a, b| {
        b.fixes
            .len()
            .cmp(&a.fixes.len())
            .then(b.landed_at.cmp(&a.landed_at))
    });

    Ok(Velocity {
        repo: repo.display().to_string(),
        branch: branch
            .strip_prefix("refs/heads/")
            .or_else(|| branch.strip_prefix("refs/remotes/"))
            .unwrap_or(branch)
            .to_owned(),
        tip,
        days,
        since: since_date.format("%Y-%m-%d").to_string(),
        landings: found.len(),
        features: found.iter().filter(|(l, _)| l.feature).count(),
        fixes: found.iter().filter(|(l, _)| l.fix).count(),
        reverts: found.iter().filter(|(l, _)| l.revert).count(),
        matured,
        weeks: weeks.into_values().collect(),
        reworked,
        rules: Rules::default(),
        spend: None,
        scorecard: None,
        landed: found.iter().map(|(l, _)| l.time).collect(),
        escapes: escapes.into_iter().map(|l| found[l].0.time).collect(),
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
    fn a_mixed_merge_is_a_feature_and_its_fixes_rework_earlier_features() {
        let f = Fixture::new();
        let at = f.now - 20 * DAY;
        let a = lines("a", 10);
        let feat_a = f.commit("src/a.rs", &a, "feat: add a", at);
        let feat_c = f.commit("src/c.rs", "c1\nc2\n", "feat: add c", at + HOUR);
        let side_at = at + 2 * DAY;
        git(&f.repo, side_at, &["checkout", "-q", "-b", "side"]);
        let fixed = edit(&a, 3);
        f.commit("src/a.rs", &fixed, "fix: mend a", side_at);
        let widened: String = fixed
            .lines()
            .enumerate()
            .map(|(i, l)| {
                if (4..9).contains(&i) {
                    format!("{l} widened\n")
                } else {
                    format!("{l}\n")
                }
            })
            .collect();
        f.commit("src/a.rs", &widened, "feat: widen a", side_at + 60);
        std::fs::remove_file(f.repo.join("src/c.rs")).unwrap();
        git(&f.repo, side_at + 120, &["add", "-A"]);
        let message = format!("Revert \"feat: add c\"\n\nThis reverts commit {feat_c}.");
        git(&f.repo, side_at + 120, &["commit", "-q", "-m", &message]);
        git(&f.repo, side_at, &["checkout", "-q", "main"]);
        git(
            &f.repo,
            side_at + 180,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "Merge branch 'side'",
                "side",
            ],
        );
        let merge = git(&f.repo, side_at, &["rev-parse", "HEAD"]);
        let v = f.run(30);
        assert_eq!((v.landings, v.features, v.fixes, v.reverts), (3, 3, 1, 1));
        let of = |sha: &str| v.reworked.iter().find(|r| r.sha == sha).unwrap();
        let ra = of(&feat_a);
        assert_eq!(ra.fixes.len(), 1);
        assert_eq!(ra.fixes[0].sha, merge);
        assert_eq!(ra.fixes[0].subject, "fix: mend a");
        assert_eq!(ra.fixes[0].lines, 3);
        assert_eq!(ra.fixes[0].lag_hours, 48);
        assert!(ra.escaped);
        let rc = of(&feat_c);
        assert!(rc.fixes[0].revert);
        assert_eq!(rc.fixes[0].lines, 2);
        assert_eq!(v.reworked.len(), 2);
    }

    #[test]
    fn a_stale_local_branch_reads_origin() {
        let f = Fixture::new();
        f.commit("a.rs", "a\n", "feat: a", f.now - 3 * DAY);
        f.commit("b.rs", "b\n", "feat: b", f.now - 2 * DAY);
        git(
            &f.repo,
            f.now,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(&f.repo, f.now, &["reset", "-q", "--hard", "HEAD~1"]);
        let branch = read_branch(&f.repo).unwrap().unwrap();
        assert_eq!(branch, "refs/remotes/origin/main");
        let v = velocity(&f.repo, &branch, 30, f.now).unwrap();
        assert_eq!((v.branch.as_str(), v.features), ("origin/main", 2));
        let tip = git(&f.repo, f.now, &["rev-parse", "--short", "origin/main"]);
        assert_eq!(v.tip, tip);
        f.commit("c.rs", "c\n", "feat: c", f.now - DAY);
        assert_eq!(read_branch(&f.repo).unwrap().unwrap(), "refs/heads/main");
    }

    #[test]
    fn the_window_starts_at_local_midnight_and_marks_partial_weeks() {
        let f = Fixture::new();
        let today = local_date(f.now);
        let days = if monday(today - chrono::Days::new(30)) == today - chrono::Days::new(30) {
            31
        } else {
            30
        };
        let since_date = today - chrono::Days::new(u64::from(days));
        let first = monday(since_date);
        let quiet = velocity(&f.repo, "refs/heads/main", days, f.now).unwrap();
        assert_eq!(quiet.since, since_date.format("%Y-%m-%d").to_string());
        assert!(quiet.weeks.first().unwrap().start > first.format("%Y-%m-%d").to_string());
        assert!(quiet.weeks.last().unwrap().partial);
        let n = quiet.weeks.len();
        assert!(quiet.weeks[..n - 1].iter().all(|w| !w.partial));
        f.commit("a.rs", "a\n", "feat: a", local_midnight(since_date) + 60);
        let busy = velocity(&f.repo, "refs/heads/main", days, f.now).unwrap();
        assert_eq!(busy.features, 1);
        assert_eq!(busy.weeks[0].start, first.format("%Y-%m-%d").to_string());
        assert!(busy.weeks[0].partial);
        assert_eq!(busy.weeks[0].landings, 1);
    }

    fn mark(session: &str, at: i64, body: serde_json::Value) -> RuleMark {
        rule_mark(crate::rulings::RECORDED_EVENT, session, at * 1000, &body)
    }

    fn retire(session: &str, at: i64, body: serde_json::Value) -> RuleMark {
        rule_mark(crate::rulings::RETIRED_EVENT, session, at * 1000, &body)
    }

    fn handed(from: &str, to: &str) -> Vec<(String, String)> {
        vec![(from.to_owned(), to.to_owned())]
    }

    fn steps(rules: &Rules) -> Vec<(String, usize, usize, usize)> {
        rules
            .steps
            .iter()
            .map(|s| (s.date.clone(), s.added, s.retired, s.total))
            .collect()
    }

    fn day(now: i64, back: i64) -> String {
        local_date(now - back).format("%Y-%m-%d").to_string()
    }

    #[test]
    fn enforced_rules_step_up_once_per_rule_and_skip_judgment() {
        let now = crate::telemetry::now_ms() / 1000;
        let today = local_date(now);
        let since = today - chrono::Days::new(10);
        let hook = serde_json::json!({"kind": "hook", "pointer": "scripts/guard.sh"});
        let marks = vec![
            mark(
                "lead",
                now - 20 * DAY,
                serde_json::json!({"ruling": "r1", "text": "No AI trailers.", "enforced_by": hook}),
            ),
            mark(
                "lead",
                now - 5 * DAY,
                serde_json::json!({"ruling": "r2", "text": "Recommend and proceed.", "enforced_by": {"kind": "judgment"}}),
            ),
            mark(
                "lead",
                now - 5 * DAY,
                serde_json::json!({"ruling": "r3", "text": "Never  pipe check.sh."}),
            ),
            mark(
                "lead",
                now - 3 * DAY,
                serde_json::json!({"ruling": "r3", "text": "Never pipe check.sh.", "enforced_by": {"kind": "lint", "pointer": "scripts/guard.sh"}}),
            ),
            mark(
                "successor",
                now - 2 * DAY,
                serde_json::json!({"ruling": "r1", "text": "No AI trailers.", "enforced_by": {"kind": "test", "pointer": "tests/it/main.rs"}}),
            ),
            mark(
                "successor",
                now - 2 * DAY,
                serde_json::json!({"ruling": "r2", "text": "Never pipe check.sh.", "enforced_by": hook}),
            ),
            mark(
                "other",
                now - DAY,
                serde_json::json!({"ruling": "r1", "topic": "Schema", "text": "keep v1", "enforced_by": hook}),
            ),
            mark(
                "other",
                now - HOUR,
                serde_json::json!({"ruling": "r2", "topic": "schema", "text": "move to v2", "enforced_by": hook}),
            ),
        ];
        let rules = enforced_rules(&marks, &handed("lead", "successor"), since, now);
        assert_eq!((rules.before, rules.now), (1, 3), "{rules:?}");
        assert_eq!(
            steps(&rules),
            [(day(now, 3 * DAY), 1, 0, 2), (day(now, DAY), 1, 0, 3)]
        );
    }

    #[test]
    fn a_retired_ruling_steps_the_staircase_down() {
        let now = crate::telemetry::now_ms() / 1000;
        let since = local_date(now) - chrono::Days::new(10);
        let hook = serde_json::json!({"kind": "hook", "pointer": "scripts/guard.sh"});
        let marks = vec![
            mark(
                "lead",
                now - 20 * DAY,
                serde_json::json!({"ruling": "r1", "text": "No AI trailers.", "enforced_by": hook}),
            ),
            mark(
                "lead",
                now - 4 * DAY,
                serde_json::json!({"ruling": "r2", "topic": "build", "text": "cargo check only", "enforced_by": hook}),
            ),
            retire(
                "lead",
                now - 2 * DAY,
                serde_json::json!({"ruling": "r1", "text": "No AI trailers."}),
            ),
            mark(
                "lead",
                now - DAY,
                serde_json::json!({"ruling": "r3", "topic": "build", "text": "cargo build is fine"}),
            ),
        ];
        let rules = enforced_rules(&marks, &[], since, now);
        assert_eq!((rules.before, rules.now), (1, 0), "{rules:?}");
        assert_eq!(
            steps(&rules),
            [
                (day(now, 4 * DAY), 1, 0, 2),
                (day(now, 2 * DAY), 0, 1, 1),
                (day(now, DAY), 0, 1, 0)
            ]
        );
    }

    #[test]
    fn one_topic_in_two_lineages_is_two_rules_and_an_inherited_copy_is_one() {
        let now = crate::telemetry::now_ms() / 1000;
        let since = local_date(now) - chrono::Days::new(10);
        let hook = serde_json::json!({"kind": "hook", "pointer": "scripts/guard.sh"});
        let marks = vec![
            mark(
                "lead",
                now - 5 * DAY,
                serde_json::json!({"ruling": "r1", "topic": "build", "text": "cargo check only", "enforced_by": hook}),
            ),
            mark(
                "other",
                now - 4 * DAY,
                serde_json::json!({"ruling": "r1", "topic": "build", "text": "use the shared cache", "enforced_by": hook}),
            ),
            mark(
                "successor",
                now - 3 * DAY,
                serde_json::json!({"ruling": "r1", "topic": "Build", "text": "cargo check only", "enforced_by": {"kind": "lint", "pointer": "scripts/guard.sh"}}),
            ),
        ];
        let rules = enforced_rules(&marks, &handed("lead", "successor"), since, now);
        assert_eq!((rules.before, rules.now), (0, 2), "{rules:?}");
        assert_eq!(
            steps(&rules),
            [(day(now, 5 * DAY), 1, 0, 1), (day(now, 4 * DAY), 1, 0, 2)]
        );
        let unrelated = enforced_rules(&marks, &[], since, now);
        assert_eq!(unrelated.now, 3, "{unrelated:?}");
    }

    #[test]
    fn a_ruling_linked_to_judgment_only_is_not_an_enforced_rule() {
        let now = crate::telemetry::now_ms() / 1000;
        let marks = vec![mark(
            "lead",
            now - HOUR,
            serde_json::json!({"ruling": "r1", "text": "a", "enforced_by": {"kind": "judgment"}}),
        )];
        let rules = enforced_rules(&marks, &[], local_date(now), now);
        assert_eq!((rules.before, rules.now, rules.steps.len()), (0, 0, 0));
    }

    #[test]
    fn a_link_without_text_or_topic_is_keyed_by_its_session_and_id() {
        let body = serde_json::json!({"ruling": "r4", "enforced_by": {"kind": "structure", "pointer": "src"}});
        let found = rule_mark(crate::rulings::LINKED_EVENT, "lead", 5_000, &body);
        assert_eq!(
            found,
            RuleMark {
                at: 5,
                session: "lead".into(),
                key: "ruling:lead/r4".into(),
                enforced: true
            }
        );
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
