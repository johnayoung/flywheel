use super::{Res, SPEC_COLUMNS, Spec, SpecStore, params, spec_row};
use serde::Serialize;

pub const SESSION: &str = "session";
pub const WORKTREE: &str = "worktree";
pub const BRANCH: &str = "branch";

pub const STILL_WORKING: &str = "still working";
pub const SPEC_OPEN: &str = "the spec is open";

pub fn kept(rows: &[Leftover]) -> Vec<Leftover> {
    rows.iter()
        .filter(|r| !r.reason.starts_with(STILL_WORKING) && r.reason != SPEC_OPEN)
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    pub spec_id: String,
    pub item: String,
    pub kind: String,
    pub role: String,
    pub task: Option<String>,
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
    pub fn spec_rows(&self) -> Res<Vec<Spec>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {SPEC_COLUMNS} FROM specs ORDER BY created_at, rowid"
            ))?
            .query_map([], spec_row)?
            .collect()
        })
    }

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

    pub fn leftovers(&self, id: &str) -> Res<Vec<Leftover>> {
        self.with(|c| {
            c.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM spec_leftovers WHERE spec_id = ?1 ORDER BY at, rowid"
            ))?
            .query_map(params![id], leftover_row)?
            .collect()
        })
    }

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
