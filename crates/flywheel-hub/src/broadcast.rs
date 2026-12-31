use crate::agent::SessionKind;
use crate::hub::{Hub, HubError};
use crate::queue::Delivery;
use crate::state::{SessionRecord, SessionState, StateError, new_id};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_TARGETS: usize = 64;
pub const MAX_LABEL_TARGETS: usize = 1000;
pub const MAX_RECIPIENTS: usize = 1024;
const HEADER_NAMES: usize = 8;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BroadcastRequest {
    #[serde(default)]
    pub targets: Vec<String>,
    pub text: String,
    #[serde(default)]
    pub header: bool,
    #[serde(default)]
    pub recipients: Vec<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(skip)]
    pub into_turn: bool,
    #[serde(skip)]
    pub ask_since: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Sent,
    Queued,
    Refused,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetResult {
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SessionKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub result: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub sent: usize,
    pub queued: usize,
    pub refused: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Broadcast {
    pub id: String,
    pub at: DateTime<Utc>,
    pub bytes: usize,
    pub header: bool,
    pub counts: Counts,
    pub results: Vec<TargetResult>,
}

enum Resolved {
    Sessions(Vec<SessionRecord>),
    Refused(String),
}

impl TargetResult {
    pub(crate) fn sent(record: &SessionRecord) -> Self {
        Self {
            result: Outcome::Sent,
            ..Self::about(&record.id, Some(record))
        }
    }

    fn refused(target: &str, record: Option<&SessionRecord>, why: String) -> Self {
        let mut result = Self::about(target, record);
        result.result = Outcome::Refused;
        result.why = Some(why);
        result
    }

    fn about(target: &str, record: Option<&SessionRecord>) -> Self {
        Self {
            target: target.to_owned(),
            session_id: record.map(|r| r.id.clone()),
            session: record.map(|r| r.name.clone()),
            kind: record.map(|r| r.kind),
            workspace_id: record.map(|r| r.workspace_id.clone()),
            result: Outcome::Refused,
            why: None,
            item: None,
            pending: None,
        }
    }
}

pub fn header(names: &[&str]) -> String {
    let n = names.len();
    let mut shown: Vec<&str> = names.iter().take(HEADER_NAMES).copied().collect();
    let more = n.saturating_sub(HEADER_NAMES);
    let more = (more > 0).then(|| format!("+{more} more"));
    if let Some(more) = &more {
        shown.push(more);
    }
    format!(
        "Broadcast to {n} agent session{} ({}):",
        if n == 1 { "" } else { "s" },
        shown.join(", ")
    )
}

impl Hub {
    fn broadcast_resolve(&self, selector: &str) -> Resolved {
        let store = self.store();
        let sessions = store.sessions();
        let workspaces = store.workspaces();
        let session = crate::script::find_by(
            sessions,
            |s| (s.id.as_str(), s.name.as_str()),
            selector,
            "session",
        );
        let workspace = crate::script::find_by(
            workspaces,
            |w| (w.id.as_str(), w.name.as_str()),
            selector,
            "workspace",
        );
        let workspace = match (session, workspace) {
            (Err(why), _) | (_, Err(why)) => return Resolved::Refused(why),
            (Ok(None), Ok(None)) => {
                return Resolved::Refused(format!(
                    "no session or workspace matches {:?} (id, id prefix, or name)",
                    selector.trim()
                ));
            }
            (Ok(Some(s)), Ok(None)) => return Resolved::Sessions(vec![s.clone()]),
            (Ok(Some(s)), Ok(Some(w))) => {
                let selector = selector.trim();
                if s.id == selector {
                    return Resolved::Sessions(vec![s.clone()]);
                }
                if w.id != selector {
                    return Resolved::Refused(format!(
                        "{selector:?} names both session {} and workspace {} ({}): use an id",
                        s.label(),
                        w.name,
                        w.id
                    ));
                }
                w
            }
            (Ok(None), Ok(Some(w))) => w,
        };
        let agents = Self::workspace_agents(sessions, &workspace.id);
        if agents.is_empty() {
            Resolved::Refused(format!(
                "workspace {} has no Claude Code, Codex or Gemini session (exited ones aside)",
                workspace.name
            ))
        } else {
            Resolved::Sessions(agents)
        }
    }

    fn workspace_agents(sessions: &[SessionRecord], workspace_id: &str) -> Vec<SessionRecord> {
        sessions
            .iter()
            .filter(|s| {
                s.workspace_id == workspace_id
                    && s.kind.is_agent()
                    && !matches!(s.state, SessionState::Exited { .. })
            })
            .cloned()
            .collect()
    }

    pub fn broadcast(&self, request: &BroadcastRequest) -> Result<Broadcast, HubError> {
        let text = crate::queue::validate_text(&request.text)?;
        let selectors: Vec<&str> = request
            .targets
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();
        let terms = crate::labels::parse_terms(&[request.label.clone().unwrap_or_default()])?;
        if selectors.is_empty() && terms.is_empty() {
            return Err(StateError::Invalid(
                "name the sessions or workspaces to send to, or a label".into(),
            )
            .into());
        }
        if selectors.len() > MAX_TARGETS {
            return Err(StateError::Invalid(format!(
                "{} targets: at most {MAX_TARGETS} per broadcast",
                selectors.len()
            ))
            .into());
        }
        let mut refused = Vec::new();
        let mut targets: Vec<(String, SessionRecord)> = Vec::new();
        for selector in &selectors {
            match self.broadcast_resolve(selector) {
                Resolved::Refused(why) => refused.push(TargetResult::refused(selector, None, why)),
                Resolved::Sessions(found) => {
                    for record in found {
                        if !targets.iter().any(|(_, t)| t.id == record.id) {
                            targets.push(((*selector).to_owned(), record));
                        }
                    }
                }
            }
        }
        if targets.len() > MAX_TARGETS {
            return Err(StateError::Invalid(format!(
                "those name {} sessions: at most {MAX_TARGETS} per broadcast",
                targets.len()
            ))
            .into());
        }
        if !terms.is_empty() {
            let selector = crate::labels::query_value(&terms);
            let labelled: Vec<SessionRecord> = self
                .sessions_labelled(None, &terms)
                .into_iter()
                .map(|v| v.record)
                .filter(|r| r.kind.is_agent() && !matches!(r.state, SessionState::Exited { .. }))
                .collect();
            if labelled.len() > MAX_LABEL_TARGETS {
                return Err(StateError::Invalid(format!(
                    "{selector} selects {} sessions: at most {MAX_LABEL_TARGETS} per broadcast",
                    labelled.len()
                ))
                .into());
            }
            if labelled.is_empty() {
                refused.push(TargetResult::refused(
                    &selector,
                    None,
                    "no running agent session has those labels".to_owned(),
                ));
            }
            for record in labelled {
                if !targets.iter().any(|(_, t)| t.id == record.id) {
                    targets.push((selector.clone(), record));
                }
            }
        }
        let prompt = if request.header {
            let given: Vec<&str> = request
                .recipients
                .iter()
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .collect();
            if given.len() > MAX_RECIPIENTS {
                return Err(StateError::Invalid(format!(
                    "{} recipients: the header names at most {MAX_RECIPIENTS}",
                    given.len()
                ))
                .into());
            }
            let names: Vec<&str> = if given.is_empty() {
                targets
                    .iter()
                    .filter(|(_, r)| r.runs_agent())
                    .map(|(_, r)| r.name.as_str())
                    .collect()
            } else {
                given
            };
            let prompt = format!("{}\n\n{text}", header(&names));
            crate::queue::validate_text(&prompt).map_err(|_| {
                StateError::Invalid(format!(
                    "with the header the prompt is {} bytes ({} of them yours); at most {} are queued: shorten it or send it without the header",
                    prompt.len(),
                    text.len(),
                    crate::queue::MAX_TEXT_BYTES
                ))
            })?
        } else {
            text
        };
        let id = new_id();
        let mut results = Vec::with_capacity(targets.len() + refused.len());
        for (selector, record) in &targets {
            let mut result = TargetResult::about(selector, Some(record));
            let delivery = match request.ask_since {
                Some(since) => {
                    self.send_or_queue_answer(&record.id, &prompt, since, request.into_turn)
                }
                None => self.send_or_queue_from(&record.id, &prompt, None, request.into_turn),
            };
            match delivery {
                Ok(Delivery::Pasted { .. }) => result.result = Outcome::Sent,
                Ok(Delivery::Queued { item, why, pending }) => {
                    result.result = Outcome::Queued;
                    result.why = Some(why);
                    result.item = Some(item);
                    result.pending = Some(pending);
                }
                Err(e) => result = TargetResult::refused(selector, Some(record), e.to_string()),
            }
            results.push(result);
        }
        results.extend(refused);
        let mut counts = Counts::default();
        for r in &results {
            match r.result {
                Outcome::Sent => counts.sent += 1,
                Outcome::Queued => counts.queued += 1,
                Outcome::Refused => counts.refused += 1,
            }
        }
        let broadcast = Broadcast {
            id,
            at: Utc::now(),
            bytes: prompt.len(),
            header: request.header,
            counts,
            results,
        };
        eprintln!(
            "fw hub: broadcast {}: {} target(s), {} bytes -> {} sent, {} queued, {} refused",
            &broadcast.id[..8],
            broadcast.results.len(),
            broadcast.bytes,
            counts.sent,
            counts.queued,
            counts.refused
        );
        self.emit_lifecycle("broadcast.sent", self.broadcast_event(&broadcast, &prompt));
        Ok(broadcast)
    }

    fn broadcast_event(&self, broadcast: &Broadcast, prompt: &str) -> Value {
        let targets: Vec<Value> = broadcast
            .results
            .iter()
            .map(|r| {
                let session = r
                    .session_id
                    .as_deref()
                    .and_then(|id| self.event_session(id))
                    .unwrap_or(Value::Null);
                json!({
                    "target": r.target,
                    "session": session,
                    "result": r.result,
                    "why": r.why,
                })
            })
            .collect();
        let mut workspaces: Vec<&str> = broadcast
            .results
            .iter()
            .filter_map(|r| r.workspace_id.as_deref())
            .collect();
        workspaces.sort_unstable();
        workspaces.dedup();
        let workspace = match workspaces.as_slice() {
            [one] => self
                .workspace(one)
                .ok()
                .map(|w| json!({ "id": w.id, "name": w.name })),
            _ => None,
        };
        json!({
            "broadcast": {
                "id": broadcast.id,
                "text": crate::queue::event_text(prompt),
                "bytes": broadcast.bytes,
                "header": broadcast.header,
                "counts": broadcast.counts,
            },
            "workspace": workspace,
            "targets": targets,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_names_every_target_up_to_a_few() {
        assert_eq!(header(&["a"]), "Broadcast to 1 agent session (a):");
        assert_eq!(
            header(&["api-1", "api-2", "web"]),
            "Broadcast to 3 agent sessions (api-1, api-2, web):"
        );
        let many: Vec<String> = (1..=11).map(|i| format!("s{i}")).collect();
        let names: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(
            header(&names),
            "Broadcast to 11 agent sessions (s1, s2, s3, s4, s5, s6, s7, s8, +3 more):"
        );
    }

    #[test]
    fn outcomes_serialize_as_words() {
        assert_eq!(serde_json::to_value(Outcome::Sent).unwrap(), "sent");
        assert_eq!(serde_json::to_value(Outcome::Queued).unwrap(), "queued");
        assert_eq!(serde_json::to_value(Outcome::Refused).unwrap(), "refused");
    }
}
