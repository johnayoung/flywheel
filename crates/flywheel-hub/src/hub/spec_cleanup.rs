//! The spec flow closes what it starts. Every build tick works out, from
//! the stored state alone (the spec, its tasks and draft reviews, whether
//! each recorded session still exists, `git worktree list` in the spec's
//! folder), which sessions, worktrees, and branches the flow started are
//! done with, and ends or removes them. Nothing is queued: a hub that was
//! down, or a spec finished before this existed, is looked at the same way
//! on the next tick. A hub that is stopping starts none of it.
//!
//! - Ending a session reuses the hub's end at rest (the close checks, the
//!   same as idle close) for a task that landed, a draft review that
//!   reported or was superseded, and a spec that reads built or withdrawn:
//!   a session mid-turn is not cut off, it is ended once at rest. A builder
//!   or branch reviewer of a task that stopped or was withdrawn is hung up,
//!   as Withdraw does.
//! - A worktree goes only when it is clean (no uncommitted or untracked
//!   file); a branch goes only when `git cherry` finds its patch on the
//!   folder's branch (fw land may rebase, so its commits there are copies).
//!   A stopped builder's worktree and branch are always kept.
//! - Why an item stays is kept in the spec's leftovers (written on change).

use super::{Hub, HubEvent};
use crate::close::{CloseChoices, SessionChoice, WorktreeChoice};
use crate::git;
use crate::specs::build::{self, SpecTask};
use crate::specs::cleanup::{self as left, Leftover};
use crate::specs::review::{self, DraftReview};
use crate::specs::{Spec, SpecState};
use crate::state::{SessionRecord, SessionState};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

/// The spec's own session.
pub const ROLE_SPEC: &str = "spec";
/// A draft's reviewer.
pub const ROLE_DRAFT: &str = "draft_reviewer";

/// What a flow session is due.
enum Due {
    /// Not done: why.
    Working(String),
    /// Done: end it at rest (waiting for it to rest), then remove its record
    /// (and its worktree when `remove_worktree`).
    End { remove_worktree: bool },
    /// Stopped or withdrawn: hang it up, then remove its record (and its
    /// worktree, when clean, when `remove_worktree`).
    HangUp { remove_worktree: bool },
}

/// A session the flow started.
struct Flow {
    id: String,
    role: String,
    task: Option<String>,
    due: Due,
}

/// What may be done with the worktree and branch of a role and task.
struct Disposition {
    remove_worktree: bool,
    delete_branch: bool,
    /// Why they stay, when they do.
    why: String,
}

impl Disposition {
    fn keep(why: impl Into<String>) -> Self {
        Self {
            remove_worktree: false,
            delete_branch: false,
            why: why.into(),
        }
    }

    fn remove() -> Self {
        Self {
            remove_worktree: true,
            delete_branch: true,
            why: String::new(),
        }
    }
}

/// What the cleanup reads of one spec.
struct Ctx {
    spec: Spec,
    tasks: Vec<SpecTask>,
    reviews: Vec<DraftReview>,
    /// The newest draft version.
    latest: Option<i64>,
    /// Sessions of specs not yet built or withdrawn.
    open: HashSet<String>,
}

impl Ctx {
    fn finished(&self) -> bool {
        self.spec.state == SpecState::Withdrawn
            || (self.spec.state == SpecState::Approved && self.spec.landed_at.is_some())
    }

    fn task(&self, id: &str) -> Option<&SpecTask> {
        self.tasks.iter().find(|t| t.task_id == id)
    }

    fn draft_over(&self, r: &DraftReview) -> bool {
        r.state == review::DONE
            || r.state == review::SUPERSEDED
            || r.state == review::NONE
            || self.latest.is_some_and(|l| r.version < l)
    }

    fn draft_of(&self, task: &str) -> Option<&DraftReview> {
        let version: i64 = task.strip_prefix('v')?.parse().ok()?;
        self.reviews.iter().find(|r| r.version == version)
    }

    /// What may be done with the worktree and branch `role` and `task`
    /// started.
    fn disposition(&self, role: &str, task: Option<&str>) -> Disposition {
        match (role, task) {
            (build::BUILDER, Some(id)) => match self.task(id) {
                Some(t) if t.state == build::LANDED => Disposition::remove(),
                Some(t) => Disposition::keep(format!(
                    "kept unfinished work: task {id} is {}; its commits and files stay for you",
                    t.state
                )),
                None => Disposition::keep(format!("task {id} is gone: kept as it is")),
            },
            (build::REVIEWER, Some(id)) => match self.task(id) {
                Some(t)
                    if [build::LANDED, build::STOPPED, build::WITHDRAWN]
                        .contains(&t.state.as_str()) =>
                {
                    Disposition::remove()
                }
                Some(_) => Disposition::keep(format!("still working: reviewing task {id}")),
                None => Disposition::keep(format!("task {id} is gone: kept as it is")),
            },
            (ROLE_DRAFT, Some(task)) => match self.draft_of(task) {
                Some(r) if self.draft_over(r) => Disposition::remove(),
                _ => Disposition::keep(format!("still working: reviewing draft {task}")),
            },
            _ => Disposition::keep("kept as it is"),
        }
    }

    /// What the builder or reviewer `session` of `task` is due.
    fn task_due(&self, role: &str, task: &str, session: &str) -> Due {
        let Some(t) = self.task(task) else {
            return Due::Working(format!("task {task} is gone"));
        };
        let reviewer = role == build::REVIEWER;
        let current = if reviewer {
            t.reviewer_id.as_deref() == Some(session)
        } else {
            t.session_id.as_deref() == Some(session)
        };
        if !current {
            // A session a Retry left behind.
            return Due::HangUp {
                remove_worktree: reviewer,
            };
        }
        match t.state.as_str() {
            build::LANDED => Due::End {
                remove_worktree: true,
            },
            build::STOPPED | build::WITHDRAWN => Due::HangUp {
                remove_worktree: reviewer,
            },
            state => Due::Working(format!(
                "still working: {role} of task {task} ({})",
                state.replace('_', " ")
            )),
        }
    }
}

impl Hub {
    /// The build tick's look at every spec in the store.
    pub(super) fn spec_cleanup_tick(self: &Arc<Self>) {
        if self.stopping() {
            return;
        }
        let now = crate::telemetry::now_ms();
        let Ok(specs) = self.specs.spec_rows() else {
            return;
        };
        let open: HashSet<String> = self
            .specs
            .open_spec_sessions()
            .unwrap_or_default()
            .into_iter()
            .collect();
        for spec in specs {
            if self.stopping() {
                return;
            }
            let (Ok(tasks), Ok(reviews)) = (
                self.specs.tasks(&spec.id),
                self.specs.draft_reviews(&spec.id),
            ) else {
                continue;
            };
            let latest = reviews.iter().map(|r| r.version).max();
            let ctx = Ctx {
                spec,
                tasks,
                reviews,
                latest,
                open: open.clone(),
            };
            self.cleanup_spec(&ctx, now);
        }
    }

    fn cleanup_spec(self: &Arc<Self>, ctx: &Ctx, now: i64) {
        let flows = self.flows_of(ctx);
        let mut live_branches: HashSet<String> = HashSet::new();
        let mut seen: HashSet<String> = HashSet::new();
        for f in &flows {
            if self.stopping() {
                return;
            }
            self.flow_step(ctx, f, now, &mut live_branches, &mut seen);
        }
        // Session rows of sessions that are gone.
        for row in self.specs.leftovers(&ctx.spec.id).unwrap_or_default() {
            if row.kind == left::SESSION && !seen.contains(&row.item) {
                self.drop_leftover(&ctx.spec.id, &row.item, left::SESSION);
            }
        }
        if self.stopping() {
            return;
        }
        self.sweep_branches(ctx, &live_branches, now);
    }

    /// Every session the flow started for the spec, with what it is due.
    fn flows_of(&self, ctx: &Ctx) -> Vec<Flow> {
        let mut out: Vec<Flow> = Vec::new();
        let add = |out: &mut Vec<Flow>, flow: Flow| {
            if !out.iter().any(|f| f.id == flow.id) {
                out.push(flow);
            }
        };
        if let Some(sid) = ctx.spec.session_id.as_deref() {
            let due = if ctx.finished() && !ctx.open.contains(sid) {
                Due::End {
                    remove_worktree: false,
                }
            } else {
                Due::Working("the spec is open".into())
            };
            add(
                &mut out,
                Flow {
                    id: sid.to_owned(),
                    role: ROLE_SPEC.into(),
                    task: None,
                    due,
                },
            );
        }
        for r in &ctx.reviews {
            let Some(sid) = r.session_id.as_deref() else {
                continue;
            };
            let task = format!("v{}", r.version);
            let due = if ctx.draft_over(r) {
                Due::End {
                    remove_worktree: true,
                }
            } else {
                Due::Working(format!("still working: reviewing draft {task}"))
            };
            add(
                &mut out,
                Flow {
                    id: sid.to_owned(),
                    role: ROLE_DRAFT.into(),
                    task: Some(task),
                    due,
                },
            );
        }
        let mut sessions = self.specs.build_sessions(&ctx.spec.id).unwrap_or_default();
        for t in &ctx.tasks {
            if let Some(sid) = &t.session_id {
                sessions.push((sid.clone(), t.task_id.clone(), build::BUILDER.into()));
            }
            if let Some(sid) = &t.reviewer_id {
                sessions.push((sid.clone(), t.task_id.clone(), build::REVIEWER.into()));
            }
        }
        for (sid, task, role) in sessions {
            let due = ctx.task_due(&role, &task, &sid);
            add(
                &mut out,
                Flow {
                    id: sid,
                    role,
                    task: Some(task),
                    due,
                },
            );
        }
        out
    }

    fn flow_step(
        self: &Arc<Self>,
        ctx: &Ctx,
        f: &Flow,
        now: i64,
        live_branches: &mut HashSet<String>,
        seen: &mut HashSet<String>,
    ) {
        let spec = ctx.spec.id.as_str();
        let Some(record) = self.store().session(&f.id).ok().cloned() else {
            return;
        };
        seen.insert(f.id.clone());
        live_branches.extend(record.worktree.as_ref().map(|w| w.branch.clone()));
        let say = |reason: &str| self.note_flow(ctx, f, &record, reason, now);
        let (remove_worktree, hang_up) = match &f.due {
            Due::Working(why) => return say(why),
            Due::End { remove_worktree } => (*remove_worktree, false),
            Due::HangUp { remove_worktree } => (*remove_worktree, true),
        };
        // The branch and worktree are known before the session goes, so the
        // sweep can finish what the close leaves (a builder that never
        // reported has no branch on its task).
        if record.ending.is_some() {
            return say("ending: its work is closed once it has ended");
        }
        if !remove_worktree {
            let disp = ctx.disposition(&f.role, f.task.as_deref());
            say(&disp.why);
        }
        match &record.state {
            SessionState::Running if hang_up => {
                say("being hung up");
                self.stop_session(&f.id);
            }
            SessionState::Running => {
                if !self.leases_of(&f.id).leases.is_empty() {
                    return say("waiting to rest: it holds a lease");
                }
                if let Err(why) = self.at_rest(&record, true) {
                    return say(&format!("waiting to rest: {why}"));
                }
                let choices = CloseChoices {
                    worktree: if remove_worktree && record.worktree.is_some() {
                        WorktreeChoice::Remove
                    } else {
                        WorktreeChoice::Keep
                    },
                    session: Some(SessionChoice::Remove),
                    ..Default::default()
                };
                match self.begin_flow_end(&record, Some(choices)) {
                    Ok(()) => say("ending: its work is closed once it has ended"),
                    Err(e) => say(&format!("not ended yet: {e}")),
                }
            }
            // Its agent is gone: nothing to wait for.
            _ => {
                if let Some(w) = record.worktree.as_ref().filter(|_| remove_worktree) {
                    if hang_up {
                        // Its branch stays: it may point at work not landed
                        // (the sweep decides).
                        if let Err(why) = remove_clean_worktree(&ctx.spec.folder, &w.path) {
                            say(&format!("kept: {why}"));
                        }
                    } else {
                        // The close's own checks: clean, and no other session
                        // there.
                        let choices = CloseChoices {
                            worktree: WorktreeChoice::Remove,
                            ..Default::default()
                        };
                        self.apply_close(&record, &choices, &crate::state::new_id());
                    }
                }
                match self.remove_session(&f.id) {
                    Ok(()) => {
                        self.drop_leftover(spec, &f.id, left::SESSION);
                        seen.remove(&f.id);
                    }
                    Err(e) => say(&format!("not removed: {e}")),
                }
            }
        }
    }

    /// Record `reason` for `f`'s session and for the branch and worktree it
    /// works on.
    fn note_flow(&self, ctx: &Ctx, f: &Flow, record: &SessionRecord, reason: &str, now: i64) {
        let row = |kind: &str, item: String, branch: Option<String>| Leftover {
            spec_id: ctx.spec.id.clone(),
            item,
            kind: kind.into(),
            role: f.role.clone(),
            task: f.task.clone(),
            branch,
            reason: reason.to_owned(),
            at: now,
        };
        let branch = record.worktree.as_ref().map(|w| w.branch.clone());
        self.set_leftover(&row(left::SESSION, f.id.clone(), branch.clone()));
        if let Some(w) = record.worktree.as_ref() {
            self.set_leftover(&row(left::BRANCH, w.branch.clone(), branch.clone()));
            self.set_leftover(&row(
                left::WORKTREE,
                w.path.to_string_lossy().into_owned(),
                branch,
            ));
        }
    }

    fn set_leftover(&self, row: &Leftover) {
        match self.specs.set_leftover(row) {
            Ok(true) => self.emit(HubEvent::Spec {
                id: row.spec_id.clone(),
            }),
            Ok(false) => {}
            Err(e) => eprintln!("fw hub: spec {}: keeping a leftover: {e:?}", row.spec_id),
        }
    }

    fn drop_leftover(&self, spec: &str, item: &str, kind: &str) {
        if matches!(self.specs.clear_leftover(spec, item, kind), Ok(true)) {
            self.emit(HubEvent::Spec {
                id: spec.to_owned(),
            });
        }
    }

    /// Worktrees and branches whose session is gone: remove what is safe,
    /// keep and explain the rest.
    fn sweep_branches(&self, ctx: &Ctx, live: &HashSet<String>, now: i64) {
        let spec = ctx.spec.id.as_str();
        let folder = ctx.spec.folder.as_path();
        // Once per run, every task's builder branch is known to the sweep (a
        // builder whose record went before this ran has no row).
        if self.builds.sweep_once(spec) {
            for t in &ctx.tasks {
                if let Some(branch) = t.branch.as_deref() {
                    let known = self
                        .specs
                        .leftovers(spec)
                        .unwrap_or_default()
                        .iter()
                        .any(|r| r.kind == left::BRANCH && r.item == branch);
                    if !known {
                        self.set_leftover(&Leftover {
                            spec_id: spec.to_owned(),
                            item: branch.to_owned(),
                            kind: left::BRANCH.into(),
                            role: build::BUILDER.into(),
                            task: Some(t.task_id.clone()),
                            branch: Some(branch.to_owned()),
                            reason: "checking".into(),
                            at: now,
                        });
                    }
                }
            }
        }
        let rows = self.specs.leftovers(spec).unwrap_or_default();
        if !rows.iter().any(|r| r.kind == left::BRANCH) {
            return;
        }
        let Ok(worktrees) = git::linked_worktrees(folder) else {
            return;
        };
        let current = git::git_answer(folder, &["symbolic-ref", "--short", "HEAD"])
            .ok()
            .filter(|(ok, _)| *ok)
            .map(|(_, b)| b);
        for row in rows.iter().filter(|r| r.kind == left::BRANCH) {
            if self.stopping() {
                return;
            }
            let branch = row.item.as_str();
            let exists = matches!(
                git::git_answer(
                    folder,
                    &[
                        "show-ref",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}")
                    ]
                ),
                Ok((true, _))
            );
            if !exists || current.as_deref() == Some(branch) {
                // Gone (removed by hand, or deleted by the close).
                self.drop_leftover(spec, branch, left::BRANCH);
                self.drop_branch_worktrees(spec, branch);
                continue;
            }
            if live.contains(branch) {
                continue;
            }
            let disp = ctx.disposition(&row.role, row.task.as_deref());
            let keep_row = |kind: &str, item: &str, reason: &str| {
                self.set_leftover(&Leftover {
                    spec_id: spec.to_owned(),
                    item: item.to_owned(),
                    kind: kind.into(),
                    role: row.role.clone(),
                    task: row.task.clone(),
                    branch: Some(branch.to_owned()),
                    reason: reason.to_owned(),
                    at: now,
                });
            };
            let here = worktrees
                .iter()
                .find(|w| w.branch.as_deref() == Some(branch));
            if let Some(w) = here {
                let path = w.path.to_string_lossy().into_owned();
                if !disp.remove_worktree {
                    keep_row(left::WORKTREE, &path, &disp.why);
                    keep_row(left::BRANCH, branch, &disp.why);
                    continue;
                }
                if let Err(why) = remove_clean_worktree(folder, &w.path) {
                    keep_row(left::WORKTREE, &path, &format!("kept: {why}"));
                    keep_row(left::BRANCH, branch, &format!("kept: {why}"));
                    continue;
                }
                self.drop_leftover(spec, &path, left::WORKTREE);
            } else {
                self.drop_branch_worktrees(spec, branch);
            }
            if !disp.delete_branch {
                keep_row(left::BRANCH, branch, &disp.why);
                continue;
            }
            match unlanded_commits(folder, branch) {
                Ok(0) => {
                    if git::delete_branch(folder, branch) {
                        self.drop_leftover(spec, branch, left::BRANCH);
                    } else {
                        keep_row(left::BRANCH, branch, "kept: git would not delete it");
                    }
                }
                Ok(n) => keep_row(
                    left::BRANCH,
                    branch,
                    &format!(
                        "kept unfinished work: {n} commit(s) whose patch is not on {}",
                        current.as_deref().unwrap_or("the spec folder's branch")
                    ),
                ),
                Err(why) => keep_row(left::BRANCH, branch, &format!("kept: {why}")),
            }
        }
    }

    /// Drop the worktree rows of `branch`.
    fn drop_branch_worktrees(&self, spec: &str, branch: &str) {
        for row in self.specs.leftovers(spec).unwrap_or_default() {
            if row.kind == left::WORKTREE && row.branch.as_deref() == Some(branch) {
                self.drop_leftover(spec, &row.item, left::WORKTREE);
            }
        }
    }
}

/// Commits of `branch` whose patch the folder's checked-out branch lacks
/// (`git cherry`; fw land may rebase, so its commits there are copies).
fn unlanded_commits(folder: &Path, branch: &str) -> Result<usize, String> {
    match git::git_answer(folder, &["cherry", "HEAD", &format!("refs/heads/{branch}")])? {
        (true, out) => Ok(out.lines().filter(|l| l.starts_with('+')).count()),
        (false, _) => Err("git cherry found nothing to compare".into()),
    }
}

/// Remove the worktree at `path` (never forced): refused with the reason
/// while it holds uncommitted or untracked files.
fn remove_clean_worktree(folder: &Path, path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        git::git_answer(folder, &["worktree", "prune"])?;
        return Ok(());
    }
    let status = git::status(path, None)?;
    if status.dirty + status.untracked > 0 {
        return Err(format!(
            "{} has {} uncommitted change(s) and {} untracked file(s)",
            path.display(),
            status.dirty,
            status.untracked
        ));
    }
    git::git_answer(folder, &["worktree", "remove", &path.to_string_lossy()])
        .map(|_| ())
        .map_err(|e| format!("git worktree remove failed: {e}"))
}
