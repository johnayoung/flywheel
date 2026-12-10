use super::reduce::Snapshot;
use super::store::BatchRollup;
use serde::Serialize;

pub const WAIT_AFTER_MS: i64 = 45_000;
pub const LANE_CARDS_MAX: usize = 60;

pub const LANES: [(&str, &str); 5] = [
    ("needs", "Needs you"),
    ("moving", "Moving"),
    ("waiting", "Waiting on time"),
    ("finished", "Finished"),
    ("idle", "Idle"),
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Lane {
    pub id: &'static str,
    pub title: &'static str,
    pub count: u64,
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub project: String,
    pub cards: Vec<Card>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Card {
    pub why: String,
    pub since: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchRollup>,
}

#[derive(Debug, Clone, Default)]
pub struct Known {
    pub project: Option<String>,
    pub seen: Option<bool>,
}

pub fn place(snap: &Snapshot, seen: Option<bool>, now: i64) -> (&'static str, String, i64) {
    match snap.status.as_str() {
        "blocked" => {
            let on = match (&snap.blocked_on, &snap.blocked_tool) {
                (_, Some(tool)) => format!("permission: {tool}"),
                (Some(on), None) => serde_json::to_value(on)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "a dialog".to_owned()),
                (None, None) => "a dialog".to_owned(),
            };
            ("needs", format!("blocked on {on}"), snap.since)
        }
        "asking" => (
            "needs",
            snap.ask
                .as_ref()
                .map_or_else(|| "asks you something".to_owned(), |a| a.text.clone()),
            snap.since,
        ),
        "failed" => (
            "needs",
            format!(
                "turn failed: {}",
                snap.last_error.as_deref().unwrap_or("an error")
            ),
            snap.since,
        ),
        "working" => {
            let limited = snap
                .limited_at
                .filter(|at| snap.turn_started.is_none_or(|t| *at >= t));
            if let Some(at) = limited {
                return ("waiting", "rate limited".to_owned(), at);
            }
            if let Some(tool) = snap
                .tool
                .as_ref()
                .filter(|t| now - t.since >= WAIT_AFTER_MS)
            {
                let what = tool.summary.as_deref().unwrap_or(&tool.name);
                return ("waiting", format!("{}: {what}", tool.name), tool.since);
            }
            let doing = snap
                .plan
                .as_ref()
                .and_then(|p| p.current.clone())
                .or_else(|| {
                    snap.tool.as_ref().map(|t| match &t.summary {
                        Some(summary) => format!("{}: {summary}", t.name),
                        None => t.name.clone(),
                    })
                })
                .or_else(|| snap.turn_title.clone())
                .unwrap_or_else(|| "working".to_owned());
            ("moving", doing, snap.since)
        }
        "compacting" => ("moving", "compacting context".to_owned(), snap.since),
        "background" => {
            let plural = |n: u32, word: &str| match n {
                0 => None,
                1 => Some(format!("1 {word}")),
                n => Some(format!("{n} {word}s")),
            };
            let running: Vec<String> = [
                plural(snap.background.saturating_sub(snap.shells), "agent"),
                plural(snap.shells, "command"),
            ]
            .into_iter()
            .flatten()
            .collect();
            (
                "moving",
                format!("turn done, {} still running", running.join(", ")),
                snap.since,
            )
        }
        "done" if seen != Some(true) => (
            "finished",
            snap.turn_title
                .clone()
                .unwrap_or_else(|| "its turn finished".to_owned()),
            snap.since,
        ),
        "done" => ("idle", "looked at".to_owned(), snap.since),
        "ended" => ("idle", "ended".to_owned(), snap.since),
        _ => ("idle", "no prompt yet".to_owned(), snap.since),
    }
}

fn place_batch(batch: &BatchRollup) -> (&'static str, String) {
    let count = |status: &str| {
        batch
            .counts
            .iter()
            .find(|c| c.status == status)
            .map_or(0, |c| c.sessions)
    };
    let working = count("working");
    let runs = if batch.sessions == 1 { "run" } else { "runs" };
    let mut why = if working > 0 {
        format!("{working} of {} {runs} working", batch.sessions)
    } else {
        format!("{} {runs} done", batch.sessions)
    };
    if batch.over_budget {
        why.push_str(", over budget");
    }
    (if working > 0 { "moving" } else { "finished" }, why)
}

pub fn project_of(dir: Option<&str>) -> String {
    let Some(dir) = dir
        .map(|d| d.trim_end_matches('/'))
        .filter(|d| !d.is_empty())
    else {
        return "elsewhere".to_owned();
    };
    let parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    if parts
        .windows(2)
        .any(|w| w[0] == ".flywheel" && w[1] == "projects")
    {
        return "fw worker".to_owned();
    }
    if let Some(repo) = parts
        .iter()
        .rev()
        .find_map(|p| p.strip_suffix(".worktrees"))
    {
        return repo.to_owned();
    }
    parts
        .last()
        .map_or_else(|| dir.to_owned(), |p| (*p).to_owned())
}

pub fn lanes(sessions: Vec<(Snapshot, Known)>, batches: Vec<BatchRollup>, now: i64) -> Vec<Lane> {
    let mut placed: Vec<Vec<(String, Card)>> = vec![Vec::new(); LANES.len()];
    let at = |id: &str| {
        LANES
            .iter()
            .position(|(l, _)| *l == id)
            .unwrap_or(LANES.len() - 1)
    };
    for (snap, known) in sessions {
        let (lane, why, since) = place(&snap, known.seen, now);
        let project = known
            .project
            .unwrap_or_else(|| project_of(snap.dir.as_deref()));
        placed[at(lane)].push((
            project,
            Card {
                why,
                since,
                session: Some(snap),
                batch: None,
            },
        ));
    }
    for batch in batches {
        let (lane, why) = place_batch(&batch);
        placed[at(lane)].push((
            "captured runs".to_owned(),
            Card {
                why,
                since: batch.last_ts,
                session: None,
                batch: Some(batch),
            },
        ));
    }
    LANES
        .iter()
        .zip(placed)
        .map(|((id, title), mut cards)| {
            let count = cards.len() as u64;
            if *id == "needs" || *id == "finished" {
                cards.sort_by_key(|(_, c)| c.since);
            } else {
                cards.sort_by_key(|(_, c)| std::cmp::Reverse(c.since));
            }
            cards.truncate(LANE_CARDS_MAX);
            let mut groups: Vec<Group> = Vec::new();
            for (project, card) in cards {
                match groups.iter_mut().find(|g| g.project == project) {
                    Some(group) => group.cards.push(card),
                    None => groups.push(Group {
                        project,
                        cards: vec![card],
                    }),
                }
            }
            Lane {
                id,
                title,
                count,
                groups,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::reduce::ToolNow;

    fn snap(session: &str, status: &str, since: i64) -> Snapshot {
        let mut snap: Snapshot = serde_json::from_value(serde_json::json!({
            "host": "h", "session": session, "seq": 1, "status": status, "since": since,
            "last_ts": since, "turns": 1, "turn_tools": 0, "open_tools": 0, "tools": 0,
            "tool_errors": 0, "denied": 0, "subagents_active": 0, "subagents_total": 0,
            "errors": 0, "blocked_ms": 0, "waits": 0, "awaiting_ms": 0, "compactions": 0
        }))
        .unwrap();
        snap.dir = Some("/home/me/code/flywheel.worktrees/fix-lanes".to_owned());
        snap
    }

    #[test]
    fn each_status_finds_its_lane() {
        let now = 1_000_000;
        assert_eq!(place(&snap("a", "blocked", 0), None, now).0, "needs");
        assert_eq!(place(&snap("a", "asking", 0), None, now).0, "needs");
        assert_eq!(place(&snap("a", "failed", 0), None, now).0, "needs");
        let mut working = snap("a", "working", 0);
        working.turn_title = Some("Fix the lanes".into());
        assert_eq!(
            place(&working, None, now),
            ("moving", "Fix the lanes".into(), 0)
        );
        working.tool = Some(ToolNow {
            name: "Bash".into(),
            summary: Some("cargo test".into()),
            since: now - WAIT_AFTER_MS,
        });
        assert_eq!(
            place(&working, None, now),
            ("waiting", "Bash: cargo test".into(), now - WAIT_AFTER_MS)
        );
        working.tool.as_mut().unwrap().since = now - 1_000;
        assert_eq!(place(&working, None, now).0, "moving");
        working.turn_started = Some(10);
        working.limited_at = Some(20);
        assert_eq!(place(&working, None, now).0, "waiting");
        working.limited_at = Some(5);
        assert_eq!(place(&working, None, now).0, "moving");
        assert_eq!(place(&snap("a", "done", 0), None, now).0, "finished");
        assert_eq!(place(&snap("a", "done", 0), Some(false), now).0, "finished");
        assert_eq!(place(&snap("a", "done", 0), Some(true), now).0, "idle");
        assert_eq!(place(&snap("a", "ended", 0), None, now).0, "idle");
        assert_eq!(place(&snap("a", "idle", 0), None, now).0, "idle");
        assert_eq!(
            place(&snap("a", "compacting", 7), None, now),
            ("moving", "compacting context".into(), 7)
        );
        let mut background = snap("a", "background", 9);
        background.background = 2;
        assert_eq!(
            place(&background, None, now),
            ("moving", "turn done, 2 agents still running".into(), 9)
        );
        background.background = 2;
        background.shells = 1;
        assert_eq!(
            place(&background, None, now).1,
            "turn done, 1 agent, 1 command still running"
        );
    }

    #[test]
    fn projects_are_repositories_not_worktrees() {
        assert_eq!(project_of(Some("/c/flywheel.worktrees/fix")), "flywheel");
        assert_eq!(
            project_of(Some("/c/flywheel.worktrees/fix/crates/hub")),
            "flywheel"
        );
        assert_eq!(project_of(Some("/c/infrared/")), "infrared");
        assert_eq!(project_of(None), "elsewhere");
        assert_eq!(
            project_of(Some("/h/.flywheel/projects/8b/worktrees/landing-queue")),
            "fw worker"
        );
    }

    #[test]
    fn cards_are_grouped_by_project_with_the_longest_wait_first() {
        let mut other = snap("c", "asking", 50);
        other.dir = Some("/c/infrared".into());
        let sessions = vec![
            (snap("a", "asking", 300), Known::default()),
            (other, Known::default()),
            (snap("b", "asking", 100), Known::default()),
            (
                snap("d", "done", 10),
                Known {
                    project: Some("my workspace".into()),
                    seen: Some(false),
                },
            ),
        ];
        let lanes = lanes(sessions, Vec::new(), 1_000);
        let ids: Vec<&str> = lanes.iter().map(|l| l.id).collect();
        assert_eq!(ids, ["needs", "moving", "waiting", "finished", "idle"]);
        let needs = &lanes[0];
        assert_eq!(needs.count, 3);
        let groups: Vec<(&str, Vec<&str>)> = needs
            .groups
            .iter()
            .map(|g| {
                (
                    g.project.as_str(),
                    g.cards
                        .iter()
                        .map(|c| c.session.as_ref().unwrap().session.as_str())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            groups,
            [("infrared", vec!["c"]), ("flywheel", vec!["b", "a"])]
        );
        assert_eq!(lanes[3].groups[0].project, "my workspace");
    }
}
