#![allow(dead_code)]

mod script;

#[allow(unused_imports)]
pub use script::write_script;

use flywheel_hub::{Hub, HubError, HubOptions};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn open_hub(options: HubOptions) -> Arc<Hub> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Hub::open(options.clone()) {
            Err(HubError::InUse(_)) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result.unwrap(),
        }
    }
}

pub fn child_reaped(pid: i32) -> bool {
    // SAFETY: kill(2) with signal 0 only probes for existence.
    let probed = unsafe { libc::kill(pid, 0) };
    probed != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub fn orphan_exited(pid: i32) -> bool {
    if child_reaped(pid) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let mut fields = stat.rsplit(')').next().unwrap_or("").split_whitespace();
                let state = fields.next();
                let ppid: Option<u32> = fields.next().and_then(|p| p.parse().ok());
                matches!(state, Some("Z" | "X" | "x")) && ppid != Some(std::process::id())
            }
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub const WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(30);

pub trait Probe<T> {
    fn settled(self) -> Result<T, String>;
}

impl<T> Probe<T> for Option<T> {
    fn settled(self) -> Result<T, String> {
        self.ok_or_else(String::new)
    }
}

impl<T, E: std::fmt::Display> Probe<T> for Result<T, E> {
    fn settled(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
}

impl Probe<()> for bool {
    fn settled(self) -> Result<(), String> {
        self.then_some(()).ok_or_else(String::new)
    }
}

fn timed_out(what: &str, timeout: Duration, last: &str) -> ! {
    if last.is_empty() {
        panic!("timed out after {timeout:?} waiting for {what}");
    }
    panic!("timed out after {timeout:?} waiting for {what}: {last}");
}

pub fn eventually<T, P: Probe<T>>(
    what: &str,
    timeout: Duration,
    mut probe: impl FnMut() -> P,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        match probe().settled() {
            Ok(value) => return value,
            Err(last) if Instant::now() >= deadline => timed_out(what, timeout, &last),
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

pub async fn eventually_async<T, P: Probe<T>>(
    what: &str,
    timeout: Duration,
    mut probe: impl AsyncFnMut() -> P,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        match probe().await.settled() {
            Ok(value) => return value,
            Err(last) if Instant::now() >= deadline => timed_out(what, timeout, &last),
            Err(_) => tokio::time::sleep(POLL).await,
        }
    }
}

pub trait Api {
    fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> impl std::future::Future<Output = (reqwest::StatusCode, serde_json::Value)>;
}

pub async fn session(hub: &impl Api, sid: &str) -> serde_json::Value {
    let (status, sessions) = hub.call(reqwest::Method::GET, "/api/sessions", None).await;
    assert_eq!(status, reqwest::StatusCode::OK, "/api/sessions: {sessions}");
    sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sid)
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

pub async fn status_is(hub: &impl Api, sid: &str, want: &str) {
    eventually_async(&format!("{sid} to become {want}"), WAIT, async || {
        let status = session(hub, sid).await["agent"]["status"].clone();
        if status == want {
            Ok(())
        } else {
            Err(format!("status {status}"))
        }
    })
    .await
}

pub async fn told(hub: &impl Api, sid: &str, needles: &[&str]) -> String {
    let what = format!("{sid} to be told {needles:?}");
    eventually_async(&what, WAIT, async || {
        let (_, screen) = hub
            .call(
                reqwest::Method::GET,
                &format!("/api/sessions/{sid}/screen?source=recent&lines=400"),
                None,
            )
            .await;
        let (_, queue) = hub
            .call(
                reqwest::Method::GET,
                &format!("/api/sessions/{sid}/queue"),
                None,
            )
            .await;
        let flat = format!("{screen}{queue}")
            .replace("\\n", "")
            .replace('\n', "");
        if needles.iter().all(|n| flat.contains(n)) {
            Ok(flat)
        } else {
            Err(flat)
        }
    })
    .await
}

pub fn typed(file: &std::path::Path) -> String {
    String::from_utf8_lossy(&std::fs::read(file).unwrap_or_default()).into_owned()
}

pub async fn typed_has(file: &std::path::Path, needle: &str) {
    let what = format!("{} to get {needle:?}", file.display());
    eventually_async(&what, WAIT, async || {
        let typed = typed(file);
        if typed.contains(needle) {
            Ok(())
        } else {
            Err(format!("{typed:?}"))
        }
    })
    .await
}

pub fn write(path: &std::path::Path, text: &str) {
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, text));
    assert!(written.is_ok(), "{}: {written:?}", path.display());
}

pub fn text<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("no text {key:?} in {value}"))
}

pub async fn report(
    env: &std::collections::HashMap<String, String>,
    source: &str,
    event: &str,
    payload: serde_json::Value,
) {
    use flywheel_hub::report::{Report, SECRET_ENV, SESSION_ENV, SOCKET_ENV, send};
    let socket = env[SOCKET_ENV].clone();
    let report = Report {
        session: env[SESSION_ENV].clone(),
        secret: env[SECRET_ENV].clone(),
        source: source.into(),
        event: event.into(),
        detail: None,
        payload: Some(payload),
    };
    let sent =
        tokio::task::spawn_blocking(move || send(std::path::Path::new(&socket), &report)).await;
    assert!(matches!(sent, Ok(Ok(_))), "{source} {event}: {sent:?}");
}
