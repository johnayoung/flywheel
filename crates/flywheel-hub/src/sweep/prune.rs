use super::{Candidate, Kept, Kind, Reason, Why, disk, procs};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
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

struct Session {
    crate_dir: PathBuf,
    part: Part,
}

pub fn stale(incremental: &Path, cutoff: SystemTime) -> Result<Vec<Part>, String> {
    let far = SystemTime::now() + Duration::from_secs(86_400 * 365);
    let mut groups: BTreeMap<String, Vec<Session>> = BTreeMap::new();
    let mut per_crate: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for crate_dir in subdirs(incremental) {
        let name = crate_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let group = name.rsplit_once('-').map_or(name.as_str(), |(n, _)| n);
        for session in subdirs(&crate_dir) {
            if !is_session(&session) {
                continue;
            }
            let measured = disk::measure(&session, far)?;
            *per_crate.entry(crate_dir.clone()).or_default() += 1;
            groups.entry(group.to_owned()).or_default().push(Session {
                crate_dir: crate_dir.clone(),
                part: Part {
                    path: session,
                    bytes: measured.bytes,
                    newest: measured.newest,
                },
            });
        }
    }
    let mut pruned: BTreeMap<PathBuf, Vec<Part>> = BTreeMap::new();
    for sessions in groups.into_values() {
        let Some(newest) = sessions.iter().map(|s| s.part.newest).max() else {
            continue;
        };
        let mut spared_newest = false;
        for s in sessions {
            if s.part.newest > cutoff || (s.part.newest == newest && !spared_newest) {
                spared_newest |= s.part.newest == newest;
                continue;
            }
            pruned.entry(s.crate_dir).or_default().push(s.part);
        }
    }
    let mut parts = Vec::new();
    for (crate_dir, sessions) in pruned {
        if per_crate.get(&crate_dir) == Some(&sessions.len()) {
            parts.push(Part {
                path: crate_dir,
                bytes: sessions.iter().map(|p| p.bytes).sum(),
                newest: sessions
                    .iter()
                    .map(|p| p.newest)
                    .max()
                    .unwrap_or(SystemTime::UNIX_EPOCH),
            });
        } else {
            parts.extend(sessions);
        }
    }
    Ok(parts)
}

pub struct Build {
    pub owner: PathBuf,
    pub target: PathBuf,
}

pub fn survey(
    builds: &[Build],
    scan: &procs::Scan,
    now: DateTime<Utc>,
    cutoff: SystemTime,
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
            let parts = match stale(&incremental, cutoff) {
                Ok(parts) if parts.is_empty() => continue,
                Ok(parts) => parts,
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
                why: Why::Superseded,
                kind: Kind::StaleIncremental,
                delete: false,
                dev,
                parts: parts.into_iter().map(|p| (p.path, p.bytes)).collect(),
            });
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

fn idle_since(part: &Path, cutoff: SystemTime) -> Result<bool, String> {
    let sessions = if is_session(part) {
        vec![part.to_path_buf()]
    } else {
        subdirs(part)
            .into_iter()
            .filter(|s| is_session(s))
            .collect()
    };
    for session in sessions {
        if !disk::measure(&session, cutoff)?.complete {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn remove(c: &Candidate, cutoff: SystemTime) -> (u64, Vec<String>) {
    let mut freed = 0u64;
    let mut errors = Vec::new();
    for (part, bytes) in &c.parts {
        if !part.starts_with(&c.target) || crate::artifacts::real_dir(part).is_err() {
            continue;
        }
        match idle_since(part, cutoff) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                errors.push(e);
                continue;
            }
        }
        match crate::artifacts::remove_tree(part) {
            Ok(()) => freed += bytes,
            Err(e) => errors.push(format!("{}: {e}", part.display())),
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
