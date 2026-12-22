use super::Row;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestSession {
    pub session_id: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestFanout {
    pub fanout_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<String>,
    pub passing: u64,
    pub candidates: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestWorkspace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub workspace: String,
    pub turns_finished: u64,
    pub commands_suggested: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    pub events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Digest {
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub turns_finished: u64,
    pub blocked_now: Vec<DigestSession>,
    pub fanouts_graded: Vec<DigestFanout>,
    pub commands_suggested: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    pub exited: u64,
    pub reviews: u64,
    pub events: u64,
    pub workspaces: Vec<DigestWorkspace>,
}

fn data_u64(row: &Row, key: &str) -> u64 {
    row.data.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn data_str(row: &Row, key: &str) -> Option<String> {
    row.data.get(key).and_then(Value::as_str).map(str::to_owned)
}

impl Digest {
    pub fn of(rows: &[Row], since: DateTime<Utc>, until: DateTime<Utc>) -> Self {
        let mut digest = Self {
            since,
            until,
            turns_finished: 0,
            blocked_now: Vec::new(),
            fanouts_graded: Vec::new(),
            commands_suggested: 0,
            cost_usd: 0.0,
            cost_estimated: false,
            exited: 0,
            reviews: 0,
            events: 0,
            workspaces: Vec::new(),
        };
        for row in rows {
            digest.events += 1;
            let (turns, commands, cost) = match row.kind.as_str() {
                "turn.finished" => (1, 0, 0.0),
                "commands.suggested" => (0, data_u64(row, "count"), 0.0),
                "usage" => (
                    0,
                    0,
                    row.data
                        .get("cost_usd")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                ),
                "session.exited" => {
                    digest.exited += 1;
                    (0, 0, 0.0)
                }
                "fanout.finished" => {
                    let Some(fanout_id) = data_str(row, "fanout_id") else {
                        continue;
                    };
                    digest.fanouts_graded.retain(|f| f.fanout_id != fanout_id);
                    digest.fanouts_graded.push(DigestFanout {
                        fanout_id,
                        name: data_str(row, "name").unwrap_or_default(),
                        workspace_id: row.workspace_id.clone(),
                        workspace: row.workspace.clone(),
                        winner: data_str(row, "winner"),
                        leader: data_str(row, "leader"),
                        passing: data_u64(row, "passing"),
                        candidates: data_u64(row, "candidates"),
                        machine: None,
                    });
                    (0, 0, 0.0)
                }
                kind if kind.starts_with("review.") && kind != "review.requested" => {
                    digest.reviews += 1;
                    (0, 0, 0.0)
                }
                _ => (0, 0, 0.0),
            };
            digest.turns_finished += turns;
            digest.commands_suggested += commands;
            let estimated =
                cost > 0.0 && row.data.get("cost_estimated").and_then(Value::as_bool) == Some(true);
            digest.cost_usd += cost;
            digest.cost_estimated |= estimated;
            if row.workspace_id.is_none() && row.workspace.is_none() {
                continue;
            }
            let workspace = row.workspace.clone().unwrap_or_default();
            let at = match digest
                .workspaces
                .iter()
                .position(|w| w.workspace_id == row.workspace_id && w.workspace == workspace)
            {
                Some(at) => at,
                None => {
                    digest.workspaces.push(DigestWorkspace {
                        workspace_id: row.workspace_id.clone(),
                        workspace,
                        turns_finished: 0,
                        commands_suggested: 0,
                        cost_usd: 0.0,
                        cost_estimated: false,
                        events: 0,
                        machine: None,
                    });
                    digest.workspaces.len() - 1
                }
            };
            let entry = &mut digest.workspaces[at];
            entry.turns_finished += turns;
            entry.commands_suggested += commands;
            entry.cost_usd += cost;
            entry.cost_estimated |= estimated;
            entry.events += 1;
        }
        digest.cost_usd = round_cents(digest.cost_usd);
        for w in &mut digest.workspaces {
            w.cost_usd = round_cents(w.cost_usd);
        }
        digest
    }

    pub fn is_empty(&self) -> bool {
        self.events == 0 && self.blocked_now.is_empty()
    }

    pub fn merge(&mut self, mut other: Digest, machine: &str) {
        let label = Some(machine.to_owned());
        self.turns_finished += other.turns_finished;
        self.commands_suggested += other.commands_suggested;
        self.cost_usd = round_cents(self.cost_usd + other.cost_usd);
        self.cost_estimated |= other.cost_estimated;
        self.exited += other.exited;
        self.reviews += other.reviews;
        self.events += other.events;
        for s in &mut other.blocked_now {
            s.machine.clone_from(&label);
        }
        for f in &mut other.fanouts_graded {
            f.machine.clone_from(&label);
        }
        for w in &mut other.workspaces {
            w.machine.clone_from(&label);
        }
        self.blocked_now.append(&mut other.blocked_now);
        self.fanouts_graded.append(&mut other.fanouts_graded);
        self.workspaces.append(&mut other.workspaces);
    }
}

pub fn round_cents(usd: f64) -> f64 {
    (usd * 10_000.0).round() / 10_000.0
}
