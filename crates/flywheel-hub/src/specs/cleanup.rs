//! What the spec flow started that still exists (see the hub's
//! `spec_cleanup`): one row per session or branch (and the worktree a branch
//! is checked out in) the cleanup has not removed, with the reason it stays.
//! A row is written only when its reason changes and removed when its item
//! is gone, so neither the log nor the store grows every tick. The rows are
//! also the cleanup's memory of which branch belongs to which role and task
//! once its session record is gone.

use super::{Res, SPEC_COLUMNS, Spec, SpecStore, params, spec_row};
use serde::Serialize;

/// A session the flow started.
pub const SESSION: &str = "session";
/// A worktree the flow's branch is checked out in.
pub const WORKTREE: &str = "worktree";
/// A branch the flow started.
pub const BRANCH: &str = "branch";

/// The start of a reason for an item whose work is going on.
pub const STILL_WORKING: &str = "still working";
/// The reason of the spec's session while its spec is open.
pub const SPEC_OPEN: &str = "the spec is open";

/// The rows worth showing: every leftover but those that only say the work
/// goes on or the spec is open.
pub fn kept(rows: &[Leftover]) -> Vec<Leftover> {
    rows.iter()
        .filter(|r| !r.reason.starts_with(STILL_WORKING) && r.reason != SPEC_OPEN)
        .cloned()
        .collect()
}

/// One item the flow started that still exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    pub spec_id: String,
    /// The session id, the worktree's path, or the branch's name.
    pub item: String,
    pub kind: String,
    /// `spec`, `draft_reviewer`, `builder`, or `reviewer`.
    pub role: String,
    /// The task, or the draft (`v<version>`); none for the spec session.
    pub task: Option<String>,
    /// The branch (of a worktree or a branch row).
    pub branch: Option<String>,
    pub reason: String,
    pub at: i64,
}

const COLUMNS: &str = "spec_id, item, kind, role, task, branch, reason, at";

fn leftover_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Leftover> {
    Ok(Leftover {
        spec_id: r.get(0)?,
        item: r.get(1)?,
        kind: r.get(2)?,
        role: r.get(3)?,
        task: r.get(4)?,
        branch: r.get(5)?,
        reason: r.get(6)?,
        at: r.get(7)?,
    })
}

pub(super) const DDL: &str = "CREATE TABLE IF NOT EXISTS spec_leftovers (
         spec_id TEXT NOT NULL,
         item    TEXT NOT NULL,
         kind    TEXT NOT NULL,
         role    TEXT NOT NULL,
         task    TEXT,
         branch  TEXT,
         reason  TEXT NOT NULL,
         at      INTEGER NOT NULL,
         PRIMARY KEY (spec_id, item, kind)
     );";

impl SpecStore {
    /// Every spec's row (no questions or drafts): what the cleanup walks.
    pub fn spec_rows(&self) -> Res<Vec<Spec>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {SPEC_COLUMNS} FROM specs ORDER BY created_at, rowid"
            ))?
            .query_map([], spec_row)?
            .collect()
        })
    }

    /// The sessions of specs not yet built or withdrawn: a spec's session
    /// stays while its spec is open.
    pub fn open_spec_sessions(&self) -> Res<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT session_id FROM specs WHERE session_id IS NOT NULL \
                 AND state <> 'withdrawn' AND NOT (state = 'approved' AND landed_at IS NOT NULL)",
            )?
            .query_map([], |r| r.get(0))?
            .collect()
        })
    }

    /// What spec `id`'s flow left, oldest first.
    pub fn leftovers(&self, id: &str) -> Res<Vec<Leftover>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM spec_leftovers WHERE spec_id = ?1 ORDER BY at, rowid"
            ))?
            .query_map(params![id], leftover_row)?
            .collect()
        })
    }

    /// Keep `row`: written when it is new or its reason changed.
    pub fn set_leftover(&self, row: &Leftover) -> Res<bool> {
        self.with(|c| {
            let same: bool = c
                .query_row(
                    "SELECT count(*) FROM spec_leftovers WHERE spec_id = ?1 AND item = ?2 \
                     AND kind = ?3 AND reason = ?4 AND role = ?5 AND task IS ?6 AND branch IS ?7",
                    params![
                        row.spec_id,
                        row.item,
                        row.kind,
                        row.reason,
                        row.role,
                        row.task,
                        row.branch
                    ],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n > 0)?;
            if same {
                return Ok(false);
            }
            c.execute(
                "INSERT INTO spec_leftovers (spec_id, item, kind, role, task, branch, reason, at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (spec_id, item, kind) DO UPDATE SET role = ?4, task = ?5, \
                 branch = ?6, reason = ?7, at = ?8",
                params![
                    row.spec_id,
                    row.item,
                    row.kind,
                    row.role,
                    row.task,
                    row.branch,
                    row.reason,
                    row.at
                ],
            )
            .map(|_| true)
        })
    }

    /// The item is gone: drop its row.
    pub fn clear_leftover(&self, id: &str, item: &str, kind: &str) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "DELETE FROM spec_leftovers WHERE spec_id = ?1 AND item = ?2 AND kind = ?3",
                params![id, item, kind],
            )
            .map(|n| n > 0)
        })
    }
}
