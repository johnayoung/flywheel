//! An approved spec as tasks: one per milestone part (one per milestone
//! without parts), each naming the criteria it delivers and carrying
//! their command checks, every task of milestone N waiting on all tasks
//! of milestone N-1. [`plan`] is the pure plan; [`SpecStore`] keeps each
//! task's state; [`brief`] is what a builder session is first told.

use super::{Criterion, Draft, Res, Spec, SpecError, SpecStore, params};
use serde::Serialize;
use std::fmt::Write as _;

/// A task not started: waiting for a builder slot or an earlier milestone.
pub const PENDING: &str = "pending";
/// Its builder's start waits for the operator to allow it.
pub const STARTING: &str = "starting";
/// Its builder session runs.
pub const BUILDING: &str = "building";
/// Landed: what a task waits on in each of its prerequisites.
pub const LANDED: &str = "landed";
/// Stopped, with the reason.
pub const STOPPED: &str = "stopped";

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
/// A criterion goes to the part that names it, else to the milestone that
/// names it (a milestone with parts: to its first part); one that names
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
        let slot = slots
            .iter()
            .position(|s| s.grouped && s.ids.contains(&c.id))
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
        let prerequisites = if slot.index == 0 {
            Vec::new()
        } else {
            tasks
                .iter()
                .zip(&slots)
                .filter(|(_, s)| s.index == slot.index - 1)
                .map(|(t, _)| t.id.clone())
                .collect()
        };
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
    /// [`PENDING`], [`STARTING`], [`BUILDING`], or [`STOPPED`].
    pub state: String,
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub updated_at: i64,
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
         or land: the hub lands the branch. Run each command check before you report. When you \
         are done, end your turn with a report: the outcome first, then the branch and commit, \
         then each check and its result. If the spec or a criterion cannot be met as written, \
         stop and say so in the report; do not work around it.",
    );
    out
}

fn task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SpecTask> {
    let json = |s: String| serde_json::from_str(&s).unwrap_or_default();
    Ok(SpecTask {
        task_id: row.get(0)?,
        ord: row.get(1)?,
        milestone: row.get(2)?,
        part: row.get(3)?,
        goal: row.get(4)?,
        checks: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
        prerequisites: json(row.get::<_, String>(6)?),
        path: row.get(7)?,
        state: row.get(8)?,
        session_id: row.get(9)?,
        reason: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

const TASK_COLUMNS: &str = "task_id, ord, milestone, part, goal, checks_json, prereqs_json, \
                            path, state, session_id, reason, updated_at";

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
        self.with(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {TASK_COLUMNS} FROM spec_tasks WHERE spec_id = ?1 ORDER BY ord"
            ))?;
            stmt.query_map(params![id], task_row)?.collect()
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
}
