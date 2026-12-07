use crate::agent::SessionKind;
use crate::hub::{Hub, HubEvent};
use crate::status::{AgentStatus, Alert};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

pub const CONFIG_FILE: &str = "notify.toml";
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(30);
pub const DEFAULT_SETTLE: Duration = Duration::from_secs(3);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TITLE_CHARS: usize = 120;
const MAX_MESSAGE_CHARS: usize = 400;

#[derive(Clone, PartialEq, Eq)]
pub struct NotifyConfig {
    url: url::Url,
    token: Option<String>,
    pub blocked: bool,
    pub done: bool,
    pub debounce: Duration,
    pub settle: Duration,
    pub detail: bool,
    pub click_base: Option<String>,
}

impl std::fmt::Debug for NotifyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyConfig")
            .field("host", &self.host())
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("blocked", &self.blocked)
            .field("done", &self.done)
            .field("debounce", &self.debounce)
            .field("settle", &self.settle)
            .field("detail", &self.detail)
            .field("click_base", &self.click_base)
            .finish()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    url: Option<String>,
    token: Option<String>,
    events: Option<Vec<String>>,
    debounce_secs: Option<u64>,
    settle_secs: Option<u64>,
    detail: Option<bool>,
}

impl NotifyConfig {
    pub fn new(url: &str) -> Result<Self, String> {
        Ok(Self {
            url: parse_url(url)?,
            token: None,
            blocked: true,
            done: true,
            debounce: DEFAULT_DEBOUNCE,
            settle: DEFAULT_SETTLE,
            detail: true,
            click_base: None,
        })
    }

    pub fn load(state_dir: &Path, flag_url: Option<&str>) -> Result<Option<Self>, String> {
        let path = state_dir.join(CONFIG_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => {
                check_private(&path)?;
                Some(text)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Self::from_parts(text.as_deref(), flag_url).map_err(|e| match text {
            Some(_) => format!("{}: {e}", path.display()),
            None => e,
        })
    }

    pub fn from_parts(file: Option<&str>, flag_url: Option<&str>) -> Result<Option<Self>, String> {
        let parsed: FileConfig = match file {
            Some(text) => toml::from_str(text).map_err(|e| e.message().to_owned())?,
            None => FileConfig::default(),
        };
        let Some(url) = flag_url.or(parsed.url.as_deref()) else {
            if file.is_some() {
                return Err("no `url` (and no --notify-url)".into());
            }
            return Ok(None);
        };
        let mut config = Self::new(url)?;
        config.token = match parsed.token {
            Some(token) if token.trim().is_empty() => return Err("`token` is empty".into()),
            Some(token) if token.bytes().any(|b| !(0x21..0x7f).contains(&b)) => {
                return Err("`token` must be printable ASCII without spaces".into());
            }
            other => other,
        };
        if let Some(events) = parsed.events {
            config.blocked = false;
            config.done = false;
            for event in events {
                match event.as_str() {
                    "blocked" => config.blocked = true,
                    "done" => config.done = true,
                    other => {
                        return Err(format!(
                            "unknown event {other:?} in `events` (blocked, done)"
                        ));
                    }
                }
            }
            if !config.blocked && !config.done {
                return Err("`events` is empty: remove the file to turn push off".into());
            }
        }
        if let Some(secs) = parsed.debounce_secs {
            config.debounce = Duration::from_secs(secs);
        }
        if let Some(secs) = parsed.settle_secs {
            config.settle = Duration::from_secs(secs.min(60));
        }
        if let Some(detail) = parsed.detail {
            config.detail = detail;
        }
        Ok(Some(config))
    }

    pub fn host(&self) -> String {
        let host = self.url.host_str().unwrap_or("?");
        match self.url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    pub fn events(&self) -> Vec<&'static str> {
        let mut events = Vec::new();
        if self.blocked {
            events.push("blocked");
        }
        if self.done {
            events.push("done");
        }
        events
    }

    fn enabled_for(&self, status: AgentStatus) -> bool {
        match status {
            AgentStatus::Blocked => self.blocked,
            AgentStatus::Done => self.done,
            _ => false,
        }
    }

    pub fn wants(&self, alert: &Alert) -> bool {
        self.enabled_for(alert.status) && !alert.watched && !alert.seen && !alert.held
    }
}

fn parse_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw.trim()).map_err(|e| format!("notify URL is not a URL ({e})"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("notify URL must be http:// or https://".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("notify URL has no host".into());
    }
    if url.fragment().is_some() {
        return Err("notify URL must not have a #fragment".into());
    }
    Ok(url)
}

fn check_private(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} is readable by other users (mode {:o}); its URL and token are secrets: chmod 600 it",
                path.display(),
                mode & 0o777
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub session_id: String,
    pub session: String,
    pub workspace: String,
    pub branch: Option<String>,
    pub kind: SessionKind,
    pub alert: Alert,
    pub ask: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    pub title: String,
    pub message: String,
    pub priority: &'static str,
    pub tags: String,
    pub click: Option<String>,
    pub actions: Vec<(String, String)>,
}

pub fn compose(subject: &Subject, click_base: Option<&str>, detail: bool) -> Option<Push> {
    let session = clean(&subject.session);
    let workspace = clean(&subject.workspace);
    let what = match subject.branch.as_deref().map(clean) {
        Some(branch) if !branch.is_empty() => format!("{} on {branch}", subject.kind.as_str()),
        _ => subject.kind.as_str().to_owned(),
    };
    let place = if workspace.is_empty() {
        format!("{session} ({what})")
    } else {
        format!("{workspace} / {session} ({what})")
    };
    let (title, message, priority) = match subject.alert.status {
        AgentStatus::Blocked => (
            format!("{session} is blocked"),
            match subject
                .alert
                .detail
                .as_deref()
                .filter(|_| detail)
                .map(clean)
            {
                Some(detail) if !detail.is_empty() => {
                    format!("{place} waits on you: {detail}")
                }
                _ => format!("{place} waits on you."),
            },
            "high",
        ),
        AgentStatus::Done => match subject.ask.as_deref().map(clean) {
            Some(ask) if !ask.is_empty() => (
                format!("{session} asks you"),
                if detail {
                    format!("{place} asks: {ask}")
                } else {
                    format!("{place} asks you something.")
                },
                "high",
            ),
            _ => (
                format!("{session} is done"),
                format!("{place} finished its turn."),
                "default",
            ),
        },
        _ => return None,
    };
    Some(Push {
        title: bounded(&title, MAX_TITLE_CHARS),
        message: bounded(&message, MAX_MESSAGE_CHARS),
        priority,
        tags: format!("flywheel,{}", subject.alert.status.as_str()),
        click: click_base.map(|base| {
            format!(
                "{}/#session={}",
                base.trim_end_matches('/'),
                subject.session_id
            )
        }),
        actions: Vec::new(),
    })
}

pub fn compose_gate(payload: &serde_json::Value, click_base: Option<&str>, detail: bool) -> Push {
    let field = |key: &str| clean(payload.get(key).and_then(|v| v.as_str()).unwrap_or(""));
    let task = field("task_id");
    let folder = field("name");
    let instruction = field("instruction");
    let message = if detail && !instruction.is_empty() {
        format!("autopilot work in {folder} waits on your approval: {instruction}")
    } else {
        format!("autopilot work in {folder} waits on your approval.")
    };
    Push {
        title: bounded(&format!("{task} needs approval"), MAX_TITLE_CHARS),
        message: bounded(&message, MAX_MESSAGE_CHARS),
        priority: "high",
        tags: "flywheel,autopilot".into(),
        click: click_base.map(|base| {
            let run = payload.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
            if crate::flywheel::valid_run_id(run) {
                format!("{}/#gate={run}", base.trim_end_matches('/'))
            } else {
                format!("{}/", base.trim_end_matches('/'))
            }
        }),
        actions: Vec::new(),
    }
}

fn actions_header(actions: &[(String, String)]) -> Option<String> {
    let parts: Vec<String> = actions
        .iter()
        .filter(|(_, url)| {
            (url.starts_with("https://") || url.starts_with("http://"))
                && !url.contains([',', ';', ' '])
        })
        .take(3)
        .map(|(label, url)| {
            let label: String = clean(label)
                .chars()
                .map(|c| {
                    if matches!(c, ',' | ';' | '=' | '"') {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            format!("view, {}, {url}", bounded(label.trim(), 40))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

pub(crate) fn clean(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn bounded(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('\u{2026}');
    out
}

fn header_text(text: &str) -> String {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        text.to_owned()
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            crate::commands_cli::base64(text.as_bytes())
        )
    }
}

pub struct Notifier {
    config: NotifyConfig,
    http: reqwest::Client,
    state: Mutex<PushState>,
}

#[derive(Debug, Default)]
struct PushState {
    sent: HashMap<(String, AgentStatus), Instant>,
    pushed: HashMap<String, u64>,
    pending: HashMap<String, u64>,
}

enum Next {
    Stop,
    Wait(Duration),
    Send,
}

impl std::fmt::Debug for Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifier")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Notifier {
    pub fn new(config: NotifyConfig) -> Result<Arc<Self>, String> {
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls_config(config.url.scheme() == "https")?)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .http1_only()
            .user_agent(concat!("flywheel-hub/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("HTTP client setup failed: {e}"))?;
        Ok(Arc::new(Self {
            http,
            config,
            state: Mutex::new(PushState::default()),
        }))
    }

    pub fn config(&self) -> &NotifyConfig {
        &self.config
    }

    pub async fn send(&self, push: &Push) -> Result<(), String> {
        let mut headers = vec![
            ("Title", header_text(&push.title)),
            ("Priority", push.priority.to_owned()),
            ("Tags", header_text(&push.tags)),
        ];
        if let Some(click) = &push.click {
            headers.push(("Click", header_text(click)));
        }
        if let Some(actions) = actions_header(&push.actions) {
            headers.push(("Actions", header_text(&actions)));
        }
        if let Some(token) = &self.config.token {
            headers.push(("Authorization", format!("Bearer {token}")));
        } else if let Some(basic) = basic_auth(&self.config.url) {
            headers.push(("Authorization", basic));
        }
        let host = self.config.host();
        let status =
            tokio::time::timeout(SEND_TIMEOUT, self.post(&headers, push.message.as_bytes()))
                .await
                .map_err(|_| format!("{host}: no answer within {}s", SEND_TIMEOUT.as_secs()))?
                .map_err(|e| format!("{host}: {e}"))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("{host} answered HTTP {status}"))
        }
    }

    async fn post(&self, headers: &[(&str, String)], body: &[u8]) -> Result<u16, String> {
        let mut url = self.config.url.clone();
        let _ = url.set_username("");
        let _ = url.set_password(None);
        let mut request = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(body.to_vec());
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        let response = request.send().await.map_err(|e| crate::net::describe(&e))?;
        Ok(response.status().as_u16())
    }

    pub async fn send_test(&self) -> Result<(), String> {
        self.send(&Push {
            title: "flywheel hub".into(),
            message: "Test notification: blocked and finished agents will reach you here.".into(),
            priority: "default",
            tags: "flywheel,test".into(),
            click: self.config.click_base.clone(),
            actions: Vec::new(),
        })
        .await
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PushState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn schedule(&self, subject: &Subject) -> bool {
        if !self.config.enabled_for(subject.alert.status) || subject.alert.watched {
            return false;
        }
        let spell = subject.alert.spell;
        let mut state = self.state();
        if state.pushed.get(&subject.session_id) == Some(&spell)
            || state.pending.get(&subject.session_id) == Some(&spell)
        {
            return false;
        }
        state.pending.insert(subject.session_id.clone(), spell);
        true
    }

    fn decide(
        &self,
        session_id: &str,
        spell: u64,
        read: impl FnOnce() -> Option<Subject>,
        at: Instant,
    ) -> (Next, Option<Subject>) {
        let mut state = self.state();
        let now = read();
        let next = self.decide_locked(&mut state, session_id, spell, now.as_ref(), at);
        (next, now)
    }

    fn decide_locked(
        &self,
        state: &mut PushState,
        session_id: &str,
        spell: u64,
        now: Option<&Subject>,
        at: Instant,
    ) -> Next {
        let stop = |state: &mut PushState| {
            if state.pending.get(session_id) == Some(&spell) {
                state.pending.remove(session_id);
            }
            Next::Stop
        };
        let Some(now) = now else {
            state.pushed.remove(session_id);
            return stop(state);
        };
        if now.alert.spell != spell
            || !self.config.wants(&now.alert)
            || state.pending.get(session_id) != Some(&spell)
            || state.pushed.get(session_id) == Some(&spell)
        {
            return stop(state);
        }
        let debounce = self.config.debounce;
        state
            .sent
            .retain(|_, sent| at.duration_since(*sent) < debounce);
        let key = (session_id.to_owned(), now.alert.status);
        if let Some(sent) = state.sent.get(&key) {
            return Next::Wait(debounce.saturating_sub(at.duration_since(*sent)));
        }
        state.sent.insert(key, at);
        state.pushed.insert(session_id.to_owned(), spell);
        state.pending.remove(session_id);
        Next::Send
    }

    pub fn watch(self: &Arc<Self>, hub: &Arc<Hub>) -> tokio::task::JoinHandle<()> {
        let mut events = hub.subscribe();
        let weak = Arc::downgrade(hub);
        let notifier = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let session_id = match events.recv().await {
                    Ok(HubEvent::Status { session_id } | HubEvent::Unwatched { session_id }) => {
                        session_id
                    }
                    Ok(HubEvent::Lifecycle {
                        event: "autopilot.approval_needed",
                        payload,
                    }) => {
                        if notifier.config.blocked {
                            let push = compose_gate(
                                &payload,
                                notifier.config.click_base.as_deref(),
                                notifier.config.detail,
                            );
                            let notifier = Arc::clone(&notifier);
                            tokio::spawn(async move {
                                if let Err(e) = notifier.send(&push).await {
                                    eprintln!("fw hub: push notification failed: {e}");
                                }
                            });
                        }
                        continue;
                    }
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                };
                let Some(hub) = weak.upgrade() else { break };
                let subject = hub.alert_subject(&session_id);
                drop(hub);
                let Some(subject) = subject else {
                    let mut state = notifier.state();
                    state.pushed.remove(&session_id);
                    state.pending.remove(&session_id);
                    continue;
                };
                if !notifier.schedule(&subject) {
                    continue;
                }
                let spell = subject.alert.spell;
                let notifier = Arc::clone(&notifier);
                let weak = weak.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(notifier.config.settle).await;
                    loop {
                        let Some(hub) = weak.upgrade() else { return };
                        let (next, now) = notifier.decide(
                            &session_id,
                            spell,
                            || hub.alert_subject(&session_id),
                            Instant::now(),
                        );
                        drop(hub);
                        match next {
                            Next::Stop => return,
                            Next::Wait(wait) => tokio::time::sleep(wait).await,
                            Next::Send => {
                                let Some(push) = now.as_ref().and_then(|now| {
                                    compose(
                                        now,
                                        notifier.config.click_base.as_deref(),
                                        notifier.config.detail,
                                    )
                                }) else {
                                    return;
                                };
                                if let Err(e) = notifier.send(&push).await {
                                    eprintln!("fw hub: push notification failed: {e}");
                                }
                                return;
                            }
                        }
                    }
                });
            }
        })
    }
}

fn basic_auth(url: &url::Url) -> Option<String> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    let pair = format!(
        "{}:{}",
        decode(url.username()),
        decode(url.password().unwrap_or(""))
    );
    Some(format!(
        "Basic {}",
        crate::commands_cli::base64(pair.as_bytes())
    ))
}

fn tls_config(https: bool) -> Result<rustls::ClientConfig, String> {
    if https {
        crate::net::roots_config(crate::net::native_roots("an https notify URL")?)
    } else {
        crate::net::plain_config()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject(status: AgentStatus, detail: Option<&str>) -> Subject {
        Subject {
            session_id: "abc123".into(),
            session: "claude 1".into(),
            workspace: "infrared".into(),
            branch: None,
            kind: SessionKind::Claude,
            alert: Alert {
                status,
                detail: detail.map(str::to_owned),
                spell: 1,
                watched: false,
                seen: false,
                held: false,
            },
            ask: None,
        }
    }

    #[test]
    fn a_done_agent_that_asks_says_what_it_asks() {
        let mut asking = subject(AgentStatus::Done, None);
        asking.ask = Some("Which name should the module use?".into());
        let push = compose(&asking, None, true).unwrap();
        assert_eq!(push.title, "claude 1 asks you");
        assert_eq!(
            push.message,
            "infrared / claude 1 (claude) asks: Which name should the module use?"
        );
        assert_eq!(push.priority, "high");
        let quiet = compose(&asking, None, false).unwrap();
        assert_eq!(
            quiet.message,
            "infrared / claude 1 (claude) asks you something."
        );
    }

    #[test]
    fn config_from_flag_file_or_both() {
        assert_eq!(NotifyConfig::from_parts(None, None).unwrap(), None);
        let flag = NotifyConfig::from_parts(None, Some("https://ntfy.sh/topic"))
            .unwrap()
            .unwrap();
        assert!(flag.blocked && flag.done);
        assert_eq!(flag.debounce, DEFAULT_DEBOUNCE);
        assert_eq!(flag.host(), "ntfy.sh");
        let file = "url = \"http://127.0.0.1:8080/hub\"\ntoken = \"tk_abc\"\nevents = [\"blocked\"]\ndebounce_secs = 5\nsettle_secs = 1\n";
        let both = NotifyConfig::from_parts(Some(file), Some("https://push.example.com/t"))
            .unwrap()
            .unwrap();
        assert_eq!(both.host(), "push.example.com");
        assert_eq!(both.token.as_deref(), Some("tk_abc"));
        assert!(both.blocked && !both.done);
        assert_eq!(both.debounce, Duration::from_secs(5));
        assert_eq!(both.settle, Duration::from_secs(1));
        assert!(both.detail, "detail is on by default");
        let quiet = NotifyConfig::from_parts(Some("url = \"https://a/b\"\ndetail = false\n"), None)
            .unwrap()
            .unwrap();
        assert!(!quiet.detail);
        let only_file = NotifyConfig::from_parts(Some(file), None).unwrap().unwrap();
        assert_eq!(only_file.host(), "127.0.0.1:8080");
    }

    #[test]
    fn bad_configs_are_refused() {
        for (file, flag) in [
            (None, Some("ftp://ntfy.sh/t")),
            (None, Some("not a url")),
            (None, Some("https://ntfy.sh/t#x")),
            (Some("url = 3"), None),
            (Some("token = \"x\""), None),
            (Some("url = \"https://a/b\"\nevents = [\"working\"]"), None),
            (Some("url = \"https://a/b\"\nevents = []"), None),
            (Some("url = \"https://a/b\"\ntoken = \"a b\""), None),
            (Some("url = \"https://a/b\"\nsurprise = 1"), None),
        ] {
            assert!(
                NotifyConfig::from_parts(file, flag).is_err(),
                "{file:?} {flag:?}"
            );
        }
    }

    #[test]
    fn debug_output_hides_the_topic_and_token() {
        let config = NotifyConfig::from_parts(
            Some("url = \"https://ntfy.sh/s3cret-topic\"\ntoken = \"tk_hidden\""),
            None,
        )
        .unwrap()
        .unwrap();
        let shown = format!("{config:?}");
        assert!(shown.contains("ntfy.sh"));
        assert!(
            !shown.contains("s3cret") && !shown.contains("tk_hidden"),
            "{shown}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        std::fs::write(&path, "url = \"https://ntfy.sh/t\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = NotifyConfig::load(dir.path(), None).unwrap_err();
        assert!(err.contains("chmod 600"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(NotifyConfig::load(dir.path(), None).unwrap().is_some());
        assert!(
            NotifyConfig::load(&dir.path().join("none"), None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pushes_name_the_session_and_say_only_the_detail() {
        let blocked = compose(
            &subject(AgentStatus::Blocked, Some("permission to use Bash")),
            Some("https://box.tail.ts.net/"),
            true,
        )
        .unwrap();
        assert_eq!(blocked.title, "claude 1 is blocked");
        assert_eq!(
            blocked.message,
            "infrared / claude 1 (claude) waits on you: permission to use Bash"
        );
        assert_eq!(blocked.priority, "high");
        assert_eq!(blocked.tags, "flywheel,blocked");
        assert_eq!(
            blocked.click.as_deref(),
            Some("https://box.tail.ts.net/#session=abc123")
        );
        let done = compose(&subject(AgentStatus::Done, None), None, true).unwrap();
        assert_eq!(done.title, "claude 1 is done");
        assert_eq!(
            done.message,
            "infrared / claude 1 (claude) finished its turn."
        );
        assert_eq!(done.click, None);
        assert!(compose(&subject(AgentStatus::Working, None), None, true).is_none());
        assert!(compose(&subject(AgentStatus::Idle, None), None, true).is_none());
        let mut evil = subject(AgentStatus::Blocked, Some("a\r\nTitle: x\x1b[2J"));
        evil.session = "s\nx".into();
        let push = compose(&evil, None, true).unwrap();
        assert!(!push.title.contains('\n') && !push.message.contains('\r'));
        assert!(!push.message.contains('\x1b'));
        let quiet = compose(
            &subject(AgentStatus::Blocked, Some("Deploy with key sk-live-1?")),
            None,
            false,
        )
        .unwrap();
        assert_eq!(quiet.message, "infrared / claude 1 (claude) waits on you.");
        let mut worktree = subject(AgentStatus::Done, None);
        worktree.branch = Some("agent/fix-login".into());
        assert_eq!(
            compose(&worktree, None, true).unwrap().message,
            "infrared / claude 1 (claude on agent/fix-login) finished its turn."
        );
    }

    #[test]
    fn a_gate_push_names_the_folder_and_task_never_a_path() {
        let payload = serde_json::json!({
            "folder": "/home/me/code/repo",
            "name": "repo",
            "task_id": "add-tests",
            "instruction": "Confirm the\nfixture",
        });
        let push = compose_gate(&payload, Some("https://hub.ts.net/"), true);
        assert_eq!(push.title, "add-tests needs approval");
        assert_eq!(
            push.message,
            "autopilot work in repo waits on your approval: Confirm the fixture"
        );
        assert_eq!(push.priority, "high");
        assert_eq!(push.click.as_deref(), Some("https://hub.ts.net/"));
        let mut with_run = payload.clone();
        with_run["run_id"] = "run-0123456789abcdef0123456789abcdef".into();
        let push = compose_gate(&with_run, Some("https://hub.ts.net/"), false);
        assert_eq!(
            push.click.as_deref(),
            Some("https://hub.ts.net/#gate=run-0123456789abcdef0123456789abcdef")
        );
        with_run["run_id"] = "../etc".into();
        let push = compose_gate(&with_run, Some("https://hub.ts.net"), false);
        assert_eq!(push.click.as_deref(), Some("https://hub.ts.net/"));
        let bare = compose_gate(&payload, None, false);
        assert!(!bare.message.contains("Confirm"));
        assert!(!bare.message.contains("/home"));
    }

    #[test]
    fn wants_skips_watched_seen_held_and_disabled_statuses() {
        let mut config = NotifyConfig::new("https://ntfy.sh/t").unwrap();
        let mut alert = subject(AgentStatus::Blocked, None).alert;
        assert!(config.wants(&alert));
        alert.watched = true;
        assert!(!config.wants(&alert));
        let mut done = subject(AgentStatus::Done, None).alert;
        assert!(config.wants(&done));
        done.seen = true;
        assert!(!config.wants(&done));
        let mut held = subject(AgentStatus::Done, None).alert;
        held.held = true;
        assert!(!config.wants(&held));
        config.blocked = false;
        assert!(!config.wants(&subject(AgentStatus::Blocked, None).alert));
        assert!(!config.wants(&subject(AgentStatus::Working, None).alert));
    }

    #[test]
    fn non_ascii_headers_are_rfc2047_encoded() {
        assert_eq!(header_text("plain title"), "plain title");
        assert_eq!(header_text("caf\u{e9}"), "=?UTF-8?B?Y2Fmw6k=?=");
    }

    fn decide(notifier: &Notifier, subject: &Subject, at: Instant) -> Next {
        let mut state = notifier.state();
        notifier.decide_locked(
            &mut state,
            &subject.session_id,
            subject.alert.spell,
            Some(subject),
            at,
        )
    }

    #[test]
    fn each_spell_pushes_once_and_a_debounced_one_waits_for_the_window() {
        let mut config = NotifyConfig::new("http://127.0.0.1:9/t").unwrap();
        config.debounce = Duration::from_secs(30);
        let notifier = Notifier::new(config).unwrap();
        let t0 = Instant::now();
        let mut blocked = subject(AgentStatus::Blocked, None);
        assert!(notifier.schedule(&blocked));
        assert!(!notifier.schedule(&blocked), "one task per spell");
        assert!(matches!(decide(&notifier, &blocked, t0), Next::Send));
        assert!(
            !notifier.schedule(&blocked),
            "a pushed spell never pushes again"
        );

        blocked.alert.spell = 3;
        assert!(notifier.schedule(&blocked));
        let at = t0 + Duration::from_secs(8);
        match decide(&notifier, &blocked, at) {
            Next::Wait(wait) => assert_eq!(wait, Duration::from_secs(22)),
            _ => panic!("expected a wait"),
        }
        assert!(matches!(
            decide(&notifier, &blocked, t0 + Duration::from_secs(30)),
            Next::Send
        ));

        let mut other = subject(AgentStatus::Blocked, None);
        other.session_id = "other".into();
        assert!(notifier.schedule(&other));
        assert!(matches!(decide(&notifier, &other, at), Next::Send));
        let mut done = subject(AgentStatus::Done, None);
        done.alert.spell = 4;
        assert!(notifier.schedule(&done));
        assert!(matches!(decide(&notifier, &done, at), Next::Send));
    }

    #[test]
    fn a_watched_spell_gives_up_and_can_be_scheduled_again_once_unwatched() {
        let notifier = Notifier::new(NotifyConfig::new("http://127.0.0.1:9/t").unwrap()).unwrap();
        let mut blocked = subject(AgentStatus::Blocked, None);
        assert!(notifier.schedule(&blocked));
        blocked.alert.watched = true;
        assert!(matches!(
            decide(&notifier, &blocked, Instant::now()),
            Next::Stop
        ));
        assert!(!notifier.schedule(&blocked), "still watched");
        blocked.alert.watched = false;
        assert!(
            notifier.schedule(&blocked),
            "the viewer left: same spell again"
        );
        assert!(matches!(
            decide(&notifier, &blocked, Instant::now()),
            Next::Send
        ));
    }

    #[test]
    fn url_credentials_become_basic_auth() {
        let url = url::Url::parse("https://me:p%40ss@ntfy.example.com/t").unwrap();
        assert_eq!(
            basic_auth(&url).as_deref(),
            Some(format!("Basic {}", crate::commands_cli::base64(b"me:p@ss")).as_str())
        );
        assert_eq!(
            basic_auth(&url::Url::parse("https://ntfy.sh/t").unwrap()),
            None
        );
        let url = url::Url::parse("https://me:a&b=c%2Bd+e@ntfy.example.com/t").unwrap();
        assert_eq!(
            basic_auth(&url).as_deref(),
            Some(format!("Basic {}", crate::commands_cli::base64(b"me:a&b=c+d+e")).as_str())
        );
    }
}
