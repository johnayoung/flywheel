use super::{
    Criterion, Draft, Res, Spec, SpecError, SpecState, SpecStore, not_found, params, read_spec,
    set_state,
};
use serde::Serialize;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Pending,
    Starting,
    Building,
    #[serde(rename = "in_review")]
    Review,
    Landing,
    Landed,
    Stopped,
    Withdrawn,
}

impl TaskState {
    pub const ALL: [Self; 8] = [
        Self::Pending,
        Self::Starting,
        Self::Building,
        Self::Review,
        Self::Landing,
        Self::Landed,
        Self::Stopped,
        Self::Withdrawn,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Building => "building",
            Self::Review => "in_review",
            Self::Landing => "landing",
            Self::Landed => "landed",
            Self::Stopped => "stopped",
            Self::Withdrawn => "withdrawn",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    pub fn is_final(self) -> bool {
        matches!(self, Self::Landed | Self::Withdrawn)
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Building | Self::Review | Self::Landing
        )
    }

    pub fn can_move(self, to: Self) -> bool {
        use TaskState::*;
        if self == to {
            return !self.is_final();
        }
        matches!(
            (self, to),
            (Pending, Starting | Building | Stopped | Withdrawn)
                | (Starting, Building | Stopped | Withdrawn)
                | (Building, Review | Stopped | Withdrawn)
                | (Review, Building | Landing | Stopped | Withdrawn)
                | (Landing, Landed | Stopped)
                | (Stopped, Pending | Withdrawn)
        )
    }
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl rusqlite::types::ToSql for TaskState {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl rusqlite::types::FromSql for TaskState {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        let raw = value.as_str()?;
        Self::parse(raw).ok_or_else(|| {
            rusqlite::types::FromSqlError::Other(format!("unknown spec task state {raw:?}").into())
        })
    }
}

pub const REOPENABLE: [TaskState; 3] =
    [TaskState::Pending, TaskState::Starting, TaskState::Stopped];

fn refuse_moves(from: &[TaskState], to: TaskState) -> Res<()> {
    match from.iter().find(|f| !f.can_move(to)) {
        Some(f) => Err(SpecError::Invalid(format!(
            "a spec task never moves from {f} to {to}: the move is outside the task lifecycle"
        ))),
        None => Ok(()),
    }
}

pub const BUILDER: &str = "builder";
pub const REVIEWER: &str = "reviewer";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct TaskCheck {
    pub id: String,
    pub text: String,
    pub kind: String,
    pub how: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTask {
    pub id: String,
    pub milestone: String,
    pub part: Option<String>,
    pub goal: String,
    pub notes: String,
    pub checks: Vec<TaskCheck>,
    pub prerequisites: Vec<String>,
}

impl PlannedTask {
    pub fn criteria(&self) -> Vec<String> {
        self.checks.iter().map(|c| c.id.clone()).collect()
    }
}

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

pub fn plan(name: &str, draft: &Draft) -> Vec<PlannedTask> {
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
            .rposition(|s| s.grouped && s.ids.contains(&c.id))
            .or_else(|| {
                slots
                    .iter()
                    .position(|s| !s.grouped && names(c, &s.milestone))
            })
            .or_else(|| slots.iter().position(|s| names(c, &s.milestone)))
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpecTask {
    pub task_id: String,
    pub ord: i64,
    pub milestone: String,
    pub part: Option<String>,
    pub goal: String,
    pub checks: Vec<TaskCheck>,
    pub prerequisites: Vec<String>,
    pub path: String,
    pub state: TaskState,
    pub session_id: Option<String>,
    pub reason: Option<String>,
    pub updated_at: i64,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub report: Option<String>,
    pub reviewer_id: Option<String>,
    pub review_id: Option<String>,
    #[serde(skip)]
    pub start_id: Option<String>,
}

impl SpecTask {
    pub fn criteria(&self) -> Vec<&str> {
        self.checks.iter().map(|c| c.id.as_str()).collect()
    }
}

fn shell_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    let mut before = ' ';
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                let mut inner = String::new();
                for q in chars.by_ref() {
                    if q == c {
                        break;
                    }
                    inner.push(q);
                }
                if word.is_empty() && out.last().is_some_and(|w| w == "-c") {
                    out.extend(shell_words(&inner));
                } else {
                    word.push_str(&inner);
                }
            }
            '|' | ';' | '&' if !(c == '&' && before == '>') => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                out.push(c.to_string());
            }
            '(' | ')' => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
        before = c;
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

pub fn runs_gate(how: &str, gate: &str) -> bool {
    let separator = |w: &String| ["|", ";", "&"].contains(&w.as_str());
    let assignment = |w: &str| {
        w.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let strip = |command: &[String]| -> Vec<String> {
        let shell = !command.iter().any(|w| w == "-n");
        let wrapper = |w: &str| {
            w.starts_with('-')
                || assignment(w)
                || ["env", "exec", "time", "nice", "pipefail"].contains(&w)
                || (shell && ["bash", "sh"].contains(&w))
        };
        let at = command
            .iter()
            .position(|w| !wrapper(w))
            .unwrap_or(command.len());
        command[at..].to_vec()
    };
    let gate_words = shell_words(gate);
    if gate_words.iter().any(separator) {
        return false;
    }
    let gate = strip(&gate_words);
    if gate.is_empty() {
        return false;
    }
    let redirect = |w: &str| w.starts_with('>') || w.starts_with('<') || w.starts_with("2>");
    let bare = |w: &str| [">", ">>", "<", "2>", "2>>", "&>"].contains(&w);
    shell_words(how).split(separator).any(|command| {
        let rest = strip(command);
        rest.len() >= gate.len()
            && rest[..gate.len()] == gate[..]
            && (gate.len()..rest.len())
                .all(|i| redirect(&rest[i]) || (i > gate.len() && bare(&rest[i - 1])))
    })
}

pub const RESUME_REASON_CHARS: usize = 1500;
const RESUME_REASON_HEAD: usize = 300;

pub fn brief(spec: &Spec, task: &SpecTask, export: &str, resumed: Option<&str>) -> String {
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
    if let Some(branch) = resumed {
        let all: Vec<char> = task
            .reason
            .as_deref()
            .unwrap_or("no reason was recorded")
            .chars()
            .collect();
        let why: String = if all.len() > RESUME_REASON_CHARS {
            let tail = all.len() - (RESUME_REASON_CHARS - RESUME_REASON_HEAD);
            all[..RESUME_REASON_HEAD]
                .iter()
                .chain(" [...] ".chars().collect::<Vec<_>>().iter())
                .chain(all[tail..].iter())
                .collect()
        } else {
            all.into_iter().collect()
        };
        let _ = write!(
            out,
            "\n\nThis task was built before and its build stopped. Your branch starts from that \
             work (branch {branch}): do not build it again. Why it stopped: {why}\nRead the \
             branch against the criteria and fix only what the reason above or a criterion \
             needs. If nothing needs changing, call build_report with status \"done\" without \
             a new commit: the hub runs the checks again."
        );
    }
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
                        TaskState::Pending,
                        now
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn clear_tasks(&self, id: &str) -> Res<()> {
        self.with(|c| {
            c.execute("DELETE FROM spec_tasks WHERE spec_id = ?1", params![id])
                .map(|_| ())
        })
    }

    pub fn tasks(&self, id: &str) -> Res<Vec<SpecTask>> {
        self.with(|c| read_tasks(c, id))
    }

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
            if let Some(t) = tasks.iter().find(|t| t.state == TaskState::Landing) {
                return Ok(Err(format!(
                    "task {} is landing: fw land cannot be cut short; withdraw once it has landed \
                     or stopped",
                    t.task_id
                )));
            }
            let open: Vec<SpecTask> = tasks.into_iter().filter(|t| !t.state.is_final()).collect();
            if open.is_empty() {
                return Ok(Err(format!("spec {} has no unlanded task", spec.name)));
            }
            tx.execute(
                "UPDATE spec_tasks SET state = ?2, reason = 'withdrawn by you', updated_at = ?3 \
                 WHERE spec_id = ?1 AND state NOT IN (?4, ?2)",
                params![id, TaskState::Withdrawn, now, TaskState::Landed],
            )?;
            set_state(tx, id, SpecState::Withdrawn)?;
            Ok(Ok(open))
        })
    }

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
            if let Some(t) = tasks.iter().find(|t| !REOPENABLE.contains(&t.state)) {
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
                 WHERE spec_id = ?1 AND state IN (?4, ?5, ?6)",
                params![
                    id,
                    TaskState::Withdrawn,
                    now,
                    REOPENABLE[0],
                    REOPENABLE[1],
                    REOPENABLE[2]
                ],
            )?;
            tx.execute(
                "UPDATE specs SET approved_at = NULL, export_path = NULL, export_sha = NULL \
                 WHERE id = ?1 AND state = 'approved'",
                params![id],
            )?;
            set_state(tx, id, SpecState::Writing)?;
            Ok(Ok((spec, tasks)))
        })
    }

    pub fn stop_task(
        &self,
        id: &str,
        task: &str,
        from: &[TaskState],
        (start, session): (Option<&str>, Option<&str>),
        reason: &str,
        now: i64,
    ) -> Res<bool> {
        refuse_moves(from, TaskState::Stopped)?;
        let changed = self.with(|c| {
            let mut changed = 0;
            for f in from {
                changed += c.execute(
                    "UPDATE spec_tasks SET state = ?4, reason = ?5, updated_at = ?6, \
                     start_id = NULL WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3 \
                     AND (?7 IS NULL OR start_id = ?7) \
                     AND (?8 IS NULL OR session_id = ?8 OR reviewer_id = ?8)",
                    params![id, task, f, TaskState::Stopped, reason, now, start, session],
                )?;
            }
            Ok(changed)
        })?;
        Ok(changed > 0)
    }

    pub fn link_reviewer(&self, id: &str, task: &str, session: &str, now: i64) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET reviewer_id = ?3, start_id = NULL, reason = NULL, \
                 updated_at = ?4 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?5",
                params![id, task, session, now, TaskState::Review],
            )
            .map(|n| n > 0)
        })
    }

    pub fn move_task(
        &self,
        id: &str,
        task: &str,
        from: &[TaskState],
        to: TaskState,
        reason: Option<&str>,
        now: i64,
    ) -> Res<bool> {
        refuse_moves(from, to)?;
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

    pub fn move_checked(
        &self,
        id: &str,
        task: &str,
        (session, head): (&str, &str),
        to: TaskState,
        reason: Option<&str>,
        now: i64,
    ) -> Res<bool> {
        refuse_moves(&[TaskState::Building], to)?;
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET state = ?3, reason = ?4, updated_at = ?5 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?6 AND session_id = ?7 \
                 AND head = ?8",
                params![
                    id,
                    task,
                    to,
                    reason,
                    now,
                    TaskState::Building,
                    session,
                    head
                ],
            )
            .map(|n| n > 0)
        })
    }

    pub fn task_of_start(&self, start: &str) -> Res<Option<(String, SpecTask)>> {
        self.task_where("start_id = ?1", start)
    }

    pub fn task_of_builder(&self, session: &str) -> Res<Option<(String, SpecTask)>> {
        self.task_where("session_id = ?1", session)
    }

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
                params![id, task, TaskState::Building, reason, now, TaskState::Review, session],
            )?;
            Ok((moved > 0).then_some(rounds.max(1)))
        })
    }

    pub fn reset_task(&self, id: &str, task: &str) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET branch = NULL, base = NULL, head = NULL, report = NULL, \
                 reviewer_id = NULL, review_id = NULL, start_id = NULL, session_id = NULL \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3",
                params![id, task, TaskState::Pending],
            )
            .map(|n| n > 0)
        })
    }

    pub fn resume_task(&self, id: &str, task: &str, keep_review: bool) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET report = NULL, reviewer_id = NULL, start_id = NULL, \
                 session_id = NULL, \
                 review_id = CASE WHEN ?3 THEN review_id ELSE NULL END \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?4",
                params![id, task, keep_review, TaskState::Pending],
            )
            .map(|n| n > 0)
        })
    }

    pub fn link_builder(
        &self,
        id: &str,
        task: &str,
        from: &[TaskState],
        session: &str,
        now: i64,
    ) -> Res<bool> {
        refuse_moves(from, TaskState::Building)?;
        self.with(|c| {
            let mut changed = 0;
            for f in from {
                changed += c.execute(
                    "UPDATE spec_tasks SET state = ?4, session_id = ?5, reason = NULL, \
                     start_id = NULL, updated_at = ?6 \
                     WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3",
                    params![id, task, f, TaskState::Building, session, now],
                )?;
            }
            Ok(changed > 0)
        })
    }

    pub fn set_start(&self, id: &str, task: &str, at: TaskState, start: Option<&str>) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET start_id = ?4 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3",
                params![id, task, at, start],
            )
            .map(|n| n > 0)
        })
    }

    pub fn claim_reviewer_start(&self, id: &str, task: &str, start: &str) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET start_id = ?4 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3 \
                 AND reviewer_id IS NULL AND review_id IS NULL AND start_id IS NULL",
                params![id, task, TaskState::Review, start],
            )
            .map(|n| n > 0)
        })
    }

    pub fn drop_lost_reviewer_start(&self, id: &str, task: &str, seen: Option<&str>) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET start_id = NULL \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3 \
                 AND reviewer_id IS NULL AND review_id IS NULL AND start_id IS ?4",
                params![id, task, TaskState::Review, seen],
            )
            .map(|n| n > 0)
        })
    }

    pub fn set_review(
        &self,
        id: &str,
        task: &str,
        head: Option<&str>,
        review: Option<&str>,
    ) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET review_id = ?5 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?3 \
                 AND (?4 IS NULL OR head = ?4)",
                params![id, task, TaskState::Review, head, review],
            )
            .map(|n| n > 0)
        })
    }

    pub fn set_submission(
        &self,
        id: &str,
        task: &str,
        session: &str,
        (branch, base, head): (&str, &str, &str),
        report: &str,
    ) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET branch = ?3, base = ?4, head = ?5, report = ?6, \
                 reviewer_id = NULL, \
                 review_id = CASE WHEN head = ?5 THEN review_id ELSE NULL END \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?7 AND session_id = ?8",
                params![
                    id,
                    task,
                    branch,
                    base,
                    head,
                    report,
                    TaskState::Building,
                    session
                ],
            )
            .map(|n| n > 0)
        })
    }

    pub fn report_stop(&self, id: &str, task: &str, session: &str, report: &str) -> Res<bool> {
        self.with(|c| {
            c.execute(
                "UPDATE spec_tasks SET report = ?3 \
                 WHERE spec_id = ?1 AND task_id = ?2 AND state = ?4 AND session_id = ?5",
                params![id, task, report, TaskState::Stopped, session],
            )
            .map(|n| n > 0)
        })
    }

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

    pub fn live_builds(&self) -> Res<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT spec_id FROM spec_tasks WHERE state NOT IN (?1, ?2, ?3)",
            )?
            .query_map(
                params![TaskState::Landed, TaskState::Stopped, TaskState::Withdrawn],
                |r| r.get(0),
            )?
            .collect()
        })
    }
}
