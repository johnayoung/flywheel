use super::specs::BUILD_LOCK;
use super::{Hub, HubEvent};
use crate::close::{CloseChoices, SessionChoice, WorktreeChoice};
use crate::git;
use crate::specs::build::{self, SpecTask, TaskState};
use crate::specs::cleanup::{self as left, Leftover};
use crate::specs::review::{self, DraftReview};
use crate::specs::{Spec, SpecState};
use crate::state::{SessionRecord, SessionState};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, PoisonError};

pub const ROLE_SPEC: &str = "spec";
pub const ROLE_DRAFT: &str = "draft_reviewer";

enum Due {
    Working(String),
    End { remove_worktree: bool },
    HangUp { remove_worktree: bool },
}

enum Sweep {
    Gone,
    Kept { removable: bool },
}

struct Flow {
    id: String,
    role: String,
    task: Option<String>,
    due: Due,
}

struct Disposition {
    remove_worktree: bool,
    delete_branch: bool,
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

struct Ctx {
    spec: Spec,
    tasks: Vec<SpecTask>,
    reviews: Vec<DraftReview>,
    latest: Option<i64>,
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

    fn disposition(&self, role: &str, task: Option<&str>) -> Disposition {
        match (role, task) {
            (build::BUILDER, Some(id)) => match self.task(id) {
                Some(t) if t.state == TaskState::Landed => Disposition::remove(),
                Some(t) => Disposition::keep(format!(
                    "kept unfinished work: task {id} is {}; its commits and files stay for you",
                    t.state
                )),
                None => Disposition::keep(format!("task {id} is gone: kept as it is")),
            },
            (build::REVIEWER, Some(id)) => match self.task(id) {
                Some(t)
                    if [TaskState::Landed, TaskState::Stopped, TaskState::Withdrawn]
                        .contains(&t.state) =>
                {
                    Disposition::remove()
                }
                Some(_) => {
                    Disposition::keep(format!("{}: reviewing task {id}", left::STILL_WORKING))
                }
                None => Disposition::keep(format!("task {id} is gone: kept as it is")),
            },
            (ROLE_DRAFT, Some(task)) => match self.draft_of(task) {
                Some(r) if self.draft_over(r) => Disposition::remove(),
                _ => Disposition::keep(format!("{}: reviewing draft {task}", left::STILL_WORKING)),
            },
            _ => Disposition::keep("kept as it is"),
        }
    }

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
            return Due::HangUp {
                remove_worktree: reviewer,
            };
        }
        match t.state {
            TaskState::Landed => Due::End {
                remove_worktree: true,
            },
            TaskState::Stopped | TaskState::Withdrawn => Due::HangUp {
                remove_worktree: reviewer,
            },
            state => Due::Working(format!(
                "{}: {role} of task {task} ({})",
                left::STILL_WORKING,
                state.as_str().replace('_', " ")
            )),
        }
    }
}

impl Hub {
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
            let read = {
                let _one = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
                let (Ok(spec), Ok(tasks), Ok(reviews)) = (
                    self.specs.get(&spec.id).map(|r| r.spec),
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
                let flows = self.flows_of(&ctx);
                (ctx, flows)
            };
            self.cleanup_spec(&read.0, read.1, now);
        }
    }

    fn cleanup_spec(self: &Arc<Self>, ctx: &Ctx, flows: Vec<Flow>, now: i64) {
        let mut live_branches: HashSet<String> = HashSet::new();
        let mut seen: HashSet<String> = HashSet::new();
        for f in &flows {
            if self.stopping() {
                return;
            }
            self.flow_step(ctx, f, now, &mut live_branches, &mut seen);
        }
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
                Due::Working(left::SPEC_OPEN.into())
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
            let due = if r.state == review::DONE || r.state == review::NONE {
                Due::End {
                    remove_worktree: true,
                }
            } else if ctx.draft_over(r) {
                Due::HangUp {
                    remove_worktree: true,
                }
            } else {
                Due::Working(format!("{}: reviewing draft {task}", left::STILL_WORKING))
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
        if record.ending.is_some() {
            return say("ending: its work is closed once it has ended");
        }
        let keeps = ctx.disposition(&f.role, f.task.as_deref()).why;
        let running = record.state == SessionState::Running;
        let blocked = if running && !hang_up {
            self.end_blocked(&record)
        } else {
            None
        };
        let reason = match (&blocked, running, hang_up) {
            (Some(why), ..) => format!("waiting to rest: {why}"),
            (None, true, true) => "being hung up".to_owned(),
            (None, true, false) => "ending: its work is closed once it has ended".to_owned(),
            (None, false, _) if remove_worktree => {
                "closing: its worktree goes once it is clean".to_owned()
            }
            (None, false, _) => keeps,
        };
        say(&reason);
        if blocked.is_some() {
            return;
        }
        if running && hang_up {
            self.stop_session(&f.id);
        } else if running {
            let choices = CloseChoices {
                worktree: if remove_worktree && record.worktree.is_some() {
                    WorktreeChoice::Remove
                } else {
                    WorktreeChoice::Keep
                },
                session: Some(SessionChoice::Remove),
                ..Default::default()
            };
            if let Err(e) = self.begin_flow_end(&record, Some(choices)) {
                say(&format!("not ended yet: {e}"));
            }
        } else {
            if let Some(w) = record.worktree.as_ref().filter(|_| remove_worktree) {
                if hang_up {
                    let others = self.working_in(&w.path, &f.id);
                    if let Err(why) = remove_clean_worktree(&ctx.spec.folder, &w.path, &others) {
                        say(&format!("kept: {why}"));
                    }
                } else {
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

    fn end_blocked(&self, record: &SessionRecord) -> Option<String> {
        if !self.leases_of(&record.id).leases.is_empty() {
            return Some("it holds a lease".into());
        }
        let queued = self
            .store()
            .queue(&record.id)
            .is_some_and(|q| q.head().is_some());
        if queued {
            return Some("a message is queued for it".into());
        }
        let waits = self
            .store()
            .watches()
            .iter()
            .any(|w| w.owner == record.id && w.filter.children.is_none());
        if waits {
            return Some("it keeps a watch".into());
        }
        match self.at_rest(record, true) {
            Err(why) if why == crate::status::State::Asking.as_str() => {
                self.at_rest(record, false).err()
            }
            other => other.err(),
        }
    }

    fn working_in(&self, path: &Path, except: &str) -> Vec<String> {
        self.store()
            .sessions()
            .iter()
            .filter(|s| s.id != except && s.state == SessionState::Running)
            .filter(|s| {
                s.cwd.starts_with(path) || s.worktree.as_ref().is_some_and(|w| w.path == path)
            })
            .map(|s| s.name.clone())
            .collect()
    }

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

    fn sweep_branches(&self, ctx: &Ctx, live: &HashSet<String>, now: i64) {
        let spec = ctx.spec.id.as_str();
        let folder = ctx.spec.folder.as_path();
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
        let due: Vec<&Leftover> = rows
            .iter()
            .filter(|r| r.kind == left::BRANCH)
            .filter(|r| !live.contains(&r.item) && self.builds.look_due(spec, &r.item, now))
            .collect();
        if due.is_empty() {
            return;
        }
        let Ok(worktrees) = git::linked_worktrees(folder) else {
            return;
        };
        let current = git::git_answer(folder, &["symbolic-ref", "--short", "HEAD"])
            .ok()
            .filter(|(ok, _)| *ok)
            .map(|(_, b)| b);
        for row in due {
            if self.stopping() {
                return;
            }
            let branch = row.item.as_str();
            match self.sweep_one(ctx, row, &worktrees, current.as_deref(), now) {
                Sweep::Gone => self.builds.look_done(spec, branch),
                Sweep::Kept { removable } => {
                    self.builds.look_later(
                        spec,
                        branch,
                        now,
                        if removable { 15_000 } else { 60_000 },
                    );
                }
            }
        }
    }

    fn sweep_one(
        &self,
        ctx: &Ctx,
        row: &Leftover,
        worktrees: &[git::WorktreeEntry],
        current: Option<&str>,
        now: i64,
    ) -> Sweep {
        let spec = ctx.spec.id.as_str();
        let folder = ctx.spec.folder.as_path();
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
        if !exists || current == Some(branch) {
            self.drop_leftover(spec, branch, left::BRANCH);
            self.drop_branch_worktrees(spec, branch);
            return Sweep::Gone;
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
        let removable = disp.remove_worktree;
        let here = worktrees
            .iter()
            .find(|w| w.branch.as_deref() == Some(branch));
        if let Some(w) = here {
            let path = w.path.to_string_lossy().into_owned();
            if !disp.remove_worktree {
                keep_row(left::WORKTREE, &path, &disp.why);
                keep_row(left::BRANCH, branch, &disp.why);
                return Sweep::Kept { removable };
            }
            let others = self.working_in(&w.path, "");
            if let Err(why) = remove_clean_worktree(folder, &w.path, &others) {
                keep_row(left::WORKTREE, &path, &format!("kept: {why}"));
                keep_row(left::BRANCH, branch, &format!("kept: {why}"));
                return Sweep::Kept { removable };
            }
            self.drop_leftover(spec, &path, left::WORKTREE);
        } else {
            self.drop_branch_worktrees(spec, branch);
        }
        if !disp.delete_branch {
            keep_row(left::BRANCH, branch, &disp.why);
            return Sweep::Kept { removable };
        }
        match unlanded_commits(folder, branch) {
            Ok(0) => match git::try_delete_branch(folder, branch) {
                Ok(()) => {
                    self.drop_leftover(spec, branch, left::BRANCH);
                    return Sweep::Gone;
                }
                Err(why) => keep_row(
                    left::BRANCH,
                    branch,
                    &format!("kept: git would not delete it: {why}"),
                ),
            },
            Ok(n) => keep_row(
                left::BRANCH,
                branch,
                &format!(
                    "kept unfinished work: {n} commit(s) whose patch is not on {}",
                    current.unwrap_or("the spec folder's branch")
                ),
            ),
            Err(why) => keep_row(left::BRANCH, branch, &format!("kept: {why}")),
        }
        Sweep::Kept { removable }
    }

    fn drop_branch_worktrees(&self, spec: &str, branch: &str) {
        for row in self.specs.leftovers(spec).unwrap_or_default() {
            if row.kind == left::WORKTREE && row.branch.as_deref() == Some(branch) {
                self.drop_leftover(spec, &row.item, left::WORKTREE);
            }
        }
    }
}

fn unlanded_commits(folder: &Path, branch: &str) -> Result<usize, String> {
    match git::git_answer(folder, &["cherry", "HEAD", &format!("refs/heads/{branch}")])? {
        (true, out) => Ok(out.lines().filter(|l| l.starts_with('+')).count()),
        (false, _) => Err("git cherry found nothing to compare".into()),
    }
}

fn remove_clean_worktree(folder: &Path, path: &Path, others: &[String]) -> Result<(), String> {
    if !others.is_empty() {
        return Err(format!("{} also work there", others.join(", ")));
    }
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
