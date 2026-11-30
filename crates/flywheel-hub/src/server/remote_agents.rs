//! Agent tools across machines (vision M9, spec 00095): a lead's
//! `start_session {machine}` opens its child on another registered hub;
//! the lead messages, checks on, and ends that child through the machine
//! link; the child's messages to its lead go back over the link the other
//! way. The child's report and every event reach the lead's hub through
//! telemetry forwarding (`[telemetry] upstream`), so the lead's children
//! watch hears them as it does a local child's.
//!
//! Every call runs on a blocking thread (the agent tools take the hub's
//! locks), so it drives the async machine link with the runtime's handle.

use crate::hub::{AgentStart, Hub};
use crate::machines::{Machine, Machines};
use crate::state::RemoteChild;
use std::sync::Arc;
use std::time::Duration;

/// How long a start there may take (it cuts a worktree, after a fetch).
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// A message, a status read, an end request.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Handle::current().block_on(future)
}

/// `method path` on `machine` with a JSON body: the status and the
/// answer's JSON (an error's `error` text when it has one).
fn call(
    machine: &Machine,
    method: reqwest::Method,
    path: &str,
    body: Option<&serde_json::Value>,
    timeout: Duration,
) -> Result<(u16, serde_json::Value), String> {
    let body = body.map(|b| (b.to_string().into_bytes(), "application/json".to_owned()));
    run(async {
        let response = machine
            .send(method, path, body, timeout)
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        Ok((status, json))
    })
}

fn error_text(json: &serde_json::Value, status: u16) -> String {
    json.get("error")
        .and_then(|e| e.as_str())
        .map_or_else(|| format!("HTTP {status}"), str::to_owned)
}

/// Running agent sessions on `machine` (its load), or why it cannot say.
fn load(machine: &Machine) -> Result<usize, String> {
    let (status, json) = call(
        machine,
        reqwest::Method::GET,
        "/api/sessions",
        None,
        CALL_TIMEOUT,
    )?;
    if status != 200 {
        return Err(error_text(&json, status));
    }
    Ok(json["sessions"]
        .as_array()
        .map(|sessions| {
            sessions
                .iter()
                .filter(|s| s["kind"] != "shell" && s["state"] == "running")
                .count()
        })
        .unwrap_or(0))
}

/// A session id another hub answered with, safe in a request path.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `caller`'s `start_session` on `machine` (a name, or `auto`).
pub(super) fn start(
    hub: &Arc<Hub>,
    machines: &Machines,
    caller: &str,
    machine: &str,
    start: &AgentStart,
) -> Result<String, String> {
    let request = hub
        .remote_start_request(caller, start)
        .map_err(|e| e.to_string())?;
    let candidates: Vec<Arc<Machine>> = if machine == "auto" {
        let mut loaded: Vec<(usize, Arc<Machine>)> = machines
            .list()
            .into_iter()
            .filter_map(|m| load(&m).ok().map(|n| (n, m)))
            .collect();
        loaded.sort_by_key(|(n, m)| (*n, m.name().to_owned()));
        if loaded.is_empty() {
            return Err(
                "no registered machine answers (`fw hub machine ls`; `fw hub machine test NAME`)"
                    .into(),
            );
        }
        loaded.into_iter().map(|(_, m)| m).collect()
    } else {
        vec![machines.get(machine).ok_or_else(|| {
            format!("no machine {machine:?} (`fw hub machine ls` lists them; or auto)")
        })?]
    };
    let mut refusals = Vec::new();
    for m in candidates {
        let Some(hub_id) = m.record().hub_id.clone() else {
            refusals.push(format!(
                "{}: its hub id is unknown (`fw hub machine test {}`)",
                m.name(),
                m.name()
            ));
            continue;
        };
        match call(
            &m,
            reqwest::Method::POST,
            "/api/sessions",
            Some(&request.body),
            START_TIMEOUT,
        ) {
            Ok((201, view)) => {
                let id = view["id"].as_str().unwrap_or_default().to_owned();
                if !plain_id(&id) {
                    hub.remote_start_unknown(request);
                    return Err(format!(
                        "{} answered the start with no usable session id: check its sessions",
                        m.name()
                    ));
                }
                let name = view["name"].as_str().unwrap_or(&request.name).to_owned();
                hub.remote_started(request, &hub_id, &id);
                return Ok(format!(
                    "Started {name} (id {id}) on machine {machine}, opened by you, in a new \
                     worktree there cut from your pushed branch. Its report (its closing \
                     message) wakes you through your children watch once {machine} forwards its \
                     telemetry here ([telemetry] upstream); message, check, or end it by its id. \
                     It pushes its branch to origin for you to merge.",
                    machine = m.name(),
                ));
            }
            Ok((status, json)) => {
                refusals.push(format!("{}: {}", m.name(), error_text(&json, status)))
            }
            // No answer: it may have started there, so it counts, and no
            // other machine is tried (that could start it twice).
            Err(e) => {
                hub.remote_start_unknown(request);
                return Err(format!(
                    "{}: {e}. It may have started there: check that machine's sessions before \
                     starting it again",
                    m.name()
                ));
            }
        }
    }
    Err(format!(
        "not started on any machine: {}",
        refusals.join("; ")
    ))
}

/// The machine `caller`'s child `to` (its id there, or its name) runs on,
/// among the children it started there: the machine and the child.
fn child_on(
    hub: &Hub,
    machines: &Machines,
    caller: &str,
    to: &str,
) -> Option<Result<(Arc<Machine>, RemoteChild), String>> {
    let child = hub.remote_child(caller, to)?;
    Some(
        machines
            .by_hub_id(&child.hub_id)
            .map(|m| (m, child.clone()))
            .ok_or_else(|| {
                format!(
                    "{} runs on hub {}, which is no longer a registered machine here",
                    child.name, child.hub_id
                )
            }),
    )
}

/// Queue `text` for session `id` on `machine`, naming who sent it.
fn queue(
    machine: &Machine,
    id: &str,
    from: &str,
    text: &str,
    topic: Option<&str>,
) -> Result<(), String> {
    let mut body = serde_json::json!({ "text": format!("{from}\n\n{text}") });
    if let Some(topic) = topic {
        body["topic"] = topic.into();
    }
    match call(
        machine,
        reqwest::Method::POST,
        &format!("/api/sessions/{id}/queue"),
        Some(&body),
        CALL_TIMEOUT,
    )? {
        (201 | 200, _) => Ok(()),
        (status, json) => Err(error_text(&json, status)),
    }
}

fn sender_line(hub: &Hub, caller: &str) -> String {
    let name = hub
        .store()
        .session(caller)
        .map(|r| r.name.clone())
        .unwrap_or_else(|_| caller.to_owned());
    format!(
        "[Message from agent session {name} (id {caller}) on hub {}]",
        hub.telemetry().host()
    )
}

/// A lead's `message_session` to its child on another machine; `None`
/// when `to` is no such child.
pub(super) fn message_child(
    hub: &Hub,
    machines: &Machines,
    caller: &str,
    to: &str,
    text: &str,
    topic: Option<&str>,
) -> Option<Result<String, String>> {
    let found = child_on(hub, machines, caller, to)?;
    Some(found.and_then(|(m, child)| {
        queue(&m, &child.session, &sender_line(hub, caller), text, topic)?;
        Ok(format!(
            "Queued for {} on machine {}: it arrives as its next prompt.",
            child.name,
            m.name()
        ))
    }))
}

/// A child's `message_session` to its lead on another hub (`to` its
/// `fw.parent`); `None` when the caller's parent is on this hub or `to`
/// is not that parent.
pub(super) fn message_parent(
    hub: &Hub,
    machines: &Machines,
    caller: &str,
    to: &str,
    text: &str,
    topic: Option<&str>,
) -> Option<Result<String, String>> {
    let labels = hub.store().session(caller).ok()?.labels.clone();
    let parent_hub = labels.get(crate::labels::PARENT_HUB)?;
    let parent = labels.get(crate::labels::PARENT)?;
    if to.trim() != parent || !plain_id(parent) {
        return None;
    }
    Some(
        machines
            .by_hub_id(parent_hub)
            .ok_or_else(|| format!("your lead's hub {parent_hub} is not a registered machine here"))
            .and_then(|m| {
                queue(&m, parent, &sender_line(hub, caller), text, topic)?;
                Ok(format!(
                    "Queued for your lead {parent} on machine {}.",
                    m.name()
                ))
            }),
    )
}

/// A lead's `session_status` of its child on another machine, from the
/// telemetry forwarded here; `None` when `to` is no such child.
pub(super) fn status_child(
    hub: &Hub,
    machines: &Machines,
    caller: &str,
    to: &str,
) -> Option<Result<String, String>> {
    let found = child_on(hub, machines, caller, to)?;
    Some(found.map(|(m, child)| {
        let Some(s) = hub.remote_snapshot(caller, &child) else {
            return format!(
                "{} (id {}) on machine {}: no telemetry from it here yet (its machine forwards \
                 its events here when its [telemetry] upstream is this hub)",
                child.name,
                child.session,
                m.name()
            );
        };
        let mut lines = vec![format!(
            "{} (id {}) on machine {}: {}",
            child.name,
            child.session,
            m.name(),
            s.status
        )];
        if let Some(title) = &s.turn_title {
            lines.push(format!("turn: {title}"));
        }
        if let Some(plan) = &s.plan {
            lines.push(format!(
                "plan: {}",
                serde_json::to_string(plan).unwrap_or_default()
            ));
        }
        if let Some(ask) = &s.ask {
            lines.push(format!("asks: {}", ask.text));
        }
        lines.push(format!("turns {}, tools {}", s.turns, s.tools));
        lines.join("\n")
    }))
}

/// A lead's `end_session` of its child on another machine. `at_rest`:
/// closed there now (its worktree and branch kept), refused while it
/// works. `graceful`: its final prompt queued there; once its report
/// arrives, end it `at_rest`.
pub(super) fn end_child(
    hub: &Hub,
    machines: &Machines,
    caller: &str,
    to: &str,
    mode: crate::state::EndMode,
    final_prompt: Option<&str>,
    dry_run: bool,
) -> Option<Result<String, String>> {
    let found = child_on(hub, machines, caller, to)?;
    Some(found.and_then(|(m, child)| {
        let name = child.name.clone();
        if dry_run {
            return Ok(format!(
                "Dry run: {name} runs on machine {}; a {} end there {}. Nothing done.",
                m.name(),
                mode.as_str(),
                match mode {
                    crate::state::EndMode::AtRest =>
                        "closes it now unless it is working (its worktree and branch kept)",
                    crate::state::EndMode::Graceful =>
                        "queues its final prompt; end it at_rest after its report",
                    crate::state::EndMode::Force => "is refused (graceful, then at_rest)",
                }
            ));
        }
        match mode {
            crate::state::EndMode::AtRest => {
                let body = serde_json::json!({ "session": "remove" });
                match call(
                    &m,
                    reqwest::Method::POST,
                    &format!("/api/sessions/{}/close", child.session),
                    Some(&body),
                    START_TIMEOUT,
                )? {
                    (200, json) => {
                        hub.remote_child_ended(caller, &child.session);
                        Ok(format!(
                            "Ended {name} on machine {} ({}); its worktree and branch are kept \
                             there.",
                            m.name(),
                            json["text"].as_str().unwrap_or("closed")
                        ))
                    }
                    (status, json) => Err(error_text(&json, status)),
                }
            }
            crate::state::EndMode::Graceful => {
                let prompt = final_prompt.map(str::trim).filter(|p| !p.is_empty()).ok_or(
                    "a graceful end needs final_prompt: its last prompt (wrap up, commit, push, \
                     report)",
                )?;
                let text = format!(
                    "This is your final prompt: wrap up as it asks, push your branch, and end \
                     your turn with your report; do not start new work.\n\n{prompt}"
                );
                queue(
                    &m,
                    &child.session,
                    &sender_line(hub, caller),
                    &text,
                    Some("end"),
                )?;
                Ok(format!(
                    "Queued {name}'s final prompt on machine {}. Its report wakes you through \
                     your children watch; then end it with mode at_rest.",
                    m.name()
                ))
            }
            crate::state::EndMode::Force => {
                Err("force ends no session on another machine: use graceful, then at_rest".into())
            }
        }
    }))
}
