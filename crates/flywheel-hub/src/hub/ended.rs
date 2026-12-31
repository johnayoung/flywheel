use super::endings::{drops_off, effective_owner, legacy_drops_off};
use super::{Hub, HubEvent};
use crate::state::{EndRecord, SessionRecord, SessionState};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(crate) const RECHECK_EVERY: Duration = Duration::from_secs(120);
const PASS_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct Seen {
    looked: Option<Instant>,
    last: Option<String>,
    closing: HashSet<String>,
}

#[derive(Debug, Default)]
pub(crate) struct EndedRuntime {
    due: AtomicBool,
    running: AtomicBool,
    seen: Mutex<Seen>,
}

impl EndedRuntime {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn call_for_recheck(&self) {
        self.due.store(true, Ordering::SeqCst);
    }
}

pub(super) struct Closing {
    hub: Arc<Hub>,
    id: String,
    pub(super) auto_drop: bool,
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.hub.ended.seen().closing.remove(&self.id);
    }
}

struct Pass(Arc<Hub>);

impl Drop for Pass {
    fn drop(&mut self) {
        self.0.ended.running.store(false, Ordering::SeqCst);
    }
}

fn leaves(record: &SessionRecord, end: &EndRecord) -> bool {
    drops_off(end) || legacy_drops_off(record, end)
}

fn kept_for_its_work(record: &SessionRecord) -> bool {
    matches!(record.state, SessionState::Exited { .. })
        && record.ending.is_none()
        && record.ended.as_ref().is_some_and(|end| {
            leaves(
                record,
                &EndRecord {
                    dirty: None,
                    ..end.clone()
                },
            )
        })
}

fn unchanged(record: &SessionRecord, judged: &EndRecord) -> bool {
    matches!(record.state, SessionState::Exited { .. })
        && record.ending.is_none()
        && record.ended.as_ref() == Some(judged)
}

pub(super) fn led_ended(id: &str, sessions: &[SessionRecord]) -> bool {
    sessions.iter().any(|s| {
        s.id != id
            && s.ended.is_some()
            && (s.opened_by.as_deref() == Some(id)
                || effective_owner(s, sessions).as_deref() == Some(id))
    })
}

impl Hub {
    pub(super) fn closing(self: &Arc<Self>, id: &str) -> Closing {
        self.ended.seen().closing.insert(id.to_owned());
        Closing {
            hub: Arc::clone(self),
            id: id.to_owned(),
            auto_drop: false,
        }
    }

    pub(crate) fn ended_tick(self: &Arc<Self>) {
        let every = self.options.ended_recheck_every;
        let asked = self.ended.due.load(Ordering::SeqCst);
        let looked = self.ended.seen().looked;
        if !asked && looked.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        if self.ended.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let pass = Pass(Arc::clone(self));
        self.ended.due.store(false, Ordering::SeqCst);
        self.ended.seen().looked = Some(Instant::now());
        if !self.store().sessions().iter().any(kept_for_its_work) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("hub-ended".into())
            .spawn(move || {
                pass.0.recheck_ended();
            });
        if let Err(e) = spawned {
            eprintln!("fw hub: ended sessions not looked at again: cannot start a thread: {e}");
        }
    }

    pub fn recheck_ended(&self) -> Vec<String> {
        let mut candidates: Vec<SessionRecord> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| kept_for_its_work(s))
            .cloned()
            .collect();
        let last = self.ended.seen().last.clone();
        if let Some(at) = candidates.iter().position(|s| Some(&s.id) == last.as_ref()) {
            candidates.rotate_left(at + 1);
        }
        let started = Instant::now();
        let mut dropped = Vec::new();
        for record in candidates {
            if started.elapsed() >= PASS_LIMIT || self.queue_runtime().is_stopped() {
                break;
            }
            let closing = self.ended.seen().closing.contains(&record.id);
            if !closing && self.recheck_one(&record) {
                dropped.push(record.id);
            } else {
                self.ended.seen().last = Some(record.id);
            }
        }
        dropped
    }

    fn recheck_one(&self, record: &SessionRecord) -> bool {
        let Some(judged) = &record.ended else {
            return false;
        };
        if self.ask_left_open(record) {
            return false;
        }
        let now = EndRecord {
            dirty: self.work_left(record),
            ..judged.clone()
        };
        if leaves(record, &now) {
            return match self.remove_session_if(&record.id, |r| unchanged(r, judged)) {
                Ok(true) => {
                    eprintln!(
                        "fw hub: session {}: ended, and nothing of it is at risk any more: dropped",
                        record.id
                    );
                    true
                }
                Ok(false) => false,
                Err(e) => {
                    eprintln!("fw hub: session {}: ended, but not dropped: {e}", record.id);
                    false
                }
            };
        }
        if now != *judged {
            let mut store = self.store();
            if store
                .session(&record.id)
                .is_ok_and(|r| unchanged(r, judged))
            {
                let saved = store.update_session(&record.id, |r| r.ended = Some(now));
                drop(store);
                match saved {
                    Ok(_) => self.emit(HubEvent::Sessions),
                    Err(e) => eprintln!(
                        "fw hub: session {}: what it left is not recorded again: {e}",
                        record.id
                    ),
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{self, WorktreeRef};
    use crate::pty::ExitInfo;
    use crate::state::{Actor, DirtyNote, EndMode, ProcessNote};
    use crate::{CreateSession, HubOptions};
    use std::path::{Path, PathBuf};

    const WAIT: Duration = Duration::from_secs(20);

    struct Rig {
        dir: tempfile::TempDir,
        repo: PathBuf,
        hub: Arc<Hub>,
        workspace: String,
    }

    fn run(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn until(what: &str, mut met: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !met() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().canonicalize().unwrap().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            run(&repo, &["init", "-q", "-b", "main"]);
            run(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
            let mut options = HubOptions::new(dir.path().join("state"));
            options.default_shell = vec!["/bin/sh".into()];
            options.claude_config_dir = Some(dir.path().join("claude-config"));
            options.codex_home = Some(dir.path().join("codex-home"));
            options.gemini_home = Some(dir.path().join("gemini-home"));
            options.import_root = Some(dir.path().join("home/code"));
            let hub = Hub::open(options).unwrap();
            let workspace = hub
                .create_workspace(
                    serde_json::from_value(serde_json::json!({ "name": "w", "folders": [repo] }))
                        .unwrap(),
                )
                .unwrap()
                .id;
            until("the first look", || hub.ended.seen().looked.is_some());
            Self {
                dir,
                repo,
                hub,
                workspace,
            }
        }

        fn worktree(&self, task: &str) -> WorktreeRef {
            let plan = git::plan(&self.repo, task, "", None).unwrap();
            let worktree = git::create(&self.repo, &plan).unwrap();
            std::fs::write(worktree.path.join(task), "work\n").unwrap();
            run(&worktree.path, &["add", task]);
            run(&worktree.path, &["commit", "-q", "-m", task]);
            worktree
        }

        fn land(&self, worktree: &WorktreeRef) {
            let message = format!("land {}", worktree.branch);
            run(
                &self.repo,
                &["merge", "-q", "--no-ff", "-m", &message, &worktree.branch],
            );
        }

        fn remove_worktree(&self, worktree: &WorktreeRef) {
            let path = worktree.path.to_str().unwrap();
            run(&self.repo, &["worktree", "remove", "--force", path]);
        }

        fn worker(
            &self,
            worktree: Option<&WorktreeRef>,
            edit: impl FnOnce(&mut SessionRecord),
        ) -> String {
            let request: CreateSession = serde_json::from_value(serde_json::json!({
                "workspace_id": self.workspace,
                "command": ["/bin/sh", "-c", "exit 0"],
            }))
            .unwrap();
            let id = self.hub.create_session(request).unwrap().record.id;
            until("its exit", || {
                matches!(self.record(&id).state, SessionState::Exited { .. })
            });
            self.hub
                .store()
                .update_session(&id, |r| {
                    r.opened_by = Some("lead".into());
                    r.worktree = worktree.cloned();
                    r.ended = Some(EndRecord {
                        by: Actor::Session("lead".into()),
                        at: chrono::Utc::now(),
                        mode: EndMode::AtRest,
                        killed: Vec::new(),
                        dirty: Some(DirtyNote {
                            path: r.cwd.clone(),
                            branch: worktree.map(|w| w.branch.clone()),
                            dirty: 1,
                            untracked: 0,
                            unmerged: 1,
                            elsewhere: 0,
                            shared: false,
                            unreadable: None,
                        }),
                        successor: None,
                        by_name: Some("lead".into()),
                        successor_name: None,
                        close: None,
                        kept: Some(false),
                        handed_on: false,
                    });
                    edit(r);
                })
                .unwrap();
            id
        }

        fn record(&self, id: &str) -> SessionRecord {
            self.hub.store().session(id).unwrap().clone()
        }

        fn on_hub(&self, id: &str) -> bool {
            self.hub.store().session(id).is_ok()
        }

        fn left(&self, id: &str) -> DirtyNote {
            self.record(id).ended.unwrap().dirty.unwrap()
        }

        fn done(self) {
            self.hub.shutdown(Duration::from_secs(5));
            drop(self.dir);
        }
    }

    fn end(record: &mut SessionRecord) -> &mut EndRecord {
        record.ended.as_mut().unwrap()
    }

    #[test]
    fn a_worker_leaves_once_its_branch_is_landed_and_not_before() {
        let rig = Rig::new();
        let worktree = rig.worktree("feat");
        let id = rig.worker(Some(&worktree), |_| {});
        assert!(rig.hub.recheck_ended().is_empty());
        let left = rig.left(&id);
        assert_eq!(
            (left.dirty, left.unmerged),
            (0, 1),
            "the note is taken again"
        );

        std::fs::write(worktree.path.join("notes"), "unsaved").unwrap();
        rig.land(&worktree);
        assert!(
            rig.hub.recheck_ended().is_empty(),
            "an untracked file stays"
        );
        assert_eq!(rig.left(&id).untracked, 1);

        std::fs::remove_file(worktree.path.join("notes")).unwrap();
        assert_eq!(rig.hub.recheck_ended(), [id.as_str()]);
        assert!(!rig.on_hub(&id));
        assert!(worktree.path.join("feat").exists(), "only the record goes");
        assert!(git::resolves(&rig.repo, "refs/heads/feat"));
        rig.done();
    }

    #[test]
    fn without_its_worktree_a_worker_is_judged_by_its_branch() {
        let rig = Rig::new();
        let [merged, deleted, unlanded, broken] =
            ["merged", "deleted", "unlanded", "broken"].map(|task| {
                let worktree = rig.worktree(task);
                let id = rig.worker(Some(&worktree), |_| {});
                (worktree, id)
            });
        rig.land(&merged.0);
        for (worktree, _) in [&merged, &deleted, &unlanded] {
            rig.remove_worktree(worktree);
        }
        run(&rig.repo, &["branch", "-D", "deleted"]);
        std::fs::write(broken.0.path.join(".git"), "gitdir: /nonexistent\n").unwrap();
        rig.hub.recheck_ended();
        assert!(!rig.on_hub(&merged.1));
        assert!(!rig.on_hub(&deleted.1));
        assert_eq!(rig.left(&unlanded.1).unmerged, 1);
        assert!(rig.left(&broken.1).unreadable.is_some());

        std::fs::rename(rig.repo.join(".git"), rig.repo.join("moved")).unwrap();
        rig.hub.recheck_ended();
        assert!(
            rig.left(&unlanded.1).unreadable.is_some(),
            "a repo git cannot read is no proof the branch is gone"
        );
        rig.done();
    }

    #[test]
    fn a_shared_checkouts_files_keep_only_what_the_operator_started() {
        let rig = Rig::new();
        std::fs::write(rig.repo.join("draft"), "the lead's").unwrap();
        let worker = rig.worker(None, |_| {});
        let own = rig.worker(None, |r| r.opened_by = None);
        let given = rig.worker(None, |r| r.owner = Some("operator".into()));
        rig.hub.recheck_ended();
        assert!(!rig.on_hub(&worker));
        assert_eq!(rig.left(&own).untracked, 1);
        assert_eq!(rig.left(&given).untracked, 1);
        assert!(rig.repo.join("draft").exists());
        rig.done();
    }

    #[test]
    fn a_checkout_git_cannot_read_keeps_its_session_and_a_plain_folder_does_not() {
        let rig = Rig::new();
        std::fs::write(rig.repo.join("draft"), "unsaved").unwrap();
        let own = rig.worker(None, |r| r.opened_by = None);
        let nested = rig.repo.join("sub");
        std::fs::create_dir(&nested).unwrap();
        let below = rig.worker(None, |r| {
            r.opened_by = None;
            r.cwd = nested;
        });
        let folder = rig.dir.path().join("plain");
        std::fs::create_dir(&folder).unwrap();
        let plain = rig.worker(None, |r| {
            r.opened_by = None;
            r.cwd = folder;
        });
        std::fs::write(rig.repo.join(".git/index"), "garbage").unwrap();
        let worker = rig.worker(None, |_| {});
        assert_eq!(rig.hub.recheck_ended(), [plain]);
        for id in [&own, &below, &worker] {
            assert!(rig.left(id).unreadable.is_some());
        }
        std::fs::remove_file(rig.repo.join(".git/index")).unwrap();
        rig.hub.recheck_ended();
        assert_eq!(rig.left(&own).untracked, 1, "read again once git can");
        assert!(!rig.on_hub(&worker));
        rig.done();
    }

    #[test]
    fn the_next_pass_goes_on_after_the_last_one_that_stayed() {
        let rig = Rig::new();
        let unlanded = rig.worktree("unlanded");
        let stays = rig.worker(Some(&unlanded), |_| {});
        let leaves = rig.worker(None, |_| {});
        assert_eq!(rig.hub.recheck_ended(), [leaves]);
        assert_eq!(rig.hub.ended.seen().last.as_ref(), Some(&stays));
        rig.done();
    }

    #[test]
    fn every_other_reason_to_stay_holds() {
        use crate::close::{CloseRecord, Outcome};
        let rig = Rig::new();
        let refused = CloseRecord {
            checklist: crate::close::checklist(&rig.repo, None, Vec::new()),
            worktree: Outcome::Refused {
                why: "in use".into(),
            },
            build: Outcome::Kept,
            report: None,
            report_error: None,
            at: 0,
        };
        let stay = [
            (
                "an explicit keep",
                rig.worker(None, |r| end(r).kept = Some(true)),
            ),
            (
                "a kill",
                rig.worker(None, |r| {
                    end(r).by = Actor::Operator;
                    end(r).mode = EndMode::Force;
                }),
            ),
            (
                "killed work",
                rig.worker(None, |r| {
                    end(r).killed = vec![ProcessNote {
                        pid: 1,
                        command: "npm run dev".into(),
                        helper: false,
                    }];
                }),
            ),
            (
                "a refused close step",
                rig.worker(None, |r| end(r).close = Some(refused)),
            ),
            (
                "a legacy failed exit",
                rig.worker(None, |r| {
                    end(r).kept = None;
                    if let SessionState::Exited { exit, .. } = &mut r.state {
                        *exit = ExitInfo {
                            code: Some(1),
                            signal: None,
                        };
                    }
                }),
            ),
        ];
        let closing = rig.worker(None, |_| {});
        let guard = rig.hub.closing(&closing);
        assert!(rig.hub.recheck_ended().is_empty());
        for (why, id) in &stay {
            assert!(rig.on_hub(id), "{why} stays");
        }
        assert!(rig.on_hub(&closing), "its close still runs");
        drop(guard);
        assert_eq!(rig.hub.recheck_ended(), [closing]);
        rig.done();
    }

    #[test]
    fn closing_an_ended_session_refuses_what_runs_or_waits_on_the_operator() {
        let rig = Rig::new();
        let worktree = rig.worktree("feat");
        let over = rig.worker(Some(&worktree), |_| {});
        let handoff = rig.worker(None, |r| {
            r.handoffs = vec![
                serde_json::from_value(serde_json::json!({
                    "id": "h1",
                    "prompt": "go on",
                    "created_at": chrono::Utc::now(),
                }))
                .unwrap(),
            ];
        });
        let relaunched = rig.worker(None, |_| {});
        rig.hub
            .store()
            .update_session(&relaunched, |r| r.state = SessionState::Running)
            .unwrap();
        let author = rig.worker(None, |_| {});
        let companion = rig.worker(None, |r| {
            r.companion_of = Some(author.clone());
            r.state = SessionState::Running;
        });
        for (id, why) in [
            (&handoff, "handoff"),
            (&relaunched, "runs"),
            (&author, "runs"),
        ] {
            let refused = rig.hub.remove_ended_session(id).unwrap_err().to_string();
            assert!(refused.contains(why), "{refused}");
            assert!(rig.on_hub(id));
        }
        assert!(rig.on_hub(&companion));
        assert_eq!(
            rig.hub.remove_ended_session(&over).unwrap().removed,
            [over.as_str()]
        );
        assert!(!rig.on_hub(&over));
        assert!(worktree.path.join("feat").exists(), "only the record goes");
        rig.done();
    }

    #[test]
    fn a_session_relaunched_after_it_was_judged_is_not_dropped() {
        let rig = Rig::new();
        let id = rig.worker(None, |_| {});
        let judged = rig.record(&id);
        rig.hub.restart_session(&id, None, None).unwrap();
        assert!(!rig.hub.recheck_one(&judged));
        assert!(rig.on_hub(&id));
        rig.done();
    }
}
