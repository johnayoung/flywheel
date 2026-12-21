use super::{Candidate, Kept, Kind, Reason, Why, disk, procs};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const CARGO_PROCESSES: [&str; 5] = ["cargo", "rustc", "rustdoc", "clippy-driver", "build-script"];

fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

const REBUILDABLE: [&str; 4] = ["node_modules", "__pycache__", ".venv", "dist"];

pub fn rebuildable(root: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|at| at.starts_with(root) && *at != root)
        .any(|at| {
            let named = |name: &str| at.file_name().is_some_and(|n| n == name);
            REBUILDABLE.iter().any(|r| named(r))
                || (named("target")
                    && at
                        .parent()
                        .is_some_and(|p| real_file(&p.join("Cargo.toml"))))
                || real_file(&at.join(".rustc_info.json"))
                || super::rebuild::tagged(at)
        })
}

pub fn is_cargo(comm: &str) -> bool {
    CARGO_PROCESSES.iter().any(|name| comm.starts_with(name))
}

pub fn target_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    let own_target = |dir: &Path| dir.parent().is_some_and(|p| p.join("Cargo.toml").exists());
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, u8)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        if !real_dir(&dir) || super::rebuild::tagged(&dir) {
            continue;
        }
        if real_file(&dir.join(".rustc_info.json")) {
            if !own_target(&dir) {
                found.push(dir);
            }
            continue;
        }
        if depth < 2 {
            stack.extend(subdirs(&dir).into_iter().map(|d| (d, depth + 1)));
        }
    }
    found.sort();
    found.dedup();
    found
}

pub fn profiles(target: &Path) -> Vec<PathBuf> {
    subdirs(target)
        .into_iter()
        .filter(|d| real_dir(&d.join(".fingerprint")))
        .collect()
}

pub fn incremental_dirs(target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for child in subdirs(target) {
        let here = child.join("incremental");
        if real_dir(&here) {
            out.push(here);
            continue;
        }
        out.extend(
            subdirs(&child)
                .into_iter()
                .map(|g| g.join("incremental"))
                .filter(|i| real_dir(i)),
        );
    }
    out
}

pub fn cargo_user(
    scan: &procs::Scan,
    target: &Path,
    incremental: &Path,
) -> Option<(Reason, String)> {
    let found = scan
        .user_of(incremental)
        .and_then(|u| u.map_or_else(|| scan.user_where(target, is_cargo), |u| Ok(Some(u))));
    match found {
        Err(why) => Some((Reason::Uncertain, format!("processes: {why}"))),
        Ok(Some(user)) => Some((Reason::Process, user.text())),
        Ok(None) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub path: PathBuf,
    pub bytes: u64,
    pub newest: SystemTime,
}

pub struct Stale {
    pub superseded: Vec<Part>,
    pub idle: Vec<Part>,
}

fn part(path: PathBuf, stop_after: SystemTime) -> Result<(Part, bool), String> {
    let measured = disk::measure(&path, stop_after)?;
    Ok((
        Part {
            path,
            bytes: measured.bytes,
            newest: measured.newest,
        },
        measured.complete,
    ))
}

pub fn stale(incremental: &Path, merged: SystemTime, idle: SystemTime) -> Result<Stale, String> {
    let far = SystemTime::now() + Duration::from_secs(86_400 * 365);
    let mut found = Stale {
        superseded: Vec::new(),
        idle: Vec::new(),
    };
    for unit in subdirs(incremental) {
        let (whole, complete) = part(unit.clone(), idle)?;
        if complete {
            found.idle.push(whole);
            continue;
        }
        let mut sessions = Vec::new();
        for session in subdirs(&unit) {
            if is_session(&session) {
                sessions.push(part(session, far)?.0);
            }
        }
        let Some(newest) = sessions
            .iter()
            .filter(|s| !working(&s.path))
            .map(|s| s.newest)
            .max()
        else {
            continue;
        };
        let mut spared = false;
        for s in sessions {
            if !spared && !working(&s.path) && s.newest == newest {
                spared = true;
                continue;
            }
            if s.newest <= merged {
                found.superseded.push(s);
            }
        }
    }
    Ok(found)
}

pub struct Build {
    pub owner: PathBuf,
    pub target: PathBuf,
}

pub fn survey(
    builds: &[Build],
    scan: &procs::Scan,
    now: DateTime<Utc>,
    cutoffs: (SystemTime, SystemTime),
    candidates: &mut Vec<Candidate>,
    kept: &mut Vec<Kept>,
) {
    let whole: Vec<PathBuf> = candidates.iter().map(|c| c.target.clone()).collect();
    for build in builds {
        if whole.iter().any(|w| build.target.starts_with(w)) {
            continue;
        }
        for incremental in incremental_dirs(&build.target) {
            if whole.iter().any(|w| incremental.starts_with(w)) {
                continue;
            }
            let keep = |reason: Reason, detail: String| Kept {
                path: incremental.clone(),
                reason,
                detail,
            };
            let found = match stale(&incremental, cutoffs.0, cutoffs.1) {
                Ok(found) if found.superseded.is_empty() && found.idle.is_empty() => continue,
                Ok(found) => found,
                Err(e) => {
                    kept.push(keep(Reason::Uncertain, format!("walk: {e}")));
                    continue;
                }
            };
            if let Some((reason, detail)) = held(build, &incremental, scan, now) {
                kept.push(keep(reason, detail));
                continue;
            }
            let dev = match disk::device(&incremental) {
                Ok(dev) => dev,
                Err(e) => {
                    kept.push(keep(Reason::Uncertain, e.to_string()));
                    continue;
                }
            };
            let kinds = [
                (Kind::StaleIncremental, Why::Superseded, found.superseded),
                (Kind::IdleIncremental, Why::Stale, found.idle),
            ];
            for (kind, why, parts) in kinds {
                if parts.is_empty() {
                    continue;
                }
                let newest = parts
                    .iter()
                    .map(|p| p.newest)
                    .max()
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                candidates.push(Candidate {
                    path: build.owner.clone(),
                    repo: build.target.clone(),
                    branch: None,
                    target: incremental.clone(),
                    bytes: parts.iter().map(|p| p.bytes).sum(),
                    newest: DateTime::<Utc>::from(newest),
                    why,
                    kind,
                    delete: false,
                    dev,
                    parts: parts.into_iter().map(|p| (p.path, p.bytes)).collect(),
                });
            }
        }
    }
}

pub fn held(
    build: &Build,
    incremental: &Path,
    scan: &procs::Scan,
    now: DateTime<Utc>,
) -> Option<(Reason, String)> {
    let marker = super::marker(&build.owner, now);
    if marker.keeps() {
        return Some((Reason::KeepMarker, marker.text()));
    }
    if let Err(e) = crate::artifacts::real_dir(incremental) {
        return Some((Reason::Uncertain, e.to_string()));
    }
    cargo_user(scan, &build.target, incremental)
}

fn is_session(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("s-"))
}

fn working(session: &Path) -> bool {
    session
        .file_name()
        .is_some_and(|n| n.to_string_lossy().ends_with("-working"))
}

fn lock_of(session: &Path) -> Option<PathBuf> {
    let name = session.file_name()?.to_str()?;
    let end = name.match_indices('-').nth(2)?.0;
    Some(session.with_file_name(format!("{}.lock", &name[..end])))
}

pub fn remove(c: &Candidate, cutoff: SystemTime) -> (u64, Vec<String>) {
    let mut freed = 0u64;
    let mut errors = Vec::new();
    for (part, bytes) in &c.parts {
        if !part.starts_with(&c.target) || crate::artifacts::real_dir(part).is_err() {
            continue;
        }
        match disk::measure(part, cutoff) {
            Ok(m) if m.complete => {}
            Ok(_) => continue,
            Err(e) => {
                errors.push(e);
                continue;
            }
        }
        if let Err(e) = crate::artifacts::remove_tree(part) {
            errors.push(format!("{}: {e}", part.display()));
            continue;
        }
        freed += bytes;
        let lock = lock_of(part).filter(|l| is_session(part) && real_file(l));
        if let Some(lock) = lock
            && let Err(e) = std::fs::remove_file(&lock)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            errors.push(format!("{}: {e}", lock.display()));
        }
    }
    (freed, errors)
}

pub fn root_survey(
    targets: &[PathBuf],
    scan: &procs::Scan,
    now: DateTime<Utc>,
    cutoff: SystemTime,
    idle: Duration,
    candidates: &mut Vec<Candidate>,
    kept: &mut Vec<Kept>,
) {
    for target in targets {
        let keep = |path: &Path, reason: Reason, detail: String| Kept {
            path: path.to_path_buf(),
            reason,
            detail,
        };
        if let Some((reason, detail)) = root_held(target, scan, now) {
            kept.push(keep(target, reason, detail));
            continue;
        }
        for profile in profiles(target) {
            let measured = match disk::measure(&profile, cutoff) {
                Ok(m) => m,
                Err(e) => {
                    kept.push(keep(&profile, Reason::Uncertain, format!("walk: {e}")));
                    continue;
                }
            };
            if !measured.complete {
                kept.push(keep(
                    &profile,
                    Reason::Fresh,
                    format!(
                        "changed {} ago; {} needs {} idle",
                        super::ago(measured.newest, SystemTime::now()),
                        Kind::TargetProfile.as_str(),
                        crate::share::format_ttl(idle)
                    ),
                ));
                continue;
            }
            let dev = match disk::device(&profile) {
                Ok(dev) => dev,
                Err(e) => {
                    kept.push(keep(&profile, Reason::Uncertain, e.to_string()));
                    continue;
                }
            };
            candidates.push(Candidate {
                path: target.clone(),
                repo: target.clone(),
                branch: None,
                target: profile,
                bytes: measured.bytes,
                newest: DateTime::<Utc>::from(measured.newest),
                why: Why::Cache,
                kind: Kind::TargetProfile,
                delete: false,
                dev,
                parts: Vec::new(),
            });
        }
    }
}

pub fn root_held(
    target: &Path,
    scan: &procs::Scan,
    now: DateTime<Utc>,
) -> Option<(Reason, String)> {
    let marker = super::marker(target, now);
    if marker.keeps() {
        return Some((Reason::KeepMarker, marker.text()));
    }
    super::held_subtree(target, scan)
}
