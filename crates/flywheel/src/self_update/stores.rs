use crate::db_verbs::{Versions, sqlite_versions};
use flywheel_orchestrator::home::{Home, list_projects};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const BACKUPS_KEPT: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Sqlite(PathBuf),
    Postgres(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub project_id: String,
    pub backend: Backend,
    pub from: Versions,
    pub to: (u32, u32),
}

impl Planned {
    pub fn store_name(&self) -> &'static str {
        match self.backend {
            Backend::Sqlite(_) => "sqlite",
            Backend::Postgres(_) => "postgres",
        }
    }

    pub fn to_json(&self, backup: Option<&Path>) -> Value {
        json!({
            "project_id": self.project_id,
            "store": self.store_name(),
            "from": {"run": self.from.run, "orchestrator": self.from.orchestrator},
            "to": {"run": self.to.0, "orchestrator": self.to.1},
            "backup": backup.map(|p| p.display().to_string()),
        })
    }

    pub fn describe(&self) -> String {
        format!(
            "{} ({} run {} -> {}, orchestrator {} -> {})",
            self.project_id,
            self.store_name(),
            show(self.from.run),
            self.to.0,
            show(self.from.orchestrator),
            self.to.1
        )
    }
}

fn show(v: Option<u32>) -> String {
    v.map_or_else(|| "none".to_owned(), |v| v.to_string())
}

fn fw_command(fw: &Path, home: &Home, args: &[&str]) -> Command {
    let mut command = Command::new(fw);
    command
        .args(args)
        .current_dir(home.root())
        .env("FLYWHEEL_HOME", home.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn last_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no output")
        .to_owned()
}

pub fn plan(home: &Home, new_fw: &Path, upgrade_postgres: bool) -> Result<Vec<Planned>, String> {
    let projects =
        list_projects(home).map_err(|e| format!("cannot list this home's projects: {e}"))?;
    let mut planned = Vec::new();
    let mut refusals = Vec::new();
    for project in projects {
        let id = project.id.as_str();
        let output = fw_command(new_fw, home, &["db", "status", "--project", id, "--json"])
            .output()
            .map_err(|e| format!("cannot run {} db status: {e}", new_fw.display()))?;
        if !output.status.success() {
            refusals.push(format!(
                "project {id}: store unreadable or unreachable: {}",
                last_line(&output.stderr)
            ));
            continue;
        }
        let status: Value = match serde_json::from_slice(&output.stdout) {
            Ok(status) => status,
            Err(e) => {
                refusals.push(format!(
                    "project {id}: the new fw printed an unreadable db status: {e}"
                ));
                continue;
            }
        };
        let target = (
            json_u32(&status["target"]["run"]),
            json_u32(&status["target"]["orchestrator"]),
        );
        let (Some(run_target), Some(orch_target)) = target else {
            refusals.push(format!(
                "project {id}: the new fw reported no target schema versions"
            ));
            continue;
        };
        if status["current"].is_null() {
            continue;
        }
        let from = Versions {
            run: json_u32(&status["current"]["run"]),
            orchestrator: json_u32(&status["current"]["orchestrator"]),
        };
        let location = status["location"].as_str().unwrap_or_default().to_owned();
        if from.run.is_some_and(|v| v > run_target)
            || from.orchestrator.is_some_and(|v| v > orch_target)
        {
            refusals.push(format!(
                "project {id}: store {location} is newer than the build (run {}, orchestrator \
                 {}; the build has {run_target}, {orch_target})",
                show(from.run),
                show(from.orchestrator)
            ));
            continue;
        }
        if from.run == Some(run_target) && from.orchestrator == Some(orch_target) {
            continue;
        }
        let backend = match status["store"].as_str() {
            Some("postgres") => {
                if !upgrade_postgres {
                    refusals.push(format!(
                        "project {id}: postgres store {location} is behind the build (run {} -> \
                         {run_target}, orchestrator {} -> {orch_target}); take your own backup, \
                         then pass --upgrade-postgres",
                        show(from.run),
                        show(from.orchestrator)
                    ));
                    continue;
                }
                Backend::Postgres(location)
            }
            _ => Backend::Sqlite(PathBuf::from(location)),
        };
        planned.push(Planned {
            project_id: id.to_owned(),
            backend,
            from,
            to: (run_target, orch_target),
        });
    }
    if refusals.is_empty() {
        Ok(planned)
    } else {
        Err(refusals.join("; "))
    }
}

fn json_u32(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|v| u32::try_from(v).ok())
}

pub fn backups_dir(home: &Home, project_id: &str) -> PathBuf {
    home.project(project_id).root().join("backups")
}

fn is_backup_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".sqlite") else {
        return false;
    };
    let Some((stamp, rest)) = stem.split_once("-run") else {
        return false;
    };
    let Some((run, orch)) = rest.split_once("-orch") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    stamp.len() == 16
        && chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").is_ok()
        && digits(run)
        && digits(orch)
}

pub fn list_backups(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| is_backup_name(n))
        .collect();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

const LEGACY_PREFIX: &str = "flywheel.sqlite.pre-upgrade-";

fn legacy_stamp(name: &str) -> Option<&str> {
    let stamp = name.strip_prefix(LEGACY_PREFIX)?;
    (stamp.len() == 16 && chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ").is_ok())
        .then_some(stamp)
}

fn prunable(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let mut all: Vec<(String, PathBuf, bool)> = list_backups(dir)
        .into_iter()
        .map(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            (name[..16].to_owned(), p.clone(), false)
        })
        .collect();
    if let Some(project) = dir.parent()
        && let Ok(entries) = std::fs::read_dir(project)
    {
        for entry in entries.filter_map(Result::ok) {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stamp) = legacy_stamp(&name) {
                all.push((stamp.to_owned(), entry.path(), true));
            }
        }
    }
    all.sort();
    all
}

fn prune(dir: &Path) -> Result<(), String> {
    let all = prunable(dir);
    let excess = all.len().saturating_sub(BACKUPS_KEPT);
    for (_, old, legacy) in &all[..excess] {
        std::fs::remove_file(old).map_err(|e| format!("cannot prune {}: {e}", old.display()))?;
        if *legacy {
            for suffix in ["-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(sidecar(old, suffix));
            }
        }
    }
    Ok(())
}

pub fn backup(home: &Home, planned: &Planned) -> Result<PathBuf, String> {
    let Backend::Sqlite(source) = &planned.backend else {
        return Err(format!(
            "project {}: postgres stores are not backed up",
            planned.project_id
        ));
    };
    let dir = backups_dir(home, &planned.project_id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let suffix = format!(
        "-run{}-orch{}.sqlite",
        planned.from.run.unwrap_or(0),
        planned.from.orchestrator.unwrap_or(0)
    );
    let mut final_path = None;
    for _ in 0..3 {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let candidate = dir.join(format!("{stamp}{suffix}"));
        if !candidate.exists() {
            final_path = Some(candidate);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1000));
    }
    let final_path = final_path.ok_or_else(|| {
        format!(
            "cannot pick a free backup name in {} (one per second)",
            dir.display()
        )
    })?;
    let file_name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{file_name}.tmp-{}", std::process::id()));
    let cleanup = |tmp: &Path| {
        for path in [
            tmp.to_path_buf(),
            sidecar(tmp, "-wal"),
            sidecar(tmp, "-shm"),
            sidecar(tmp, "-journal"),
        ] {
            let _ = std::fs::remove_file(path);
        }
    };
    cleanup(&tmp);
    let made = snapshot(source, &tmp, planned.from);
    if let Err(why) = made {
        cleanup(&tmp);
        return Err(format!(
            "project {}: backup of {} failed: {why}",
            planned.project_id,
            source.display()
        ));
    }
    let published = std::fs::rename(&tmp, &final_path)
        .and_then(|()| std::fs::File::open(&dir).and_then(|d| d.sync_all()));
    if let Err(e) = published {
        cleanup(&tmp);
        return Err(format!(
            "project {}: cannot publish backup {}: {e}",
            planned.project_id,
            final_path.display()
        ));
    }
    prune(&dir)?;
    Ok(final_path)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn snapshot(source: &Path, tmp: &Path, expected: Versions) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags};
    let busy = std::time::Duration::from_secs(5);
    {
        let conn = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| e.to_string())?;
        conn.busy_timeout(busy).map_err(|e| e.to_string())?;
        conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy().as_ref()])
            .map_err(|e| format!("VACUUM INTO: {e}"))?;
    }
    {
        let conn = Connection::open(tmp).map_err(|e| e.to_string())?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(format!("snapshot stayed in journal mode {mode}"));
        }
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if check != "ok" {
            return Err(format!("snapshot failed integrity_check: {check}"));
        }
    }
    let got = sqlite_versions(tmp)?;
    if got != Some(expected) {
        return Err(format!(
            "snapshot records {got:?}, the store recorded {expected:?} when planned"
        ));
    }
    std::fs::File::open(tmp)
        .and_then(|f| f.sync_all())
        .map_err(|e| format!("cannot fsync {}: {e}", tmp.display()))
}

pub fn upgrade(installed_fw: &Path, home: &Home, planned: &Planned) -> Result<(), String> {
    let id = planned.project_id.as_str();
    let output = fw_command(installed_fw, home, &["db", "upgrade", "--project", id])
        .output()
        .map_err(|e| format!("cannot run {} db upgrade: {e}", installed_fw.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "project {id}: fw db upgrade failed: {}",
            last_line(&output.stderr)
        ))
    }
}

pub fn changed(planned: &Planned) -> bool {
    match &planned.backend {
        Backend::Sqlite(path) => sqlite_versions(path).ok() != Some(Some(planned.from)),
        Backend::Postgres(_) => true,
    }
}

pub fn restore(planned: &Planned, backup: &Path) -> Result<(), String> {
    let Backend::Sqlite(path) = &planned.backend else {
        return Err(format!(
            "project {}: postgres store {} has no backup and stays upgraded",
            planned.project_id,
            match &planned.backend {
                Backend::Postgres(dsn) => dsn.as_str(),
                Backend::Sqlite(_) => "",
            }
        ));
    };
    let fail = |e: rusqlite::Error| {
        format!(
            "project {}: restore of {} from {} failed: {e}",
            planned.project_id,
            path.display(),
            backup.display()
        )
    };
    {
        let mut conn = rusqlite::Connection::open(path).map_err(fail)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(fail)?;
        conn.restore(
            rusqlite::MAIN_DB,
            backup,
            None::<fn(rusqlite::backup::Progress)>,
        )
        .map_err(fail)?;
    }
    match sqlite_versions(path) {
        Ok(Some(v)) if v == planned.from => Ok(()),
        other => Err(format!(
            "project {}: after restore {} records {other:?}, expected {:?}",
            planned.project_id,
            path.display(),
            planned.from
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_names_round_trip_and_reject_strangers() {
        assert!(is_backup_name("20261110T120000Z-run14-orch9.sqlite"));
        for bad in [
            "20261110T120000Z-run14-orch9.sqlite.tmp",
            ".20261110T120000Z-run14-orch9.sqlite.tmp-1",
            "20261110T120000Z-run-orch9.sqlite",
            "2026-11-10-run14-orch9.sqlite",
            "notes.sqlite",
            "20261199T120000Z-run14-orch9.sqlite",
        ] {
            assert!(!is_backup_name(bad), "{bad}");
        }
    }

    #[test]
    fn prune_keeps_the_five_newest_backups_only() {
        let dir = tempfile::tempdir().unwrap();
        for second in 0..7 {
            let name = format!("2026111{second}T000000Z-run14-orch9.sqlite");
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        std::fs::write(dir.path().join("keep-me.txt"), b"x").unwrap();
        prune(dir.path()).unwrap();
        let left: Vec<String> = list_backups(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), BACKUPS_KEPT);
        assert_eq!(left[0], "20261112T000000Z-run14-orch9.sqlite");
        assert!(dir.path().join("keep-me.txt").exists());
    }

    #[test]
    fn prune_counts_legacy_pre_upgrade_copies_in_the_same_keep_n() {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path().join("backups");
        std::fs::create_dir_all(&dir).unwrap();
        for day in 1..=3 {
            let name = format!("flywheel.sqlite.pre-upgrade-2026110{day}T000000Z");
            std::fs::write(project.path().join(name), b"x").unwrap();
        }
        std::fs::write(
            project
                .path()
                .join("flywheel.sqlite.pre-upgrade-20261101T000000Z-wal"),
            b"x",
        )
        .unwrap();
        for day in 0..4 {
            let name = format!("2026111{day}T000000Z-run14-orch9.sqlite");
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(project.path().join("flywheel.sqlite"), b"live").unwrap();
        std::fs::write(
            project.path().join("flywheel.sqlite.pre-upgrade-junk"),
            b"x",
        )
        .unwrap();
        prune(&dir).unwrap();
        let left: Vec<String> = prunable(&dir)
            .into_iter()
            .map(|(stamp, _, _)| stamp)
            .collect();
        assert_eq!(
            left,
            [
                "20261103T000000Z",
                "20261110T000000Z",
                "20261111T000000Z",
                "20261112T000000Z",
                "20261113T000000Z"
            ]
        );
        assert!(
            !project
                .path()
                .join("flywheel.sqlite.pre-upgrade-20261101T000000Z")
                .exists()
        );
        assert!(
            !project
                .path()
                .join("flywheel.sqlite.pre-upgrade-20261102T000000Z")
                .exists()
        );
        assert!(
            !project
                .path()
                .join("flywheel.sqlite.pre-upgrade-20261101T000000Z-wal")
                .exists()
        );
        assert!(project.path().join("flywheel.sqlite").exists());
        assert!(
            project
                .path()
                .join("flywheel.sqlite.pre-upgrade-junk")
                .exists()
        );
        assert_eq!(list_backups(&dir).len(), 4);
    }
}
