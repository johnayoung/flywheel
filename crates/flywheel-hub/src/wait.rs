use crate::endpoint::{Endpoint, EndpointArgs, Socket, client_id};
use crate::script::resolve;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde_json::Value;
use std::io::Write;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

pub const MET: i32 = 0;
pub const FAILED: i32 = 1;
pub const TIMED_OUT: i32 = 124;

pub const CHECK_FLOOR: Duration = Duration::from_secs(1);
const RECONNECT_WINDOW: Duration = Duration::from_secs(120);

enum Ended {
    Restart,
    Failed(String),
}

fn events_path() -> String {
    format!("/api/events?client={}", client_id("wait"))
}

/// What to wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Until {
    /// The agent finished a turn (unseen by this wait: any finished turn).
    Done,
    /// The agent waits on a person (a permission prompt, a question).
    Blocked,
    /// The agent is at rest: finished (`done`) or waiting for a prompt.
    Idle,
    /// The agent is busy.
    Working,
    /// The session's process ended (any session kind).
    Exit,
}

impl Until {
    fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Exit => "exit",
        }
    }

    fn goal(self) -> String {
        match self {
            Self::Exit => "exit".into(),
            other => format!("be {}", other.as_str()),
        }
    }

    fn met_by(self, status: &str) -> bool {
        match self {
            Self::Done => status == "done",
            Self::Blocked => status == "blocked",
            Self::Idle => matches!(status, "idle" | "done"),
            Self::Working => status == "working",
            Self::Exit => false,
        }
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct WaitArgs {
    /// Session id, unique id prefix, or name.
    #[arg(required_unless_present = "fleet", conflicts_with = "fleet")]
    session: Option<String>,
    /// The state to wait for (done/blocked/idle/working: agent sessions).
    #[arg(
        long,
        value_enum,
        required_unless_present = "fleet",
        conflicts_with = "fleet"
    )]
    until: Option<Until>,
    /// Wait for the first event in the hub's log that matches FILTER
    /// (`state=done|blocked children=lead team=web kind=review`, see `fw
    /// hub tail`); prints it and its cursor (resume with --after).
    #[arg(long, value_name = "FILTER")]
    fleet: Option<String>,
    /// With --fleet: only events after this cursor (default: from now).
    #[arg(long, value_name = "CURSOR", requires = "fleet")]
    after: Option<String>,
    /// With --fleet: print the event as JSON (with its `cursor`).
    #[arg(long, requires = "fleet")]
    json: bool,
    /// Give up after this many seconds (exit 124). Default: wait forever.
    #[arg(long, value_name = "SECS")]
    timeout: Option<f64>,
    /// Ignore the state the session is in when the wait starts: only a
    /// change after it counts (e.g. the turn a just-sent prompt starts,
    /// not the previous one's `done`).
    #[arg(long)]
    changed: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Met(String),
    TimedOut(String),
    Failed(String),
}

pub(crate) fn wait(args: &WaitArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let timeout = match args.timeout {
        Some(secs) if !(secs.is_finite() && secs >= 0.0) => {
            let _ = writeln!(
                err,
                "fw hub wait: --timeout must be a number of seconds >= 0"
            );
            return FAILED;
        }
        Some(secs) => Some(Duration::from_secs_f64(secs.min(1e9))),
        None => None,
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = writeln!(err, "fw hub wait: cannot start: {e}");
            return FAILED;
        }
    };
    if let Some(filter) = &args.fleet {
        return wait_fleet(args, filter, timeout, out, err);
    }
    let (Some(session), Some(until)) = (args.session.as_deref(), args.until) else {
        let _ = writeln!(
            err,
            "fw hub wait: name a SESSION and --until, or --fleet FILTER"
        );
        return FAILED;
    };
    let started = process_started();
    let start = Instant::now();
    let deadline = timeout.map(|t| start + t);
    let outcome = runtime.block_on(async {
        let endpoint = match Endpoint::resolve(&args.endpoint) {
            Ok(endpoint) => endpoint,
            Err(message) => return Outcome::Failed(message),
        };
        let setup_deadline = deadline.map(|d| d.max(start + CHECK_FLOOR));
        let started = endpoint.local_info().map(|_| started);
        run(
            &endpoint,
            session,
            until,
            Changed {
                after_baseline: args.changed,
                started,
            },
            deadline,
            setup_deadline,
        )
        .await
    });
    match outcome {
        Outcome::Met(what) => {
            let _ = writeln!(out, "{what}");
            MET
        }
        Outcome::TimedOut(message) => {
            let _ = writeln!(err, "fw hub wait: {message}");
            TIMED_OUT
        }
        Outcome::Failed(message) => {
            let _ = writeln!(err, "fw hub wait: {message}");
            FAILED
        }
    }
}

const FLEET_WAIT_SECS: u64 = 25;

fn wait_fleet(
    args: &WaitArgs,
    filter: &str,
    timeout: Option<Duration>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let found = (|| -> Result<Option<Value>, String> {
        crate::eventlog::Filter::parse(filter)?;
        let conn = Endpoint::resolve(&args.endpoint)?
            .with_timeout(Duration::from_secs(FLEET_WAIT_SECS + 15));
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        let mut after = args.after.clone().unwrap_or_else(|| "now".to_owned());
        loop {
            let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
            let wait = left.map_or(FLEET_WAIT_SECS, |l| l.as_secs().min(FLEET_WAIT_SECS));
            let page = conn.blocking_call(
                "GET",
                &format!(
                    "/api/log?filter={}&after={}&limit=1&wait={wait}",
                    crate::script::query_escape(filter),
                    crate::script::query_escape(&after)
                ),
                None,
            )?;
            if let Some(event) = page["events"].as_array().and_then(|e| e.first()) {
                return Ok(Some(event.clone()));
            }
            after = page["cursor"].as_str().unwrap_or(&after).to_owned();
            if left.is_some_and(|l| l.is_zero() || l.as_secs() == 0) {
                return Ok(None);
            }
        }
    })();
    match found {
        Ok(Some(event)) => {
            if args.json {
                let _ = writeln!(out, "{event}");
            } else {
                let who = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| event["session"].as_str().unwrap_or(""));
                let moved = event
                    .get("state")
                    .and_then(Value::as_str)
                    .map(|s| format!(" -> {s}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "{who} {}{moved}\ncursor {}",
                    event["kind"].as_str().unwrap_or(""),
                    event["cursor"].as_str().unwrap_or("")
                );
            }
            MET
        }
        Ok(None) => {
            let _ = writeln!(err, "fw hub wait: nothing matched {filter:?} in time");
            TIMED_OUT
        }
        Err(message) => {
            let _ = writeln!(err, "fw hub wait: {message}");
            FAILED
        }
    }
}

fn ended(record: &Value) -> Option<String> {
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    let live = record.get("live").is_some_and(|l| !l.is_null());
    let pid = record
        .get("live")
        .and_then(|l| l.get("pid"))
        .is_some_and(|p| !p.is_null());
    match state {
        "running" if live && pid => None,
        "running" if live => Some("exited".into()),
        "running" => Some("gone (no terminal on this hub)".into()),
        "exited" => Some(match record.get("signal").and_then(Value::as_str) {
            Some(signal) => format!("killed ({signal})"),
            None => format!(
                "exited {}",
                record
                    .get("code")
                    .and_then(Value::as_i64)
                    .map_or_else(|| "?".to_owned(), |c| c.to_string())
            ),
        }),
        other => Some(other.to_owned()),
    }
}

fn is_agent(record: &Value) -> bool {
    record
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(crate::agent::is_agent_name)
        && record.get("fallback_command").is_none_or(Value::is_null)
}

fn status_of(view: &Value) -> Option<(String, String)> {
    let status = view.get("status")?.as_str()?.to_owned();
    let since = view
        .get("since")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some((status, since))
}

fn process_started() -> DateTime<Utc> {
    process_age().map_or_else(Utc::now, |age| {
        Utc::now() - chrono::Duration::from_std(age).unwrap_or_default()
    })
}

#[cfg(target_os = "linux")]
fn process_age() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    // SAFETY: sysconf only reads a constant.
    let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    if hz == 0 {
        return None;
    }
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for clock_gettime to fill.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    let up = Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    );
    let began =
        Duration::from_secs(ticks / hz) + Duration::from_nanos((ticks % hz) * 1_000_000_000 / hz);
    up.checked_sub(began)
}

#[cfg(windows)]
fn process_age() -> Option<Duration> {
    crate::sys::process_age()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_age() -> Option<Duration> {
    None
}

#[derive(Debug, Clone, Copy)]
struct Changed {
    after_baseline: bool,
    started: Option<DateTime<Utc>>,
}

async fn run(
    endpoint: &Endpoint,
    query: &str,
    until: Until,
    changed: Changed,
    deadline: Option<Instant>,
    setup_deadline: Option<Instant>,
) -> Outcome {
    let setup = async {
        let retry_until = Instant::now() + RECONNECT_WINDOW;
        let mut delay = Duration::from_millis(200);
        loop {
            match start(endpoint).await {
                Ok(parts) => return Ok(parts),
                Err(Ended::Restart) if Instant::now() < retry_until => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
                Err(Ended::Restart) => {
                    return Err(format!(
                        "the hub restarted and did not come back within {}s",
                        RECONNECT_WINDOW.as_secs()
                    ));
                }
                Err(Ended::Failed(message)) => return Err(message),
            }
        }
    };
    let setup = match setup_deadline {
        Some(at) => match tokio::time::timeout_at(at, setup).await {
            Ok(result) => result,
            Err(_) => {
                return Outcome::TimedOut(format!(
                    "timed out reaching the hub at {} to wait for {query:?}",
                    endpoint.base()
                ));
            }
        },
        None => setup.await,
    };
    let (mut socket, sessions, snapshot) = match setup {
        Ok(parts) => parts,
        Err(message) => return Outcome::Failed(message),
    };
    let mut record = match resolve(&sessions, query, "session") {
        Ok(record) => record.clone(),
        Err(message) => return Outcome::Failed(message),
    };
    let id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let name = crate::script::session_label(&record);
    if until != Until::Exit && !is_agent(&record) {
        return Outcome::Failed(format!(
            "session {name} is not an agent session (no status to wait for); \
             --until exit works for any session"
        ));
    }
    let mut tracker = Tracker {
        until,
        changed,
        name,
        baseline: None,
        last: None,
    };
    if let Some(outcome) = tracker.on_record(&record, true) {
        return outcome;
    }
    if let Some(outcome) = tracker.on_status(snapshot.get("sessions").and_then(|s| s.get(&id))) {
        return outcome;
    }
    let watched = watch(endpoint, &mut socket, &id, &mut tracker, &mut record);
    let outcome = match deadline {
        Some(at) => tokio::time::timeout_at(at, watched).await.ok(),
        None => Some(watched.await),
    };
    outcome.unwrap_or_else(|| {
        let now = tracker.last.as_ref().map_or_else(
            || ended(&record).unwrap_or_else(|| "running".into()),
            |(status, _)| status.clone(),
        );
        Outcome::TimedOut(format!(
            "timed out waiting for {} to {} (now {now})",
            tracker.name,
            until.goal()
        ))
    })
}

async fn start(endpoint: &Endpoint) -> Result<(Socket, Vec<Value>, Value), Ended> {
    let failed = |message: String| {
        if crate::gate::handing_over(&message) {
            Ended::Restart
        } else {
            Ended::Failed(message)
        }
    };
    let mut socket = endpoint.websocket(&events_path()).await.map_err(failed)?;
    let sessions = endpoint.sessions().await.map_err(failed)?;
    loop {
        match next_event(&mut socket).await? {
            Some(event) if event.get("type").and_then(Value::as_str) == Some("snapshot") => {
                return Ok((socket, sessions, event));
            }
            _ => {}
        }
    }
}

async fn watch(
    endpoint: &Endpoint,
    socket: &mut Socket,
    id: &str,
    tracker: &mut Tracker,
    record: &mut Value,
) -> Outcome {
    loop {
        let event = match next_event(socket).await {
            Ok(Some(event)) => event,
            Ok(None) => continue,
            Err(Ended::Failed(message)) => return Outcome::Failed(message),
            Err(Ended::Restart) => {
                if let Some(outcome) = resume(endpoint, socket, id, tracker, record).await {
                    return outcome;
                }
                continue;
            }
        };
        let reread = match event.get("type").and_then(Value::as_str) {
            Some("snapshot") => {
                let view = event.get("sessions").and_then(|s| s.get(id));
                if let Some(outcome) = tracker.on_status(view) {
                    return outcome;
                }
                false
            }
            Some("status") if event.get("session_id").and_then(Value::as_str) == Some(id) => {
                let view = event.get("status").filter(|v| !v.is_null());
                if let Some(outcome) = tracker.on_status(view) {
                    return outcome;
                }
                view.is_none()
            }
            Some("sessions") => true,
            _ => false,
        };
        if reread {
            match refresh(endpoint, id).await {
                Ok(Some(fresh)) => *record = fresh,
                Ok(None) => {
                    return Outcome::Failed(format!("session {} was removed", tracker.name));
                }
                Err(message) if crate::gate::handing_over(&message) => {
                    if let Some(outcome) = resume(endpoint, socket, id, tracker, record).await {
                        return outcome;
                    }
                    continue;
                }
                Err(message) => return Outcome::Failed(message),
            }
            if let Some(outcome) = tracker.on_record(record, false) {
                return outcome;
            }
        }
    }
}

async fn resume(
    endpoint: &Endpoint,
    socket: &mut Socket,
    id: &str,
    tracker: &mut Tracker,
    record: &mut Value,
) -> Option<Outcome> {
    match reconnect(endpoint, id).await {
        Ok((fresh, Some(read))) => {
            *socket = fresh;
            *record = read;
        }
        Ok((_, None)) => {
            return Some(Outcome::Failed(format!(
                "session {} was removed",
                tracker.name
            )));
        }
        Err(message) => return Some(Outcome::Failed(message)),
    }
    tracker.on_record(record, false)
}

async fn reconnect(endpoint: &Endpoint, id: &str) -> Result<(Socket, Option<Value>), String> {
    let deadline = Instant::now() + RECONNECT_WINDOW;
    let mut delay = Duration::from_millis(200);
    loop {
        let attempt = async {
            let socket = endpoint.websocket(&events_path()).await?;
            let record = refresh(endpoint, id).await?;
            Ok::<_, String>((socket, record))
        };
        match attempt.await {
            Ok(done) => return Ok(done),
            Err(message) if Instant::now() >= deadline => {
                return Err(format!(
                    "the hub restarted and did not come back within {}s: {message}",
                    RECONNECT_WINDOW.as_secs()
                ));
            }
            Err(_) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        }
    }
}

async fn next_event(socket: &mut Socket) -> Result<Option<Value>, Ended> {
    let text = match socket.next().await {
        Some(Ok(Message::Text(text))) => text,
        Some(Ok(Message::Close(frame))) => {
            if frame
                .as_ref()
                .is_some_and(|f| u16::from(f.code) == crate::server::WS_CLOSE_RESTART)
            {
                return Err(Ended::Restart);
            }
            let why = frame
                .map(|f| f.reason.to_string())
                .filter(|r| !r.is_empty());
            return Err(Ended::Failed(format!(
                "the hub closed the events connection{}",
                why.map(|w| format!(": {w}")).unwrap_or_default()
            )));
        }
        Some(Ok(_)) => return Ok(None),
        Some(Err(e)) => return Err(Ended::Failed(format!("events connection failed: {e}"))),
        None => return Err(Ended::Failed("the hub closed the events connection".into())),
    };
    Ok(serde_json::from_str::<Value>(text.as_str()).ok())
}

async fn refresh(endpoint: &Endpoint, id: &str) -> Result<Option<Value>, String> {
    let sessions = endpoint.sessions().await?;
    Ok(sessions
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_str) == Some(id)))
}

struct Tracker {
    until: Until,
    changed: Changed,
    name: String,
    baseline: Option<Option<(String, String)>>,
    last: Option<(String, String)>,
}

impl Tracker {
    fn on_record(&mut self, record: &Value, initial: bool) -> Option<Outcome> {
        let ended = ended(record)?;
        if self.until == Until::Exit {
            if self.changed.after_baseline && initial {
                return Some(Outcome::Failed(format!(
                    "session {} has already ended ({ended}); nothing to wait for",
                    self.name
                )));
            }
            return Some(Outcome::Met(ended));
        }
        Some(Outcome::Failed(format!(
            "session {} ended ({ended}) before it was {}",
            self.name,
            self.until.as_str()
        )))
    }

    fn on_status(&mut self, view: Option<&Value>) -> Option<Outcome> {
        let current = view.and_then(status_of);
        let first = self.baseline.is_none();
        if first {
            self.baseline = Some(current.clone());
        }
        self.last.clone_from(&current);
        if self.until == Until::Exit {
            return None;
        }
        let (status, since) = current?;
        if !self.until.met_by(&status) {
            return None;
        }
        if self.changed.after_baseline {
            let unchanged = matches!(&self.baseline, Some(Some((_, s))) if *s == since);
            let began = DateTime::parse_from_rfc3339(&since).ok();
            let since_start = matches!(
                (began, self.changed.started),
                (Some(began), Some(started)) if began >= started
            );
            if (first || unchanged) && !since_start {
                return None;
            }
        }
        Some(Outcome::Met(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wait_begun_while_the_hub_hands_over_waits_for_the_next_process() {
        use axum::extract::ws::{Message as WsMessage, WebSocketUpgrade};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let gate = crate::gate::Gate::new();
        gate.set_open(false);
        let refused = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&refused);
        let app = axum::Router::new()
            .route(
                "/api/sessions",
                axum::routing::get(|| async {
                    axum::Json(json!({ "sessions": [{
                        "id": "s1", "name": "agent", "kind": "claude",
                        "state": "running", "live": { "pid": 1 },
                    }] }))
                }),
            )
            .route(
                "/api/events",
                axum::routing::get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        let snapshot = json!({ "type": "snapshot", "sessions": {
                            "s1": { "status": "done", "since": "2026-11-04T00:00:00Z" },
                        } });
                        let _ = socket
                            .send(WsMessage::Text(snapshot.to_string().into()))
                            .await;
                        while let Some(Ok(_)) = socket.recv().await {}
                    })
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                gate.clone(),
                crate::gate::gate_requests,
            ))
            .layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let counted = Arc::clone(&counted);
                    async move {
                        let response = next.run(request).await;
                        if response.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE {
                            counted.fetch_add(1, Ordering::SeqCst);
                        }
                        response
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::resolve(&EndpointArgs {
            url: Some(format!("http://{addr}")),
            token: Some("test".into()),
            machine: None,
            fingerprint: None,
            state: crate::cli::StateDirArg {
                state_dir: Some(state.path().to_path_buf()),
            },
        })
        .unwrap();
        let opener = {
            let gate = gate.clone();
            let refused = Arc::clone(&refused);
            tokio::spawn(async move {
                while refused.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                gate.set_open(true);
            })
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let outcome = run(
            &endpoint,
            "s1",
            Until::Done,
            Changed {
                after_baseline: false,
                started: None,
            },
            Some(deadline),
            Some(deadline),
        )
        .await;
        opener.await.unwrap();
        assert!(
            refused.load(Ordering::SeqCst) > 0,
            "the hub was never frozen"
        );
        assert!(matches!(outcome, Outcome::Met(_)), "{outcome:?}");
    }

    #[test]
    fn only_a_frozen_hubs_reply_is_a_handoff() {
        assert!(crate::gate::handing_over(&format!(
            "{} (HTTP 503)",
            crate::gate::FROZEN_REPLY
        )));
        assert!(!crate::gate::handing_over(
            "the hub is at its connection limit (HTTP 503)"
        ));
        assert!(!crate::gate::handing_over(crate::gate::FROZEN_REPLY));
    }

    fn tracker(until: Until, changed: bool) -> Tracker {
        Tracker {
            until,
            changed: Changed {
                after_baseline: changed,
                started: None,
            },
            name: "s".into(),
            baseline: None,
            last: None,
        }
    }

    fn view(status: &str, since: &str) -> Value {
        json!({ "status": status, "since": since })
    }

    #[test]
    fn a_status_already_in_place_meets_a_plain_wait() {
        let mut t = tracker(Until::Done, false);
        assert_eq!(
            t.on_status(Some(&view("done", "t1"))),
            Some(Outcome::Met("done".into()))
        );
        let mut t = tracker(Until::Idle, false);
        assert_eq!(
            t.on_status(Some(&view("done", "t1"))),
            Some(Outcome::Met("done".into()))
        );
        let mut t = tracker(Until::Blocked, false);
        assert_eq!(t.on_status(Some(&view("working", "t1"))), None);
        assert_eq!(
            t.on_status(Some(&view("blocked", "t2"))),
            Some(Outcome::Met("blocked".into()))
        );
    }

    #[test]
    fn changed_ignores_the_starting_status_until_a_new_one() {
        let mut t = tracker(Until::Done, true);
        assert_eq!(t.on_status(Some(&view("done", "t1"))), None);
        assert_eq!(t.on_status(Some(&view("done", "t1"))), None);
        assert_eq!(t.on_status(Some(&view("working", "t2"))), None);
        assert_eq!(
            t.on_status(Some(&view("done", "t3"))),
            Some(Outcome::Met("done".into()))
        );
    }

    #[test]
    fn changed_counts_a_status_that_began_after_the_wait_started() {
        let started = DateTime::parse_from_rfc3339("2026-11-03T10:00:00.500Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut t = tracker(Until::Done, true);
        t.changed.started = Some(started);
        assert_eq!(
            t.on_status(Some(&view("done", "2026-11-03T10:00:00.499Z"))),
            None
        );
        let mut t = tracker(Until::Done, true);
        t.changed.started = Some(started);
        assert_eq!(
            t.on_status(Some(&view("done", "2026-11-03T10:00:00.500Z"))),
            Some(Outcome::Met("done".into()))
        );
        let mut t = tracker(Until::Done, true);
        assert_eq!(
            t.on_status(Some(&view("done", "2026-11-03T10:00:01Z"))),
            None
        );
    }

    #[test]
    fn the_process_start_is_no_later_than_anything_this_process_did() {
        #[cfg(target_os = "linux")]
        let earlier = std::time::Instant::now();
        let before = Utc::now();
        std::thread::sleep(Duration::from_millis(30));
        assert!(process_started() <= before);
        #[cfg(target_os = "linux")]
        {
            let age = process_age().expect("/proc/self/stat start time");
            assert!(age >= earlier.elapsed(), "{age:?}");
            assert!(age < Duration::from_secs(24 * 3600), "{age:?}");
        }
    }

    #[test]
    fn an_agent_wait_fails_when_the_session_ends() {
        let mut t = tracker(Until::Done, false);
        let exited = json!({ "state": "exited", "code": 0, "live": { "pid": null } });
        assert!(
            matches!(t.on_record(&exited, false), Some(Outcome::Failed(m)) if m.contains("exited 0"))
        );
        let running = json!({ "state": "running", "live": { "pid": 5 } });
        assert_eq!(t.on_record(&running, false), None);
    }

    #[test]
    fn exit_waits_report_how_it_ended() {
        let mut t = tracker(Until::Exit, false);
        let killed = json!({ "state": "exited", "signal": "Hangup", "live": { "pid": null } });
        assert_eq!(
            t.on_record(&killed, true),
            Some(Outcome::Met("killed (Hangup)".into()))
        );
        let mut t = tracker(Until::Exit, true);
        assert!(matches!(
            t.on_record(&killed, true),
            Some(Outcome::Failed(_))
        ));
    }

    #[test]
    fn only_running_agent_kinds_have_status() {
        assert!(is_agent(&json!({ "kind": "claude" })));
        assert!(!is_agent(&json!({ "kind": "shell" })));
        assert!(!is_agent(
            &json!({ "kind": "codex", "fallback_command": ["sh"] })
        ));
    }
}
