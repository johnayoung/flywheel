//! An approved spec as tasks: one per milestone part (one per milestone
//! without parts), each naming the criteria it delivers and carrying
//! their command checks, every task of milestone N waiting on all tasks
//! of milestone N-1. [`plan`] is the pure plan; [`SpecStore`] keeps each
//! task's state; [`brief`] is what a builder session is first told.

use super::{
    Criterion, Draft, Res, Spec, SpecError, SpecState, SpecStore, not_found, params, read_spec,
    set_state,
};
use serde::Serialize;
use std::fmt::Write as _;

/// A task not started: waiting for a builder slot or an earlier milestone.
pub const PENDING: &str = "pending";
/// Its builder's start waits for the operator to allow it.
pub const STARTING: &str = "starting";
/// Its builder session runs.
pub const BUILDING: &str = "building";
/// Its builder reported done: one reviewer reads the branch.
pub const REVIEW: &str = "in_review";
/// Reviewed ready: `fw land` runs.
pub const LANDING: &str = "landing";
/// Landed: what a task waits on in each of its prerequisites.
pub const LANDED: &str = "landed";
/// Stopped, with the reason.
pub const STOPPED: &str = "stopped";
/// Withdrawn (or its spec reopened): never starts, its task file removed.
pub const WITHDRAWN: &str = "withdrawn";

/// The role of a session a build started.
pub const BUILDER: &str = "builder";
pub const REVIEWER: &str = "reviewer";

/// A criterion a task delivers, with how it is checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct TaskCheck {
    pub id: String,
    pub text: String,
    /// `command` or `manual`.
    pub kind: String,
    pub how: String,
}

/// One task of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTask {
    pub id: String,
    /// The milestone's name.
    pub milestone: String,
    pub part: Option<String>,
    pub goal: String,
    pub notes: String,
    pub checks: Vec<TaskCheck>,
    pub prerequisites: Vec<String>,
}

impl PlannedTask {
    /// The criteria ids it delivers.
    pub fn criteria(&self) -> Vec<String> {
        self.checks.iter().map(|c| c.id.clone()).collect()
    }
}

/// Whether criterion `c` names milestone `name` (its whole name, or its
/// leading word: `M1` names `M1 Tasks and first builder`).
fn names(c: &Criterion, name: &str) -> bool {
    let Some(m) = c
        .milestone
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    else {
        return false;
    };
    let name = name.trim();
    name.eq_ignore_ascii_case(m)
        || name
            .split_whitespace()
            .next()
            .is_some_and(|w| w.eq_ignore_ascii_case(m))
}

fn check_of(c: &Criterion) -> TaskCheck {
    let check = c.check.clone().unwrap_or(super::Check {
        kind: "manual".into(),
        how: String::new(),
    });
    TaskCheck {
        id: c.id.clone(),
        text: c.text.trim().to_owned(),
        kind: check.kind,
        how: check.how.trim().to_owned(),
    }
}

fn part_slug(name: &str) -> String {
    let s = crate::fanout::promote::slug(name, 30);
    if s.is_empty() { "part".into() } else { s }
}

/// The tasks of `draft` for spec `name`, in build order.
///
/// A criterion goes to the part that names it (the last of several, which
/// then waits for the others), else to the milestone that names it (a milestone with parts: to its first part); one that names
/// neither goes to the last task. A draft with no milestones is one task.
pub fn plan(name: &str, draft: &Draft) -> Vec<PlannedTask> {
    // (milestone name, part name, what, notes, part criteria ids)
    struct Slot {
        milestone: String,
        index: usize,
        part: Option<String>,
        what: String,
        notes: String,
        ids: Vec<String>,
        grouped: bool,
    }
    let mut slots: Vec<Slot> = Vec::new();
    for (i, m) in draft.milestones.iter().enumerate() {
        if m.parts.is_empty() {
            slots.push(Slot {
                milestone: m.name.trim().to_owned(),
                index: i,
                part: None,
                what: m.what.trim().to_owned(),
                notes: String::new(),
                ids: Vec::new(),
                grouped: false,
            });
        }
        for p in &m.parts {
            let mut notes = String::new();
            if let Some(x) = &p.interfaces {
                for (label, list) in [("Provides", &x.provides), ("Uses", &x.uses)] {
                    let list: Vec<&str> = list
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !list.is_empty() {
                        let _ = writeln!(notes, "{label}: {}.", list.join("; "));
                    }
                }
            }
            slots.push(Slot {
                milestone: m.name.trim().to_owned(),
                index: i,
                part: Some(p.name.trim().to_owned()),
                what: p.what.trim().to_owned(),
                notes: notes.trim().to_owned(),
                ids: p.criteria.clone(),
                grouped: true,
            });
        }
    }
    if slots.is_empty() {
        slots.push(Slot {
            milestone: draft.name.trim().to_owned(),
            index: 0,
            part: None,
            what: draft.outcome.trim().to_owned(),
            notes: String::new(),
            ids: Vec::new(),
            grouped: false,
        });
    }
    let mut assigned: Vec<Vec<&Criterion>> = vec![Vec::new(); slots.len()];
    let last = slots.len() - 1;
    for c in &draft.criteria {
        // Named by several parts: it gates the last of them, which waits
        // for the others (it can only pass once all are done).
        let slot = slots
            .iter()
            .rposition(|s| s.grouped && s.ids.contains(&c.id))
            .or_else(|| {
                slots
                    .iter()
                    .position(|s| !s.grouped && names(c, &s.milestone))
            })
            .or_else(|| {
                // Parts of the milestone it names: its first part.
                slots.iter().position(|s| names(c, &s.milestone))
            })
            .unwrap_or(last);
        assigned[slot].push(c);
    }
    let mut taken: Vec<String> = Vec::new();
    let mut tasks: Vec<PlannedTask> = Vec::new();
    for (slot, criteria) in slots.iter().zip(assigned) {
        let n = slot.index + 1;
        let mut id = match (&slot.part, draft.milestones.is_empty()) {
            (_, true) => name.to_owned(),
            (None, _) => format!("{name}-m{n}"),
            (Some(p), _) => format!("{name}-m{n}-{}", part_slug(p)),
        };
        let mut k = 2;
        while taken.contains(&id) {
            id = format!("{id}-{k}");
            k += 1;
        }
        taken.push(id.clone());
        let mut prerequisites: Vec<String> = if slot.index == 0 {
            Vec::new()
        } else {
            tasks
                .iter()
                .zip(&slots)
                .filter(|(_, s)| s.index == slot.index - 1)
                .map(|(t, _)| t.id.clone())
                .collect()
        };
        // Earlier parts that share one of this part's criteria come first.
        for (t, earlier) in tasks.iter().zip(&slots) {
            let shares = earlier.grouped
                && criteria.iter().any(|c| earlier.ids.contains(&c.id))
                && !prerequisites.contains(&t.id);
            if shares {
                prerequisites.push(t.id.clone());
            }
        }
        let what = slot.what.clone();
        let goal = match &slot.part {
            Some(p) => format!(
                "Build part {p} of {} of spec {name}: {what}",
                slot.milestone
            ),
            None if draft.milestones.is_empty() => format!("Build spec {name}: {what}"),
            None => format!("Build {} of spec {name}: {what}", slot.milestone),
        };
        tasks.push(PlannedTask {
            id,
            milestone: slot.milestone.clone(),
            part: slot.part.clone(),
            goal,
            notes: slot.notes.clone(),
            checks: criteria.into_iter().map(check_of).collect(),
            prerequisites,
        });
    }
    tasks
}

/// One stored task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpecTask {
    pub task_id: String,
    pub ord: i64,
    pub milestone: String,
    pub part: Option<String>,
    pub goal: String,
    pub checks: Vec<TaskCheck>,
    pub prerequisites: Vec<String>,
    /// The task file written.
    pub path: String,
    /// [`PENDING`], [`STARTING`], [`BUILDING`], [`REVIEW`], [`LANDING`],
    /// [`LANDED`], [`STOPPED`], or [`WITHDRAWN`].
    pub state: String,
    /// The current builder's session.
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub updated_at: i64,
    /// What the builder reported done: its branch, the commit it forked
    /// from, its head, and its words.
    pub branch: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub report: Option<String>,
    /// The branch reviewer's session, and the review it recorded.
    pub reviewer_id: Option<String>,
    pub review_id: Option<String>,
    /// The pending start (the hub's own id) that makes this task's next
    /// builder: only a start of this id is linked to the task.
    #[serde(skip)]
    pub start_id: Option<String>,
}

impl SpecTask {
    pub fn criteria(&self) -> Vec<&str> {
        self.checks.iter().map(|c| c.id.as_str()).collect()
    }
}

/// What a builder session is first told for `task` of `spec`, whose
/// approved spec was exported to `export`.
pub fn brief(spec: &Spec, task: &SpecTask, export: &str) -> String {
    let mut out = format!(
        "You are the builder of one task of spec {} (started by the flywheel hub).\n\n\
         Task {}: {}\n\nThe approved spec: {export}\nThe task file: {}\n\
         Read the spec first: its Decisions are binding. Build only this task.\n\n\
         Criteria this task delivers:\n",
        spec.name, task.task_id, task.goal, task.path
    );
    for c in &task.checks {
        let _ = writeln!(out, "- {}: {}", c.id, c.text);
        if c.how.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "  check ({}): {}",
            if c.kind == "command" {
                "run it"
            } else {
                "by hand"
            },
            c.how
        );
    }
    out.push_str(
        "\nWork in this worktree on its own branch; commit your work there. Do not merge, push, \
         or land: the hub lands the branch. When your work is committed, call \
         mcp__flywheel__build_report with status \"done\" and a summary (the outcome, then \
         what the reviewer should know): the hub then runs each command check above on your \
         branch itself; a failure comes back to you with its output, a pass goes to review. \
         If the spec or a criterion cannot be met as written, call it with status \"blocked\" \
         and why; do not work around it.",
    );
    out
}

fn read_tasks(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Vec<SpecTask>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TASK_COLUMNS} FROM spec_tasks WHERE spec_id = ?1 ORDER BY ord"
    ))?;
    stmt.query_map(params![id], task_row)?.collect()
}

fn task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SpecTask> {
    task_row_at(row, 0)
}

/// The task whose columns start at column `at` of `row`.
fn task_row_at(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<SpecTask> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or_default();
    Ok(SpecTask {
        task_id: row.get(at)?,
        ord: row.get(at + 1)?,
        milestone: row.get(at + 2)?,
        part: row.get(at + 3)?,
        goal: row.get(at + 4)?,
        checks: serde_json::from_str(&row.get::<_, String>(at + 5)?).unwrap_or_default(),
        prerequisites: json(row.get::<_, String>(at + 6)?),
        path: row.get(at + 7)?,
        state: row.get(at + 8)?,
        session_id: row.get(at + 9)?,
        reason: row.get(at + 10)?,
        updated_at: row.get(at + 11)?,
        branch: row.get(at + 12)?,
        base: row.get(at + 13)?,
        head: row.get(at + 14)?,
        reviewer_id: row.get(at + 15)?,
        review_id: row.get(at + 16)?,
        report: row.get(at + 17)?,
        start_id: row.get(at + 18)?,
    })
}

const TASK_COLUMNS: &str = "task_id, ord, milestone, part, goal, checks_json, prereqs_json, \
                            path, state, session_id, reason, updated_at, branch, base, head, \
                            reviewer_id, review_id, report, start_id";

impl SpecStore {
    /// Keep `tasks` (planned, written at `paths`) as spec `id`'s tasks,
    /// all pending, in place of any it had.
    pub fn set_tasks(&self, id: &str, tasks: &[(PlannedTask, String)], now: i64) -> Res<()> {
        self.transaction(|tx| {
            tx.execute("DELETE FROM spec_tasks WHERE spec_id = ?1", params![id])?;
            for (ord, (t, path)) in tasks.iter().enumerate() {
                tx.execute(
                    "INSERT INTO spec_tasks (spec_id, task_id, ord, milestone, part, goal, \
                     checks_json, prereqs_json, path, state, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        id,
                        t.id,
                        ord as i64,
                        t.milestone,
                        t.part,
                        t.goal,
                        serde_json::to_string(&t.checks).unwrap_or_default(),
                        serde_json::to_string(&t.prerequisites).unwrap_or_default(),
                        path,
                        PENDING,
                        now
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// Forget spec `id`'s tasks.
    pub fn clear_tasks(&self, id: &str) -> Res<()> {
        self.with(|c| {
            c.execute("DELETE FROM spec_tasks WHERE spec_id = ?1", params![id])
                .map(|_| ())
        })
    }

    /// Spec `id`'s tasks, in build order.
    pub fn tasks(&self, id: &str) -> Res<Vec<SpecTask>> {
        self.with(|c| read_tasks(c, id))
    }

    /// Withdraw approved spec `id` in one write: every task not landed
    /// reads withdrawn and the spec reads withdrawn, so nothing that reads
    /// either sees half of it. The tasks as they were, or why not (a task
    /// is landing: `fw land` cannot be cut short).
    pub fn withdraw(&self, id: &str, now: i64) -> Res<Result<Vec<SpecTask>, String>> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state != SpecState::Approved {
                return Ok(Err(format!(
                    "spec {} is {}: it has no build to withdraw",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            if spec.landed_at.is_some() {
                return Ok(Err(format!(
                    "spec {} is built: nothing to withdraw",
                    spec.name
                )));
            }
            let tasks = read_tasks(tx, id)?;
            if let Some(t) = tasks.iter().find(|t| t.state == LANDING) {
                return Ok(Err(format!(
                    "task {} is landing: fw land cannot be cut short; withdraw once it has landed \
                     or stopped",
                    t.task_id
                )));
            }
            let open: Vec<SpecTask> = tasks
                .into_iter()
                .filter(|t| t.state != LANDED && t.state != WITHDRAWN)
                .collect();
            if open.is_empty() {
                return Ok(Err(format!("spec {} has no unlanded task", spec.name)));
            }
            tx.execute(
                "UPDATE spec_tasks SET state = ?2, reason = 'withdrawn by you', updated_at = ?3 \
                 WHERE spec_id = ?1 AND state NOT IN (?4, ?2)",
                params![id, WITHDRAWN, now, LANDED],
            )?;
            set_state(tx, id, SpecState::Withdrawn)?;
            Ok(Ok(open))
        })
    }

    /// Reopen approved spec `id` for a new draft in one write: its tasks
    /// read withdrawn and the spec reads `writing`, its export forgotten.
    /// Only before a builder started. The spec as it was and its tasks, or
    /// why not.
    pub fn reopen(&self, id: &str, now: i64) -> Res<Result<(Spec, Vec<SpecTask>), String>> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state != SpecState::Approved {
                return Ok(Err(format!(
                    "spec {} is {}: only an approved spec is reopened",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            let tasks = read_tasks(tx, id)?;
            let started: i64 = tx.query_row(
                "SELECT count(*) FROM spec_sessions WHERE spec_id = ?1 AND role = ?2",
                params![id, BUILDER],
                |r| r.get(0),
            )?;
            if let Some(t) = tasks
                .iter()
                .find(|t| ![PENDING, STARTING, STOPPED].contains(&t.state.as_str()))
            {
                return Ok(Err(format!(
                    "task {} is {}: a builder has started, so spec {} cannot be reopened \
                     (withdraw it and post a new spec)",
                    t.task_id, t.state, spec.name
                )));
            }
            if started > 0 {
                return Ok(Err(format!(
                    "a builder of spec {} has started: it cannot be reopened (withdraw it and \
                     post a new spec)",
                    spec.name
                )));
            }
            tx.execute(
                "UPDATE spec_tasks SET state = ?2, reason = 'reopened', updated_at = ?3 \
                 WHERE spec_id = ?1",
                params![id, WITHDRAWN, now],
            )?;
            tx.execute(
                "UPDATE specs SET approved_at = NULL, export_path = NULL, export_sha = NULL \
                 WHERE id = ?1",
                params![id],
            )?;
            set_state(tx, id, SpecState::Writing)?;
            Ok(Ok((spec, tasks)))
        })
    }

    /// Stop `task` of spec `id` from one of `from` (and, with `start` or
    /// `session`, only while that is its noted start, or its builder or
    /// reviewer) with `reason`, forgetting its start in
    /// the same write: whether it moved. A task that moved on keeps its
    /// start.
    pub fn stop_task(
        &self,
        id: &str,
        task: &str,
        from: &[&str],
        (start, session): (Option<&str>, Option<&str>),
        reason: &str,
        now: i64,
    ) -> Res<bool> {
        let changed = self.with(|c| {
            let mut changed = 0;
            for f in from {
                changed += c.execute(
                    "UPDATE spec_tasks SET state = ?4, reason = ?5, updated_at = ?6, \
                     start_id = NULL WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3 \
                     AND (?7 IS NULL OR start_id = ?7) \
                     AND (?8 IS NULL OR session_id = ?8 OR reviewer_id = ?8)",
                    params![id, task, f, STOPPED, reason, now, start, session],
                )?;
            }
            Ok(changed)
        })?;
        Ok(changed > 0)
    }

    /// Make `session` the reviewer of `task` while it is in review, noting
    /// its start done, in one write: false when the task moved on.
    pub fn link_reviewer(&self, id: &str, task: &str, session: &str, now: i64) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET reviewer_id = ?3, start_id = NULL, reason = NULL, \
                 updated_at = ?4 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?5",
                params![id, task, session, now, REVIEW],
            )
            .map(|n| n > 0)
        })
    }

    /// Move task `task` of spec `id` to `state`, with its builder session
    /// and the reason (a stop's), when it is not in `state` already.
    pub fn set_task(
        &self,
        id: &str,
        task: &str,
        state: &str,
        session: Option<&str>,
        reason: Option<&str>,
        now: i64,
    ) -> Res<()> {
        let changed = self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET state = ?3, session_id = COALESCE(?4, session_id), \
                 reason = ?5, updated_at = ?6 WHERE spec_id = ?1 AND task_id = ?2",
                params![id, task, state, session, reason, now],
            )
        })?;
        if changed == 0 {
            return Err(SpecError::NotFound(format!("task {task} of spec {id}")));
        }
        Ok(())
    }

    /// Move task `task` of spec `id` from one of `from` to `to`, with its
    /// reason, only when it is in one of them now: whether it moved. The
    /// one place two clients acting at once are told apart.
    pub fn move_task(
        &self,
        id: &str,
        task: &str,
        from: &[&str],
        to: &str,
        reason: Option<&str>,
        now: i64,
    ) -> Res<bool> {
        let changed = self.with(|c| {
            let mut changed = 0;
            for f in from {
                changed += c.execute(
                    "UPDATE spec_tasks SET state = ?4, reason = ?5, updated_at = ?6 \
                     WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3",
                    params![id, task, f, to, reason, now],
                )?;
            }
            Ok(changed)
        })?;
        Ok(changed > 0)
    }

    /// As [`Self::move_task`] from [`BUILDING`], only while `session` is
    /// still the task's builder and `head` the head it reported: what a
    /// check run of that head decides is not written onto a later attempt.
    pub fn move_checked(
        &self,
        id: &str,
        task: &str,
        (session, head): (&str, &str),
        to: &str,
        reason: Option<&str>,
        now: i64,
    ) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET state = ?3, reason = ?4, updated_at = ?5 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?6 AND session_id = ?7 \
                 AND head = ?8",
                params![id, task, to, reason, now, BUILDING, session, head],
            )
            .map(|n| n > 0)
        })
    }

    /// The task (of which spec) whose pending start is `start`.
    pub fn task_of_start(&self, start: &str) -> Res<Option<(String, SpecTask)>> {
        self.task_where("start_id = ?1", start)
    }

    /// The task (of which spec) `session` builds now.
    pub fn task_of_builder(&self, session: &str) -> Res<Option<(String, SpecTask)>> {
        self.task_where("session_id = ?1", session)
    }

    /// The task (of which spec) `session` reviews now.
    pub fn task_of_reviewer(&self, session: &str) -> Res<Option<(String, SpecTask)>> {
        self.task_where("reviewer_id = ?1", session)
    }

    fn task_where(&self, filter: &str, value: &str) -> Res<Option<(String, SpecTask)>> {
        self.with(|c| {
            use rusqlite::OptionalExtension;
            c.query_row(
                &format!("SELECT spec_id, {TASK_COLUMNS} FROM spec_tasks WHERE {filter}"),
                params![value],
                |row| {
                    let spec: String = row.get(0)?;
                    Ok((spec, task_row_at(row, 1)?))
                },
            )
            .optional()
        })
    }

    /// Send `task` back from review to its builder `session` with `reason`,
    /// forgetting the reviewer and review of this round (its branch and
    /// head stay, so the next report is told apart from this one): the
    /// round just ended, or `None` when the task moved on, has another
    /// builder, or its builder has had `max` reviews already.
    pub fn send_back(
        &self,
        id: &str,
        task: &str,
        session: &str,
        max: i64,
        reason: &str,
        now: i64,
    ) -> Res<Option<i64>> {
        self.transaction(|tx| {
            // Reviews of this builder's work: reviewers linked since it was.
            let rounds: i64 = tx.query_row(
                "SELECT count(*) FROM spec_sessions r WHERE r.spec_id = ?1 AND r.task_id = ?2 \
                 AND r.role = ?3 AND r.at >= COALESCE((SELECT MAX(b.at) FROM spec_sessions b \
                 WHERE b.spec_id = ?1 AND b.task_id = ?2 AND b.role = ?4 AND b.session_id = ?5), 0)",
                params![id, task, REVIEWER, BUILDER, session],
                |r| r.get(0),
            )?;
            if rounds >= max {
                return Ok(None);
            }
            let moved = tx.execute(
                "UPDATE spec_tasks SET state = ?3, reviewer_id = NULL, review_id = NULL, \
                 start_id = NULL, reason = ?4, updated_at = ?5 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?6 AND session_id = ?7",
                params![id, task, BUILDING, reason, now, REVIEW, session],
            )?;
            Ok((moved > 0).then_some(rounds.max(1)))
        })
    }

    /// Forget what the last attempt at `task` left (its branch, report,
    /// reviewer, and review): a retry starts clean.
    pub fn reset_task(&self, id: &str, task: &str) -> Res<()> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET branch = NULL, base = NULL, head = NULL, report = NULL, \
                 reviewer_id = NULL, review_id = NULL, start_id = NULL, session_id = NULL \
                 WHERE spec_id = ?1 AND task_id = ?2",
                params![id, task],
            )
            .map(|_| ())
        })
    }

    /// Make `session` the builder of `task` (from `from`), state and
    /// session in one write; false when the task moved on.
    pub fn link_builder(
        &self,
        id: &str,
        task: &str,
        from: &[&str],
        session: &str,
        now: i64,
    ) -> Res<bool> {
        self.with(|c| {
            let mut changed = 0;
            for f in from {
                changed += c.execute(
                    "UPDATE spec_tasks SET state = ?4, session_id = ?5, reason = NULL, \
                     start_id = NULL, updated_at = ?6 \
                     WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3",
                    params![id, task, f, BUILDING, session, now],
                )?;
            }
            Ok(changed > 0)
        })
    }

    /// Note the pending start that makes the next builder of `task`.
    pub fn set_start(&self, id: &str, task: &str, start: Option<&str>) -> Res<()> {
        self.set_column(id, task, "start_id", start)
    }

    /// Note task `task`'s branch reviewer, and (once recorded) its review.
    pub fn set_reviewer(&self, id: &str, task: &str, session: Option<&str>) -> Res<()> {
        self.set_column(id, task, "reviewer_id", session)
    }

    pub fn set_review(&self, id: &str, task: &str, review: &str) -> Res<()> {
        self.set_column(id, task, "review_id", Some(review))
    }

    fn set_column(&self, id: &str, task: &str, column: &str, value: Option<&str>) -> Res<()> {
        self.with(|c| {
            c.execute(
                &format!("UPDATE spec_tasks SET {column} = ?3 WHERE spec_id = ?1 AND task_id = ?2"),
                params![id, task, value],
            )
            .map(|_| ())
        })
    }

    /// What a builder reported done: its branch, the commit it forked
    /// from, its head, and its words.
    pub fn set_submission(
        &self,
        id: &str,
        task: &str,
        branch: &str,
        base: &str,
        head: &str,
        report: &str,
    ) -> Res<()> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET branch = ?3, base = ?4, head = ?5, report = ?6, \
                 reviewer_id = NULL, review_id = NULL WHERE spec_id = ?1 AND task_id = ?2",
                params![id, task, branch, base, head, report],
            )
            .map(|_| ())
        })
    }

    /// Keep a builder's words without a branch (it reported blocked).
    pub fn set_report(&self, id: &str, task: &str, report: &str) -> Res<()> {
        self.set_column(id, task, "report", Some(report))
    }

    /// Note that `session` (of `role`) was started for `task`.
    pub fn note_session(
        &self,
        id: &str,
        task: &str,
        session: &str,
        role: &str,
        now: i64,
    ) -> Res<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO spec_sessions (spec_id, session_id, task_id, role, at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, session, task, role, now],
            )
            .map(|_| ())
        })
    }

    /// The sessions spec `id`'s build started: (session, task, role).
    pub fn build_sessions(&self, id: &str) -> Res<Vec<(String, String, String)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT session_id, task_id, role FROM spec_sessions WHERE spec_id = ?1 \
                 ORDER BY at, rowid",
            )?
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
        })
    }

    /// Every approved spec with a task not landed, withdrawn, or stopped:
    /// the builds the hub still drives.
    pub fn live_builds(&self) -> Res<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT spec_id FROM spec_tasks WHERE state NOT IN (?1, ?2, ?3)",
            )?
            .query_map(params![LANDED, STOPPED, WITHDRAWN], |r| r.get(0))?
            .collect()
        })
    }
}
