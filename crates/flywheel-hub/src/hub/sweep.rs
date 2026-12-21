use super::Hub;
use crate::activity::Draft;
use crate::state::SessionState;
use crate::sweep::reap::{self, REAPED_EVENT, Reap, Reaped};
use crate::sweep::{self, LastSweep, Look, Report, SHORT_EVENT, SWEPT_EVENT, disk::DiskUse};
use crate::util::Canonical;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const FIRST_LOOK: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub(crate) struct SweepRuntime {
    running: Mutex<()>,
    last: Mutex<Option<LastSweep>>,
    told_short: AtomicBool,
}

impl SweepRuntime {
    pub(crate) fn load(state_dir: &Path) -> Self {
        Self {
            last: Mutex::new(sweep::load_last(state_dir)),
            ..Self::default()
        }
    }
}

fn swept_row(gone: &sweep::Deleted) -> Draft {
    let size = crate::util::human_bytes(gone.bytes);
    let kind = gone.kind.as_str();
    if gone.kind.in_artifacts() || gone.kind.in_eval_cache() {
        let place = if gone.kind.in_artifacts() {
            "an ended session's artifacts"
        } else {
            "an eval cache"
        };
        return Draft::new(
            SWEPT_EVENT,
            format!(
                "deleted {kind} from {place} ({size}, {})",
                gone.why.as_str()
            ),
        )
        .with("kind", kind)
        .with("bytes", gone.bytes)
        .with("reason", gone.why.as_str());
    }
    if gone.kind == sweep::Kind::TargetProfile || gone.kind.is_incremental() {
        let what = match gone.kind {
            sweep::Kind::TargetProfile => "a build profile of",
            sweep::Kind::IdleIncremental => "idle incremental builds of",
            _ => "superseded incremental builds of",
        };
        let owner = gone.path.file_name().map_or_else(
            || "a build dir".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        return Draft::new(
            SWEPT_EVENT,
            format!("deleted {what} {owner} ({size}, {})", gone.why.as_str()),
        )
        .with("repo", owner)
        .with("kind", kind)
        .with("bytes", gone.bytes)
        .with("reason", gone.why.as_str());
    }
    let repo = gone
        .repo
        .file_name()
        .map_or_else(|| "a repo".to_owned(), |n| n.to_string_lossy().into_owned());
    Draft::new(
        SWEPT_EVENT,
        format!(
            "deleted a {repo} worktree's target/ ({size}, {})",
            gone.why.as_str()
        ),
    )
    .with("repo", repo)
    .with("kind", kind)
    .with("bytes", gone.bytes)
    .with("reason", gone.why.as_str())
}

fn reaped_row(gone: &Reaped) -> Draft {
    let repo = gone
        .worktree
        .repo
        .file_name()
        .map_or_else(|| "a repo".to_owned(), |n| n.to_string_lossy().into_owned());
    let idle = crate::share::format_ttl(Duration::from_secs(gone.idle_secs - gone.idle_secs % 60));
    Draft::new(
        REAPED_EVENT,
        format!(
            "removed a {repo} worktree: branch {} merged into {}, {}, idle {idle}",
            gone.worktree.branch,
            gone.worktree.base,
            if gone.branch_deleted {
                "branch deleted"
            } else {
                "branch kept"
            }
        ),
    )
    .with("repo", repo)
    .with("branch", gone.worktree.branch.as_str())
    .with("base", gone.worktree.base.as_str())
    .with("branch_deleted", gone.branch_deleted)
    .with("idle_secs", gone.idle_secs)
}

fn short_row(high_watermark: u8, disks: usize) -> Draft {
    Draft::new(
        SHORT_EVENT,
        format!(
            "{disks} disk(s) past {high_watermark}% with no build output left to sweep (fw hub budget)"
        ),
    )
    .with("count", u64::try_from(disks).unwrap_or(0))
}

impl Hub {
    fn sweep_roots(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let store = self.store();
        let folders: Vec<PathBuf> = store
            .workspaces()
            .iter()
            .flat_map(|w| w.folders.iter().map(|f| f.path.clone()))
            .collect();
        let mut repos = folders.clone();
        let tracked = store
            .sessions()
            .iter()
            .filter_map(|s| s.worktree.as_ref())
            .chain(store.changes().iter().map(|c| &c.worktree));
        for worktree in tracked {
            if !repos.contains(&worktree.repo) {
                repos.push(worktree.repo.clone());
            }
        }
        (folders, repos)
    }

    fn live_artifacts_of(&self, dir: &Path) -> Option<String> {
        let state_dir = self.state_dir();
        self.store()
            .sessions()
            .iter()
            .filter(|s| !matches!(s.state, SessionState::Exited { .. }))
            .find(|s| crate::reports::artifacts_dir(state_dir, &s.id) == dir)
            .map(|s| format!("session {} ({}) is live", s.name, s.id))
    }

    fn recorded_base(&self, path: &Path) -> Option<String> {
        let store = self.store();
        let sessions = store.sessions();
        let changes = store.changes();
        reap::newest_base(
            path,
            sessions
                .iter()
                .filter_map(|s| {
                    let live = !matches!(s.state, SessionState::Exited { .. });
                    s.worktree.as_ref().map(|w| (live, s.created_at, w))
                })
                .chain(changes.iter().map(|c| (false, c.at, &c.worktree))),
        )
    }

    fn forget_gone_changes(&self, reap: &mut Reap, dry_run: bool) {
        let gone: Vec<crate::changes::Change> = self
            .store()
            .changes()
            .iter()
            .filter(|c| !c.worktree.path.exists() && c.worktree.repo.is_dir())
            .cloned()
            .collect();
        for change in gone {
            if !dry_run {
                if let Err(e) = self.store().remove_change(&change.id) {
                    reap.errors.push(format!("change {}: {e}", change.id));
                    continue;
                }
                self.log_hub_event(
                    "change.forgotten",
                    change.session.as_deref(),
                    json!({ "change": change.id, "path": change.worktree.path }),
                );
            }
            reap.forgotten.push(reap::Forgotten {
                change: change.id,
                path: change.worktree.path,
            });
        }
        if !dry_run && !reap.forgotten.is_empty() {
            self.emit(super::HubEvent::Sessions);
        }
    }

    fn reap_worktrees(&self, dry_run: bool, by: &str) -> Reap {
        let (_, repos) = self.sweep_roots();
        let sessions = |dir: &Path| self.session_in(dir);
        let bases = |path: &Path| self.recorded_base(path);
        let mut found = reap::survey(&reap::Survey {
            repos: &repos,
            bases: &bases,
            sessions: &sessions,
            idle: self.options.build_sweep.worktree_idle,
            now: chrono::Utc::now(),
        });
        if !dry_run {
            reap::execute(&mut found, self.state_dir(), &sessions, &mut |gone| {
                let data = json!({
                    "path": gone.worktree.path,
                    "repo": gone.worktree.repo,
                    "branch": gone.worktree.branch,
                    "base": gone.worktree.base,
                    "branch_deleted": gone.branch_deleted,
                    "idle_secs": gone.idle_secs,
                    "by": by,
                });
                self.log_hub_event(REAPED_EVENT, None, data);
                self.write_activity(reaped_row(gone));
            });
        }
        self.forget_gone_changes(&mut found, dry_run);
        found
    }

    pub(crate) fn session_in(&self, dir: &Path) -> Option<String> {
        let store = self.store();
        store
            .sessions()
            .iter()
            .filter(|s| !matches!(s.state, SessionState::Exited { .. }))
            .find(|s| {
                let cwd = s.cwd.canonical().unwrap_or_else(|_| s.cwd.clone());
                cwd.starts_with(dir) || s.worktree.as_ref().is_some_and(|w| w.path.starts_with(dir))
            })
            .map(|s| format!("session {} ({})", s.name, s.id))
    }

    pub fn workspace_disks(&self) -> Vec<DiskUse> {
        let (folders, _) = self.sweep_roots();
        let mut disks: Vec<DiskUse> = Vec::new();
        for folder in folders {
            let Ok(dev) = sweep::disk::device(&folder) else {
                continue;
            };
            if disks.iter().any(|d| d.dev == dev) {
                continue;
            }
            if let Ok(d) = sweep::disk::disk_use(&folder) {
                disks.push(d);
            }
        }
        disks
    }

    pub fn last_sweep(&self) -> Option<LastSweep> {
        self.sweep
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn sweep(&self, all: bool, dry_run: bool, by: &str) -> Report {
        let _one = self
            .sweep
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let config = self.options.build_sweep;
        let worktrees = self.reap_worktrees(dry_run, by);
        let (folders, repos) = self.sweep_roots();
        let sessions = |dir: &Path| self.session_in(dir).or_else(|| self.live_artifacts_of(dir));
        let shared = crate::budget::shared::all(&self.options.state_dir);
        let mut caches = sweep::caches(&self.options.build_sweep_roots);
        caches.retain(|c| !shared.contains(c));
        let artifacts: Vec<PathBuf> = crate::artifacts::session_dirs(&self.options.state_dir)
            .iter()
            .map(|id| crate::reports::artifacts_dir(&self.options.state_dir, id))
            .collect();
        let mut targets = sweep::prune::target_dirs(&self.options.build_sweep_roots);
        targets.retain(|t| !shared.contains(t));
        let eval_caches = sweep::rebuild::eval_caches(self.options.flywheel_home.as_deref());
        let mut report = sweep::survey(&Look {
            repos: &repos,
            folders: &folders,
            config,
            sessions: &sessions,
            shared: &shared,
            caches: &caches,
            artifacts: &artifacts,
            eval_caches: &eval_caches,
            targets: &targets,
            all,
        });
        report.worktrees = worktrees;
        if dry_run {
            return report;
        }
        sweep::execute(&mut report, config, &sessions, &mut |gone| {
            let data = json!({
                "path": gone.path,
                "target": gone.target,
                "bytes": gone.bytes,
                "reason": gone.why.as_str(),
                "kind": gone.kind.as_str(),
                "by": by,
            });
            self.log_hub_event(SWEPT_EVENT, None, data);
            self.write_activity(swept_row(gone));
        });
        if report.short {
            if !self.sweep.told_short.swap(true, Ordering::SeqCst) {
                let full: Vec<String> = report
                    .disks
                    .iter()
                    .filter(|d| d.used_pct >= f64::from(config.high_watermark))
                    .map(|d| d.mount.as_ref().unwrap_or(&d.path).display().to_string())
                    .collect();
                self.log_hub_event(SHORT_EVENT, None, json!({ "disks": full }));
                self.write_activity(short_row(config.high_watermark, full.len()));
            }
        } else {
            self.sweep.told_short.store(false, Ordering::SeqCst);
        }
        let last = LastSweep {
            at: report.at,
            by: by.to_owned(),
            deleted: report.deleted.len(),
            reclaimed_bytes: report.reclaimed_bytes,
            reclaimed_by: report.reclaimed_by.clone(),
            short: report.short,
        };
        if let Err(e) = sweep::save_last(&self.options.state_dir, &last) {
            eprintln!("fw hub: build sweep: cannot keep its record: {e}");
        }
        *self
            .sweep
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(last);
        report
    }

    fn sweep_tick(&self) {
        let high = f64::from(self.options.build_sweep.high_watermark);
        let state = sweep::disk::disk_use(&self.options.state_dir);
        let hot = self.workspace_disks().iter().any(|d| d.used_pct >= high)
            || state.is_ok_and(|d| d.used_pct >= high);
        let reaped = if hot {
            let report = self.sweep(false, false, "auto");
            if !report.deleted.is_empty() {
                eprintln!("fw hub: build sweep: {}", sweep::summary(&report));
            }
            report.worktrees
        } else {
            self.sweep.told_short.store(false, Ordering::SeqCst);
            let _one = self
                .sweep
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.reap_worktrees(false, "auto")
        };
        if !reaped.removed.is_empty() {
            eprintln!("fw hub: sweep: {}", reap::summary(&reaped, false));
        }
    }

    pub(crate) fn start_sweep(self: &Arc<Self>) {
        if !self.options.build_sweep.enabled {
            return;
        }
        let every = self.options.build_sweep_every;
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("hub-sweep".into())
            .spawn(move || {
                let mut next = Instant::now() + FIRST_LOOK.min(every);
                loop {
                    std::thread::sleep(Duration::from_secs(1).min(every));
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    if hub.queue_runtime().is_stopped() {
                        break;
                    }
                    if Instant::now() >= next {
                        hub.sweep_tick();
                        next = Instant::now() + every;
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("fw hub: build sweep: no automatic sweeps: cannot start its thread: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn activity_rows_name_the_repo_and_never_a_path() {
        let gone = sweep::Deleted {
            path: PathBuf::from("/home/u/code/flywheel.worktrees/task-7"),
            repo: PathBuf::from("/home/u/code/flywheel"),
            target: PathBuf::from("/home/u/code/flywheel.worktrees/task-7/target"),
            bytes: 3 << 30,
            why: sweep::Why::Merged,
            kind: sweep::Kind::WorktreeTarget,
        };
        for row in [swept_row(&gone), short_row(90, 2)] {
            let all = format!("{} {:?}", row.text, row.data);
            assert!(!all.contains('/') || all.contains("target/"), "{all}");
            assert!(!all.contains("/home"), "{all}");
            assert!(!all.contains("task-7"), "{all}");
        }
        let row = swept_row(&gone);
        assert_eq!(
            row.text,
            "deleted a flywheel worktree's target/ (3.0 GiB, merged)"
        );
        assert_eq!(row.data["repo"], "flywheel");
        assert_eq!(row.data["bytes"], 3u64 << 30);
        assert_eq!(row.data["reason"], "merged");
        assert!(!row.data.contains_key("path"));
    }
}
