//! The loop driver (vision M7; the model is [`crate::loops`]): the hub,
//! not an agent, runs each loop. Every [`TICK`] it looks at the running
//! loops: one between iterations either stops (a stop is due) or starts
//! its next iteration as a fresh session; one whose session finished its
//! turn (or ran out of time) moves to checking, where a thread ends the
//! session, commits what it left, runs the oracle, keeps or reverts the
//! tree, and writes the ledger row with the iteration's receipts.
//!
//! A hub that stops mid-iteration carries on after it starts again: a
//! working iteration's session is restored like any other, and a checking
//! one runs its oracle again.

use super::{Hub, HubError};
use crate::loops::{
    CheckResult, Current, Iteration, Loop, LoopState, LoopsDoc, MAX_GOAL_BYTES, MAX_LOOPS,
    MAX_NOTE_BYTES, Oracle, OracleCheck, Outcome, Phase, Stops,
};
use crate::state::{SessionState, StateError};
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// How often the driver looks at the loops.
pub const TICK: Duration = Duration::from_secs(2);
/// Where check runs write their output (in the state dir).
const LOOPS_DIR: &str = "loops";
/// How long an iteration's ended session gets to exit before its commit
/// (the kill escalates to SIGKILL within it).
const EXIT_WAIT: Duration = Duration::from_secs(super::KILL_GRACE.as_secs() + 2);
/// How long an iteration may wait on a dialog (no one answers it) before
/// it is cut.
const BLOCKED_GRACE: chrono::Duration = chrono::Duration::seconds(60);
/// Telemetry events read per page for an iteration's receipts.
const EVENTS_PAGE: usize = 1000;
/// The identity of the commits the hub makes for an iteration.
const COMMITTER: [&str; 4] = [
    "-c",
    "user.name=flywheel loop",
    "-c",
    "user.email=loop@flywheel.invalid",
];

/// The driver's memory: the loops as saved, and the iterations whose
/// oracle runs now.
#[derive(Default)]
pub struct Runtime {
    doc: Mutex<Option<LoopsDoc>>,
    checking: Mutex<HashSet<String>>,
}

/// A new loop, as the API and the CLI give it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewLoop {
    pub name: String,
    pub goal: String,
    pub workspace_id: String,
    /// One of the workspace's folders; default: its first.
    #[serde(default)]
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub kind: Option<crate::agent::SessionKind>,
    #[serde(default, flatten)]
    pub launch: crate::agent::AgentLaunch,
    #[serde(default)]
    pub account: Option<String>,
    pub checks: Vec<OracleCheck>,
    #[serde(default)]
    pub stops: Option<Stops>,
    /// Start it at once (else it is a draft).
    #[serde(default)]
    pub start: bool,
}

/// A change to a loop: its stops, its oracle (a new version).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LoopEdit {
    #[serde(default)]
    pub stops: Option<Stops>,
    #[serde(default)]
    pub checks: Option<Vec<OracleCheck>>,
}

fn invalid(message: impl Into<String>) -> HubError {
    HubError::State(StateError::Invalid(message.into()))
}

fn conflict(message: impl Into<String>) -> HubError {
    HubError::State(StateError::Conflict(message.into()))
}

impl Hub {
    fn loop_runtime(&self) -> &Runtime {
        &self.loops
    }

    /// Read the loops, then change them with `edit` and save: the change
    /// stands only once it is on disk.
    fn loops_edit<R>(
        &self,
        edit: impl FnOnce(&mut LoopsDoc) -> Result<R, HubError>,
    ) -> Result<R, HubError> {
        let mut held = self
            .loop_runtime()
            .doc
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            *held = Some(LoopsDoc::load(&self.options.state_dir).map_err(HubError::Internal)?);
        }
        let mut doc = held.clone().unwrap_or_default();
        let out = edit(&mut doc)?;
        doc.save(&self.options.state_dir)
            .map_err(HubError::Internal)?;
        *held = Some(doc);
        Ok(out)
    }

    /// Every loop, oldest first.
    pub fn loops(&self) -> Result<Vec<Loop>, HubError> {
        let mut held = self
            .loop_runtime()
            .doc
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            *held = Some(LoopsDoc::load(&self.options.state_dir).map_err(HubError::Internal)?);
        }
        Ok(held.as_ref().map(|d| d.loops.clone()).unwrap_or_default())
    }

    /// A loop by id, unique id prefix, or name.
    pub fn loop_named(&self, reference: &str) -> Result<Loop, HubError> {
        let loops = self.loops()?;
        crate::script::find_by(
            &loops,
            |l| (l.id.as_str(), l.name.as_str()),
            reference,
            "loop",
        )
        .map_err(StateError::Invalid)?
        .cloned()
        .ok_or_else(|| HubError::State(StateError::NotFound(format!("loop {reference:?}"))))
    }

    /// Save a new loop (a draft unless `start`).
    pub fn loop_create(&self, new: NewLoop) -> Result<Loop, HubError> {
        let name = new.name.trim().to_owned();
        if name.is_empty()
            || name.len() > 40
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(invalid(
                "a loop's name is 1-40 letters, digits, - or _ (it names its sessions and branch)",
            ));
        }
        let goal = new.goal.trim().to_owned();
        if goal.is_empty() || goal.len() > MAX_GOAL_BYTES {
            return Err(invalid(format!(
                "a loop's goal is 1-{MAX_GOAL_BYTES} bytes: what done looks like"
            )));
        }
        let kind = new.kind.unwrap_or(crate::agent::SessionKind::Claude);
        if !kind.is_agent() {
            return Err(invalid(
                "a loop's iterations are agent sessions: claude or codex",
            ));
        }
        let launch = new.launch.validated(kind).map_err(invalid)?;
        let oracle = Oracle::new(1, new.checks).map_err(invalid)?;
        let stops = new.stops.unwrap_or_default();
        stops.validate().map_err(invalid)?;
        let workspace = self.workspace(&new.workspace_id)?;
        let folder = match &new.folder {
            Some(folder) => self.workspace_folder(&workspace, folder)?,
            None => workspace.first_folder().to_path_buf(),
        };
        let account = new
            .account
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_owned);
        if account.is_some() && kind != crate::agent::SessionKind::Claude {
            return Err(invalid("an account is for claude loops"));
        }
        if let Some(account) = &account
            && !crate::accounts::exists(&self.options.state_dir, account)
        {
            return Err(invalid(format!(
                "no Claude account {account:?} (`fw hub account ls` lists them)"
            )));
        }
        if crate::state::is_git_root(&folder) {
            // A leftover `loop-NAME` worktree or branch (a removed loop's)
            // would refuse every iteration: refuse the name now instead.
            crate::git::plan(
                &folder,
                &format!("loop-{name}"),
                &self.tunables().worktree_branch_prefix,
                None,
            )
            .map_err(|e| conflict(format!("{e} (a loop's worktree is its name)")))?;
        } else if let Some(top) = toplevel(&folder) {
            return Err(invalid(format!(
                "{} is inside the git repo {top}, not its root: a loop works in a worktree of \
                 the repo, so give it the repo's folder",
                folder.display()
            )));
        }
        let lp = Loop {
            id: crate::state::new_id(),
            name: name.clone(),
            goal,
            workspace_id: workspace.id.clone(),
            folder,
            kind,
            launch,
            account,
            worktree: None,
            oracle,
            stops,
            state: if new.start {
                LoopState::Running
            } else {
                LoopState::Draft
            },
            stop_reason: None,
            created_at: Utc::now(),
            started_at: new.start.then(Utc::now),
            finished_at: None,
            quota_base: None,
            note: None,
            best: 0,
            stall: 0,
            current: None,
            iterations: Vec::new(),
        };
        let saved = lp.clone();
        self.loops_edit(move |doc| {
            if doc.loops.len() >= MAX_LOOPS {
                return Err(conflict(format!(
                    "the hub holds {MAX_LOOPS} loops already: remove some first"
                )));
            }
            if doc.loops.iter().any(|l| l.name == name) {
                return Err(conflict(format!("a loop named {name} exists already")));
            }
            doc.loops.push(lp);
            Ok(())
        })?;
        Ok(saved)
    }

    /// Change loop `id` with `edit` (it sees the saved loop).
    fn loop_update(
        &self,
        id: &str,
        edit: impl FnOnce(&mut Loop) -> Result<(), HubError>,
    ) -> Result<Loop, HubError> {
        self.loops_edit(|doc| {
            let lp = doc
                .loops
                .iter_mut()
                .find(|l| l.id == id)
                .ok_or_else(|| HubError::State(StateError::NotFound(format!("loop {id}"))))?;
            edit(lp)?;
            Ok(lp.clone())
        })
    }

    /// Run it (a draft, a paused or stopped loop). A stopped loop resumes
    /// with a fresh stall count; a stop still due stops it again.
    pub fn loop_start(&self, reference: &str) -> Result<Loop, HubError> {
        let id = self.loop_named(reference)?.id;
        self.loop_update(&id, |lp| {
            match lp.state {
                LoopState::Running => return Err(conflict(format!("loop {} runs", lp.name))),
                LoopState::Done => {
                    return Err(conflict(format!(
                        "loop {} is done: every deliverable passes",
                        lp.name
                    )));
                }
                LoopState::Stopped => {
                    lp.stall = 0;
                    lp.finished_at = None;
                }
                LoopState::Draft | LoopState::Paused => {}
            }
            lp.state = LoopState::Running;
            lp.stop_reason = None;
            lp.started_at.get_or_insert_with(Utc::now);
            Ok(())
        })
    }

    /// Hold it after the iteration under way.
    pub fn loop_pause(&self, reference: &str) -> Result<Loop, HubError> {
        let id = self.loop_named(reference)?.id;
        self.loop_update(&id, |lp| {
            if lp.state != LoopState::Running {
                return Err(conflict(format!(
                    "loop {} is {}, not running",
                    lp.name,
                    lp.state.as_str()
                )));
            }
            lp.state = LoopState::Paused;
            Ok(())
        })
    }

    /// Stop it now: an iteration still working is ended and not judged.
    pub fn loop_stop(&self, reference: &str) -> Result<Loop, HubError> {
        let id = self.loop_named(reference)?.id;
        let mut working = None;
        let stopped = self.loop_update(&id, |lp| {
            if matches!(lp.state, LoopState::Stopped | LoopState::Done) {
                return Err(conflict(format!(
                    "loop {} is {}",
                    lp.name,
                    lp.state.as_str()
                )));
            }
            lp.state = LoopState::Stopped;
            lp.stop_reason = Some("stopped by the operator".into());
            lp.finished_at = Some(Utc::now());
            if let Some(cur) = lp.current.clone().filter(|c| c.phase == Phase::Working) {
                lp.iterations.push(failed_row(
                    lp,
                    &cur,
                    "stopped by the operator while it worked",
                ));
                lp.current = None;
                working = Some(cur.session);
            }
            Ok(())
        })?;
        if let Some(session) = working {
            let _ = self.kill_session(&session);
        }
        Ok(stopped)
    }

    /// The operator's note for the next iteration (empty: none).
    pub fn loop_note(&self, reference: &str, note: &str) -> Result<Loop, HubError> {
        let note = note.trim();
        if note.len() > MAX_NOTE_BYTES {
            return Err(invalid(format!("a note is at most {MAX_NOTE_BYTES} bytes")));
        }
        let id = self.loop_named(reference)?.id;
        self.loop_update(&id, |lp| {
            lp.note = (!note.is_empty()).then(|| note.to_owned());
            Ok(())
        })
    }

    /// Change its stops, or its oracle (the next iteration runs the new
    /// version; earlier rows keep the version they ran under).
    pub fn loop_edit(&self, reference: &str, edit: LoopEdit) -> Result<Loop, HubError> {
        if let Some(stops) = &edit.stops {
            stops.validate().map_err(invalid)?;
        }
        let id = self.loop_named(reference)?.id;
        self.loop_update(&id, |lp| {
            if let Some(stops) = edit.stops {
                lp.stops = stops;
            }
            if let Some(checks) = edit.checks {
                lp.oracle = Oracle::new(lp.oracle.version + 1, checks).map_err(invalid)?;
                // `best` counted the old checks: the next iteration sets it anew.
                lp.best = 0;
                lp.stall = 0;
            }
            Ok(())
        })
    }

    /// Forget a loop that is not mid-iteration (its worktree stays).
    pub fn loop_remove(&self, reference: &str) -> Result<Loop, HubError> {
        let id = self.loop_named(reference)?.id;
        self.loops_edit(|doc| {
            let at = doc
                .loops
                .iter()
                .position(|l| l.id == id)
                .ok_or_else(|| HubError::State(StateError::NotFound(format!("loop {id}"))))?;
            if doc.loops[at].current.is_some() {
                return Err(conflict(format!(
                    "loop {} is mid-iteration: stop it first",
                    doc.loops[at].name
                )));
            }
            Ok(doc.loops.remove(at))
        })
    }

    /// The weekly quota used (percent) under `lp`'s account, if read.
    fn loop_quota(&self, lp: &Loop) -> Option<f64> {
        self.account_quota(lp.kind, lp.account.as_deref())
            .into_iter()
            .find(|w| w.window.contains("seven") || w.window.contains("week"))
            .map(|w| w.used_pct)
    }

    /// One look at every loop (see the module doc).
    pub(crate) fn loops_tick(self: &Arc<Self>) {
        let Ok(loops) = self.loops() else {
            return;
        };
        for lp in loops {
            match (&lp.current, lp.state) {
                (None, LoopState::Running) => self.loop_between(&lp),
                (Some(cur), _) if cur.phase == Phase::Working => self.loop_watch(&lp, cur),
                (Some(cur), _) => self.loop_check(&lp.id, cur.n),
                _ => {}
            }
        }
    }

    /// Between iterations: stop, or start the next.
    fn loop_between(self: &Arc<Self>, lp: &Loop) {
        let quota = self.loop_quota(lp);
        let stop = lp.due_stop(quota);
        let id = lp.id.clone();
        let decided = self.loop_update(&id, |saved| {
            if saved.current.is_some() || saved.state != LoopState::Running {
                return Err(conflict("moved on"));
            }
            if saved.quota_base.is_none() {
                saved.quota_base = quota;
            }
            if let Some((state, reason)) = stop.clone() {
                saved.state = state;
                saved.stop_reason = Some(reason);
                saved.finished_at = Some(Utc::now());
            }
            Ok(())
        });
        if let Ok(saved) = decided
            && saved.state == LoopState::Running
        {
            self.loop_begin(&saved);
        }
    }

    /// Start iteration `lp.next_n()`: cut the loop's worktree the first
    /// time, then a fresh session with the iteration's prompt.
    fn loop_begin(self: &Arc<Self>, lp: &Loop) {
        let n = lp.next_n();
        let mut worktree = lp.worktree.clone();
        let started = (|| -> Result<Current, String> {
            if worktree.is_none() && crate::state::is_git_root(&lp.folder) {
                let plan = crate::git::plan(
                    &lp.folder,
                    &format!("loop-{}", lp.name),
                    &self.tunables().worktree_branch_prefix,
                    None,
                )?;
                worktree = Some(crate::git::create(&lp.folder, &plan)?);
            }
            let dir = worktree
                .as_ref()
                .map_or(lp.folder.clone(), |w| w.path.clone());
            if lp.kind == crate::agent::SessionKind::Claude {
                claude_trust(self.options.claude_config_dir.as_deref(), &lp.folder, &dir)?;
            }
            let base = worktree.as_ref().and_then(|_| head(&dir));
            let note = lp.note.clone();
            let name = self.unique_session_name(&format!("{}-it{n}", lp.name));
            let mut labels = crate::labels::Labels::new();
            labels.insert("loop".into(), lp.name.clone());
            let request = super::CreateSession {
                workspace_id: lp.workspace_id.clone(),
                repo: Some(lp.folder.clone()),
                name: Some(name.clone()),
                kind: lp.kind,
                prompt: Some(crate::loops::prompt(lp, n, note.as_deref())),
                launch: lp.launch.clone(),
                account: lp.account.clone(),
                shared_worktree: worktree.clone(),
                labels,
                ..Default::default()
            };
            let view = self.create_session(request).map_err(|e| e.to_string())?;
            Ok(Current {
                n,
                session: view.record.id.clone(),
                session_name: name,
                phase: Phase::Working,
                started_at: Utc::now(),
                base,
                note,
                cut: None,
            })
        })();
        let session = started.as_ref().ok().map(|c| c.session.clone());
        let id = lp.id.clone();
        let saved = self.loop_update(&id, |saved| {
            // Stopped, paused, or begun elsewhere while the session spawned.
            if saved.current.is_some() || saved.state != LoopState::Running {
                return Err(conflict("moved on"));
            }
            // A cut worktree is the loop's even when its session failed.
            if worktree.is_some() {
                saved.worktree = worktree;
            }
            match started {
                Ok(current) => {
                    saved.note = None;
                    saved.current = Some(current);
                }
                Err(e) => {
                    let cur = Current {
                        n,
                        session: String::new(),
                        session_name: String::new(),
                        phase: Phase::Working,
                        started_at: Utc::now(),
                        base: None,
                        note: saved.note.clone(),
                        cut: None,
                    };
                    saved.iterations.push(failed_row(
                        saved,
                        &cur,
                        &format!("its session did not start: {e}"),
                    ));
                    saved.stall += 1;
                    // Every iteration would stop on the same dialog.
                    if e.starts_with(UNTRUSTED) {
                        saved.state = LoopState::Stopped;
                        saved.stop_reason = Some(e);
                        saved.finished_at = Some(Utc::now());
                    }
                }
            }
            Ok(())
        });
        if saved.is_err()
            && let Some(session) = session
        {
            // No loop owns it: never leave an agent working unattended.
            let _ = self.kill_session(&session);
        }
    }

    /// A working iteration: on to checking once its session's turn ended,
    /// it exited, or its time ran out.
    fn loop_watch(self: &Arc<Self>, lp: &Loop, cur: &Current) {
        let record = self.store().session(&cur.session).ok().cloned();
        let snap = self.telemetry().snapshot(&cur.session);
        let ended = match &record {
            None => Some("its session was removed".to_owned()),
            Some(r) if matches!(r.state, SessionState::Exited { .. }) => {
                let turned = snap.as_ref().is_some_and(|s| s.turns > 0);
                (!turned).then(|| "its session exited before a turn ended".to_owned())
            }
            _ => None,
        };
        let exited = record
            .as_ref()
            .is_some_and(|r| matches!(r.state, SessionState::Exited { .. }));
        let finished = snap.as_ref().is_some_and(|s| {
            s.turns > 0 && matches!(s.status.as_str(), "done" | "asking" | "failed")
        });
        let late =
            Utc::now() - cur.started_at > chrono::Duration::minutes(i64::from(lp.stops.minutes));
        // A dialog waiting on a person: no one is watching an iteration.
        let stuck = self.agent_status(&cur.session).filter(|v| {
            v.state == crate::status::State::Blocked && Utc::now() - v.since > BLOCKED_GRACE
        });
        let cut = if let Some(why) = ended {
            Some(why)
        } else if let Some(view) = stuck {
            Some(format!(
                "blocked on a dialog no one answers: {}",
                view.detail.as_deref().unwrap_or("a prompt")
            ))
        } else if finished || exited {
            None
        } else if late {
            Some(format!("timed out after {} min", lp.stops.minutes))
        } else {
            return;
        };
        let n = cur.n;
        let moved = self.loop_update(&lp.id, |saved| match saved.current.as_mut() {
            Some(c) if c.n == n && c.phase == Phase::Working => {
                c.phase = Phase::Checking;
                c.cut = cut;
                Ok(())
            }
            _ => Err(conflict("moved on")),
        });
        if moved.is_ok() {
            self.loop_check(&lp.id, n);
        }
    }

    /// Run iteration `n`'s oracle on a thread, once.
    fn loop_check(self: &Arc<Self>, id: &str, n: u32) {
        let key = format!("{id}/{n}");
        {
            let mut checking = self
                .loop_runtime()
                .checking
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !checking.insert(key.clone()) {
                return;
            }
        }
        let weak = Arc::downgrade(self);
        let owned = id.to_owned();
        let held = key.clone();
        let spawned = std::thread::Builder::new()
            .name("hub-loop-check".into())
            .spawn(move || {
                if let Some(hub) = weak.upgrade() {
                    hub.loop_finish(&owned, n);
                    hub.loop_runtime()
                        .checking
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&held);
                }
            });
        if spawned.is_err() {
            self.loop_runtime()
                .checking
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
        }
    }

    /// End iteration `n`: end its session, commit what it left, run the
    /// oracle, keep or revert, and write its ledger row.
    fn loop_finish(&self, id: &str, n: u32) {
        let Ok(lp) = self.loop_named(id) else { return };
        let Some(cur) = lp
            .current
            .clone()
            .filter(|c| c.n == n && c.phase == Phase::Checking)
        else {
            return;
        };
        if self
            .live_session(&cur.session)
            .is_some_and(|s| s.exit_info().is_none())
        {
            let _ = self.kill_session(&cur.session);
            // Its last writes land before the commit: wait out the kill.
            let deadline = std::time::Instant::now() + EXIT_WAIT;
            while std::time::Instant::now() < deadline
                && self
                    .live_session(&cur.session)
                    .is_some_and(|s| s.exit_info().is_none())
            {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let dir = lp.dir().to_path_buf();
        let git = lp.worktree.is_some();
        let mut changed = Vec::new();
        if git {
            commit_all(&dir, &format!("loop {}: iteration {n}", lp.name));
            if let Some(base) = &cur.base {
                changed = git_lines(&dir, &["diff", "--name-only", "-z", base, "HEAD"]);
            }
        }
        let out_dir = self.options.state_dir.join(LOOPS_DIR).join(&lp.id);
        let _ = std::fs::create_dir_all(&out_dir);
        let env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !k.starts_with("FLYWHEEL_HUB_") && !k.starts_with("FW_HUB_"))
            .collect();
        let results: Vec<CheckResult> = lp
            .oracle
            .checks
            .iter()
            .map(|check| {
                let out = out_dir.join(format!("{}.out", check.id));
                let run = crate::check::run(
                    &check.command,
                    &dir,
                    &env,
                    &out,
                    Duration::from_secs(u64::from(lp.stops.check_secs)),
                );
                let _ = std::fs::remove_file(&out);
                CheckResult {
                    id: check.id.clone(),
                    passed: run.passed(),
                    status: run.status(),
                    output: crate::loops::tail(&run.output, crate::loops::CHECK_TAIL_BYTES)
                        .to_owned(),
                    took_ms: run.took_ms,
                }
            })
            .collect();
        let total = u32::try_from(lp.oracle.deliverables()).unwrap_or(u32::MAX);
        let delivered = crate::loops::delivered(&lp.oracle, &results);
        let touched = crate::loops::touched_oracle(&lp.oracle, &changed);
        // A cut-short iteration is judged on what it left, like any other.
        let (outcome, mut why) =
            crate::loops::judge(lp.best, delivered, total, touched.as_deref(), git);
        if let Some(cut) = &cur.cut {
            why = format!("{why}; its session's work was cut short: {cut}");
        }
        let mut commit = None;
        if git {
            match (outcome, &cur.base) {
                (Outcome::Kept, _) => commit = head(&dir),
                (_, Some(base)) => {
                    let _ = git_status(&dir, &["reset", "-q", "--hard", base]);
                    let _ = git_status(&dir, &["clean", "-q", "-fd"]);
                }
                (_, None) => {}
            }
        }
        let mut events = Vec::new();
        loop {
            let after = events
                .last()
                .map_or(0, |e: &crate::telemetry::event::Event| e.seq);
            let page = self
                .telemetry()
                .events(None, &cur.session, after, EVENTS_PAGE, false)
                .unwrap_or_default();
            let more = page.len() >= EVENTS_PAGE;
            events.extend(page);
            if !more {
                break;
            }
        }
        let mut ending = None;
        let mut calls = Vec::new();
        for event in &events {
            match &event.what {
                // Its subagents' calls are its work too.
                crate::telemetry::event::What::ToolStarted { name, summary, .. } => {
                    calls.push((name.as_str(), summary.as_deref()));
                }
                crate::telemetry::event::What::TurnFinished {
                    ending: Some(e), ..
                } => {
                    ending = Some(e.clone());
                }
                _ => {}
            }
        }
        let receipts = crate::loops::receipts(calls);
        let snap = self.telemetry().snapshot(&cur.session);
        let row = Iteration {
            n,
            session: cur.session.clone(),
            session_name: cur.session_name.clone(),
            started_at: cur.started_at,
            finished_at: Utc::now(),
            outcome,
            why,
            oracle_version: lp.oracle.version,
            results,
            delivered,
            commit,
            changed,
            cost_usd: snap.and_then(|s| s.usage).and_then(|u| u.cost_usd),
            quota_pct: self.loop_quota(&lp),
            receipts,
            note: cur.note.clone(),
            ending,
        };
        let _ = self.loop_update(&lp.id, move |saved| {
            if saved.current.as_ref().is_none_or(|c| c.n != n) {
                return Err(conflict("moved on"));
            }
            if row.outcome == Outcome::Kept {
                saved.best = row.delivered;
                saved.stall = 0;
            } else {
                saved.stall += 1;
            }
            saved.iterations.push(row);
            saved.current = None;
            Ok(())
        });
    }

    /// Start the driver's thread (once per hub, with the queues).
    pub(crate) fn start_loops(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("hub-loops".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(TICK);
                    let Some(hub) = weak.upgrade() else { break };
                    if hub.queue_runtime().is_stopped() {
                        break;
                    }
                    // Frozen for a live handoff: the next hub goes on.
                    if !hub.queue_runtime().is_paused() {
                        hub.loops_tick();
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("fw hub: loops are off: cannot start their thread: {e}");
        }
    }
}

/// The ledger row of an iteration that came to no result.
fn failed_row(lp: &Loop, cur: &Current, why: &str) -> Iteration {
    Iteration {
        n: cur.n,
        session: cur.session.clone(),
        session_name: cur.session_name.clone(),
        started_at: cur.started_at,
        finished_at: Utc::now(),
        outcome: Outcome::Failed,
        why: why.to_owned(),
        oracle_version: lp.oracle.version,
        results: Vec::new(),
        delivered: 0,
        commit: None,
        changed: Vec::new(),
        cost_usd: None,
        quota_pct: None,
        receipts: crate::loops::Receipts::default(),
        note: cur.note.clone(),
        ending: None,
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(COMMITTER)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
}

fn git_status(dir: &Path, args: &[&str]) -> bool {
    git(dir, args).is_some_and(|o| o.status.success())
}

fn git_lines(dir: &Path, args: &[&str]) -> Vec<String> {
    git(dir, args)
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The start of a session error that stops the loop: Claude Code would
/// open every iteration on its folder-trust dialog.
const UNTRUSTED: &str = "untrusted folder";

/// Make sure Claude Code opens `dir` (the loop's worktree of `folder`)
/// without its trust dialog, which no one answers in a loop: the
/// operator's trust of `folder` (or a folder above it) is carried to the
/// worktree, as accepting the dialog there would. An untrusted folder is
/// an [`UNTRUSTED`] error. Claude's global config sits beside its config
/// dir (`~/.claude.json` for `~/.claude`, else
/// `$CLAUDE_CONFIG_DIR/.claude.json`); unreadable: not judged.
fn claude_trust(config_dir: Option<&Path>, folder: &Path, dir: &Path) -> Result<(), String> {
    let Some(config_dir) = config_dir else {
        return Ok(());
    };
    let path = match (config_dir.file_name(), config_dir.parent()) {
        (Some(name), Some(home)) if name == ".claude" => home.join(".claude.json"),
        _ => config_dir.join(".claude.json"),
    };
    let Some(mut config) = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    else {
        return Ok(());
    };
    if !crate::loops::claude_trusts(&config, folder) {
        return Err(format!(
            "{UNTRUSTED}: Claude Code has not trusted {} (accept its trust dialog once in a \
             session there, then start the loop)",
            folder.display()
        ));
    }
    let Some(key) = dir.to_str() else {
        return Ok(());
    };
    if !crate::loops::trust_in_claude(&mut config, key) {
        return Ok(());
    }
    // Beside it, then renamed over it: Claude reads a whole file or the old one.
    let text = serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.fw-hub-{}", std::process::id()));
    let written = std::fs::write(&tmp, text)
        .and_then(|()| {
            let mode = std::fs::metadata(&path)?.permissions();
            std::fs::set_permissions(&tmp, mode)
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "trusting {} in {}: {e}",
            dir.display(),
            path.display()
        ));
    }
    Ok(())
}

/// The root of the git repo holding `dir`, if any.
fn toplevel(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
}

fn head(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "HEAD"])
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
}

/// Commit everything in `dir` (nothing to commit: no commit).
fn commit_all(dir: &Path, message: &str) {
    if !git_status(dir, &["add", "-A"]) {
        return;
    }
    if git_status(dir, &["diff", "--cached", "--quiet"]) {
        return;
    }
    let _ = git_status(dir, &["commit", "-q", "--no-verify", "-m", message]);
}
