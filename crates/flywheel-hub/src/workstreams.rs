//! The fleet by workstream (backlog #16, #37): each lead with every agent
//! session under it, one card, so "where do we stand?" is on screen. A
//! card's headline is built from evidence the hub witnessed, never from
//! what an agent says of itself: how many sessions are in each state,
//! how many have commits on their branch, how many of those are reviewed
//! at their head, uncommitted work, what it cost, and what the lead is on
//! (its declared plan's current step, else its turn's title).
//!
//! Pure: the hub gathers [`Member`]s (`hub::workstreams`), this folds them.

use serde::Serialize;

/// One agent session, as the board needs it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Member {
    pub id: String,
    pub name: String,
    /// The session it hangs under (its effective parent), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Its state: working, asking, blocked, failed, done, idle, ended.
    pub state: String,
    /// What it is on: its plan's current step, else its turn's title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
    /// Its worktree branch, when it works on one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Commits on its branch its base lacks.
    pub ahead: u32,
    /// Changed and untracked files not committed.
    pub dirty: u32,
    /// Of `ahead`, how many a passing review covers (`None`: not looked
    /// up: no branch, or nothing ahead).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// When it last did anything (unix ms).
    pub last: i64,
}

impl Member {
    /// How far its work has come, witnessed: `uncommitted`, `committed`,
    /// `reviewed` (every commit ahead covered), or `none`.
    pub fn step(&self) -> &'static str {
        match (self.ahead, self.reviewed) {
            (0, _) if self.dirty > 0 => "uncommitted",
            (0, _) => "none",
            (n, Some(r)) if r >= n => "reviewed",
            _ => "committed",
        }
    }
}

/// A lead and every session under it (a session with none under it and
/// no parent is a workstream of one).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Workstream {
    pub lead: Member,
    /// Everyone under the lead, the most urgent first.
    pub members: Vec<Member>,
    /// The one line that says where it stands.
    pub headline: String,
    /// Sessions in it (the lead too) by state.
    pub states: Vec<(String, u32)>,
    /// Sessions with commits ahead, and of those, fully reviewed.
    pub committed: u32,
    pub reviewed: u32,
    /// Sessions with uncommitted work.
    pub uncommitted: u32,
    pub cost_usd: f64,
    pub last: i64,
}

/// The order states are told in, the most urgent first.
const STATE_ORDER: [&str; 7] = [
    "blocked", "asking", "failed", "working", "done", "idle", "ended",
];

fn rank(state: &str) -> usize {
    STATE_ORDER
        .iter()
        .position(|s| *s == state)
        .unwrap_or(STATE_ORDER.len())
}

/// Fold `members` into workstreams: one per root (a member whose parent
/// is not among them), with every member under it; the one needing the
/// operator most first, then the most recently active.
pub fn build(members: Vec<Member>) -> Vec<Workstream> {
    let ids: std::collections::HashSet<&str> = members.iter().map(|m| m.id.as_str()).collect();
    let root_of = |member: &Member| -> String {
        let mut at = member;
        let mut seen = 0;
        while let Some(parent) = at.parent.as_deref().filter(|p| ids.contains(p)) {
            at = members.iter().find(|m| m.id == parent).expect("listed");
            seen += 1;
            if seen > members.len() {
                break;
            }
        }
        at.id.clone()
    };
    let roots: Vec<(String, String)> = members.iter().map(|m| (m.id.clone(), root_of(m))).collect();
    let mut streams: Vec<Workstream> = Vec::new();
    for member in members
        .iter()
        .filter(|m| roots.iter().any(|(id, r)| *id == m.id && *r == m.id))
    {
        let mut under: Vec<Member> = members
            .iter()
            .filter(|m| {
                m.id != member.id && roots.iter().any(|(id, r)| *id == m.id && *r == member.id)
            })
            .cloned()
            .collect();
        under.sort_by(|a, b| {
            rank(&a.state)
                .cmp(&rank(&b.state))
                .then(b.last.cmp(&a.last))
        });
        streams.push(fold(member.clone(), under));
    }
    streams.sort_by(|a, b| {
        let urgent = |w: &Workstream| {
            std::iter::once(&w.lead)
                .chain(&w.members)
                .map(|m| rank(&m.state))
                .min()
                .unwrap_or(STATE_ORDER.len())
        };
        urgent(a).cmp(&urgent(b)).then(b.last.cmp(&a.last))
    });
    streams
}

fn fold(lead: Member, members: Vec<Member>) -> Workstream {
    let all: Vec<&Member> = std::iter::once(&lead).chain(&members).collect();
    let mut states: Vec<(String, u32)> = Vec::new();
    for member in &all {
        match states.iter_mut().find(|(s, _)| *s == member.state) {
            Some((_, n)) => *n += 1,
            None => states.push((member.state.clone(), 1)),
        }
    }
    states.sort_by_key(|(s, _)| rank(s));
    let committed = all.iter().filter(|m| m.ahead > 0).count() as u32;
    let reviewed = all.iter().filter(|m| m.step() == "reviewed").count() as u32;
    let uncommitted = all.iter().filter(|m| m.dirty > 0).count() as u32;
    let cost_usd = all
        .iter()
        .filter_map(|m| m.cost_usd)
        .fold(0.0, |a, b| a + b);
    let last = all.iter().map(|m| m.last).max().unwrap_or(0);
    let headline = headline(&lead, &members, &states, committed, reviewed, uncommitted);
    Workstream {
        lead,
        members,
        headline,
        states,
        committed,
        reviewed,
        uncommitted,
        cost_usd,
        last,
    }
}

/// "On: <the lead's step>. 4 sessions: 1 asking, 2 working, 1 done; 3
/// with commits (1 reviewed), 1 uncommitted."
fn headline(
    lead: &Member,
    members: &[Member],
    states: &[(String, u32)],
    committed: u32,
    reviewed: u32,
    uncommitted: u32,
) -> String {
    let mut parts = Vec::new();
    if let Some(doing) = lead.doing.as_deref().filter(|d| !d.trim().is_empty()) {
        let doing = one_line(doing, 80);
        parts.push(format!("On: {}.", doing.trim_end_matches(['.', ':', ';'])));
    }
    let said: Vec<String> = states.iter().map(|(s, n)| format!("{n} {s}")).collect();
    let total = members.len() + 1;
    parts.push(if total == 1 {
        format!("{}.", said.join(""))
    } else {
        format!("{total} sessions: {}.", said.join(", "))
    });
    let mut work = Vec::new();
    if committed > 0 {
        work.push(format!("{committed} with commits ({reviewed} reviewed)"));
    }
    if uncommitted > 0 {
        work.push(format!("{uncommitted} uncommitted"));
    }
    if !work.is_empty() {
        parts.push(format!("{}.", work.join(", ")));
    }
    parts.join(" ")
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max - 1).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: &str, parent: Option<&str>, state: &str) -> Member {
        Member {
            id: id.into(),
            name: id.into(),
            parent: parent.map(Into::into),
            state: state.into(),
            doing: None,
            branch: None,
            ahead: 0,
            dirty: 0,
            reviewed: None,
            cost_usd: None,
            last: 0,
        }
    }

    #[test]
    fn a_lead_and_everyone_under_it_are_one_workstream_told_from_evidence() {
        let mut lead = member("lead", None, "working");
        lead.doing = Some("Land the retry milestone.".into());
        lead.cost_usd = Some(4.0);
        let mut w1 = member("w1", Some("lead"), "done");
        w1.ahead = 3;
        w1.reviewed = Some(3);
        w1.cost_usd = Some(1.5);
        let mut w2 = member("w2", Some("lead"), "asking");
        w2.ahead = 2;
        w2.reviewed = Some(1);
        w2.last = 9;
        let mut r = member("rev", Some("w2"), "working");
        r.dirty = 1;
        let solo = member("solo", None, "idle");
        // A parent no longer listed: a root of its own.
        let orphan = member("orphan", Some("gone"), "done");
        let streams = build(vec![solo, w1, lead, w2, r, orphan]);
        assert_eq!(streams.len(), 3);
        let first = &streams[0];
        assert_eq!(first.lead.id, "lead", "an asking member puts it first");
        let names: Vec<&str> = first.members.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(names, ["w2", "rev", "w1"], "most urgent first");
        assert_eq!(
            first.headline,
            "On: Land the retry milestone. 4 sessions: 1 asking, 2 working, 1 done. \
             2 with commits (1 reviewed), 1 uncommitted."
        );
        assert_eq!(
            (first.committed, first.reviewed, first.uncommitted),
            (2, 1, 1)
        );
        assert!((first.cost_usd - 5.5).abs() < 1e-9);
        assert_eq!(first.members[0].step(), "committed");
        assert_eq!(first.members[2].step(), "reviewed");
        assert_eq!(first.members[1].step(), "uncommitted");
        assert_eq!(streams[1].lead.id, "orphan");
        assert_eq!(streams[1].headline, "1 done.");
        assert_eq!(streams[2].lead.id, "solo");
    }
}
