#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const SLOW_HEADS: usize = 100;
const SLOW_BODIES: usize = 6;
const FEW_SLOW_HEADS: usize = 8;
const CHURNERS: usize = 32;
const CHURN_HOLD: Duration = Duration::from_millis(500);
const PROMPT: Duration = Duration::from_secs(10);

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let claude = root.join("bin/claude");
        std::fs::write(&claude, "#!/bin/sh\nexec cat\n").unwrap();
        let status = Command::new("chmod")
            .arg("755")
            .arg(&claude)
            .status()
            .unwrap();
        assert!(status.success());
        Self {
            _dir: dir,
            root,
            state,
        }
    }

    fn command(&self, args: &[&str], limit: Option<u32>) -> Command {
        let mut argv: Vec<String> = vec![
            "hub".into(),
            args[0].into(),
            "--state-dir".into(),
            self.state.to_str().unwrap().into(),
        ];
        argv.extend(args[1..].iter().map(|a| (*a).to_owned()));
        let mut command = match limit {
            Some(n) => {
                let mut sh = Command::new("/bin/sh");
                sh.arg("-c")
                    .arg(format!("ulimit -n {n} && exec \"$0\" \"$@\""))
                    .arg(env!("CARGO_BIN_EXE_fw"));
                sh
            }
            None => Command::new(env!("CARGO_BIN_EXE_fw")),
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.root.join("bin")];
        paths.extend(std::env::split_paths(&path));
        command
            .args(&argv)
            .env("SHELL", "/bin/sh")
            .env("HOME", &self.root)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env_remove("XDG_STATE_HOME")
            .env_remove("FLYWHEEL_HOME")
            .env_remove("INVOCATION_ID")
            .env_remove("FW_HUB_TOKEN");
        command
    }

    fn fw(&self, args: &[&str]) -> Output {
        self.command(args, None).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.fw(args);
        assert!(
            output.status.success(),
            "fw hub {args:?}: {:?}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn start(&self) -> u16 {
        self.start_with(&[])
    }

    fn start_with(&self, extra: &[&str]) -> u16 {
        let mut args = vec!["start", "--port", "0", "--no-flywheel"];
        args.extend_from_slice(extra);
        let started = self.command(&args, Some(256)).output().unwrap();
        assert!(started.status.success(), "{started:?}");
        let status: serde_json::Value =
            serde_json::from_str(&self.ok(&["status", "--json"])).unwrap();
        let listen = status["listen"].as_str().unwrap().to_owned();
        listen.rsplit(':').next().unwrap().parse().unwrap()
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.state.join("token"))
            .unwrap()
            .trim()
            .to_owned()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.fw(&["stop", "--force", "--timeout", "10"]);
    }
}

struct Flood {
    stop: Arc<AtomicBool>,
    trickler: Option<JoinHandle<()>>,
}

impl Flood {
    fn start(port: u16, heads: usize, bodies: usize, extra: &str) -> Self {
        Self::start_on("127.0.0.1", port, heads, bodies, extra)
    }

    fn start_on(host: &str, port: u16, heads: usize, bodies: usize, extra: &str) -> Self {
        let mut streams = Vec::new();
        for _ in 0..bodies {
            let Ok(mut stream) = TcpStream::connect((host, port)) else {
                continue;
            };
            let head = format!(
                "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Type: \
                 application/x-www-form-urlencoded\r\nContent-Length: 1000\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
            streams.push((stream, b"a".to_vec()));
        }
        for _ in 0..heads {
            let Ok(mut stream) = TcpStream::connect((host, port)) else {
                continue;
            };
            let head = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}");
            let _ = stream.write_all(head.as_bytes());
            streams.push((stream, b"X-Slow: 1\r\n".to_vec()));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let trickler = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                for (stream, drip) in &mut streams {
                    let _ = stream.write_all(drip);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        std::thread::sleep(Duration::from_millis(500));
        Self {
            stop,
            trickler: Some(trickler),
        }
    }
}

impl Drop for Flood {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(trickler) = self.trickler.take() {
            let _ = trickler.join();
        }
    }
}

fn status_line(port: u16, request: &str, wait: Duration) -> String {
    status_line_on("127.0.0.1", port, request, wait)
}

fn status_line_on(host: &str, port: u16, request: &str, wait: Duration) -> String {
    let mut stream = match TcpStream::connect((host, port)) {
        Ok(stream) => stream,
        Err(e) => return format!("connect: {e}"),
    };
    let _ = stream.set_read_timeout(Some(wait));
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return format!("write: {e}");
    }
    first_line(&mut stream)
}

fn first_line(stream: &mut TcpStream) -> String {
    let mut answer = Vec::new();
    let mut buf = [0u8; 4096];
    while !answer.windows(2).any(|w| w == b"\r\n") {
        match stream.read(&mut buf) {
            Ok(0) if answer.is_empty() => return "closed without an answer".into(),
            Ok(0) => break,
            Err(e) => return format!("read: {e}"),
            Ok(n) => answer.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&answer)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn authenticated_get(port: u16, token: &str) -> String {
    authenticated_get_on("127.0.0.1", port, token)
}

fn authenticated_get_on(host: &str, port: u16, token: &str) -> String {
    status_line_on(
        host,
        port,
        &format!(
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer \
             {token}\r\nConnection: close\r\n\r\n"
        ),
        Duration::from_secs(15),
    )
}

#[test]
fn a_slow_unauthenticated_flood_does_not_starve_the_operator() {
    let env = Env::new();
    let port = env.start();
    let token = env.token();
    let _flood = Flood::start(port, SLOW_HEADS, SLOW_BODIES, "");

    let started = Instant::now();
    let status = authenticated_get(port, &token);
    let took = started.elapsed();
    assert!(status.contains(" 200 "), "{status:?} after {took:?}");
    assert!(took < PROMPT, "an authenticated request took {took:?}");

    let started = Instant::now();
    env.ok(&["ls", "--json"]);
    let took = started.elapsed();
    assert!(took < PROMPT, "`fw hub ls` took {took:?}");

    let health = status_line(
        port,
        &format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        PROMPT,
    );
    assert!(health.contains(" 200 "), "{health:?}");
}

#[test]
fn upgrade_hands_off_promptly_under_a_slow_flood() {
    let env = Env::new();
    let port = env.start();
    let old = env.ok(&["status", "--json"]);
    let _flood = Flood::start(port, FEW_SLOW_HEADS, SLOW_BODIES, "");

    let started = Instant::now();
    let upgraded = env.fw(&["upgrade", "--binary", env!("CARGO_BIN_EXE_fw")]);
    let took = started.elapsed();
    assert!(
        upgraded.status.success(),
        "{}{}",
        String::from_utf8_lossy(&upgraded.stdout),
        String::from_utf8_lossy(&upgraded.stderr)
    );
    assert!(took < PROMPT, "`fw hub upgrade` took {took:?}");
    let new = env.ok(&["status", "--json"]);
    assert_ne!(old, new, "a new process serves");
    let status = authenticated_get(port, &env.token());
    assert!(status.contains(" 200 "), "{status:?}");
}

#[test]
fn stop_is_prompt_under_a_slow_flood() {
    let env = Env::new();
    let port = env.start();
    let _flood = Flood::start(port, FEW_SLOW_HEADS, SLOW_BODIES, "");

    let started = Instant::now();
    let stopped = env.fw(&["stop", "--timeout", "30"]);
    let took = started.elapsed();
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(took < PROMPT, "`fw hub stop` took {took:?}");
}

#[test]
fn one_forwarded_client_holds_at_most_its_share() {
    let env = Env::new();
    let port = env.start();
    let _flood = Flood::start(port, 0, 8, "X-Forwarded-For: 198.51.100.7\r\n");
    let started = Instant::now();
    let refused = status_line(
        port,
        &format!(
            "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Forwarded-For: \
             198.51.100.7\r\nContent-Length: 1000\r\n\r\n"
        ),
        Duration::from_secs(15),
    );
    assert!(refused.contains(" 429 "), "{refused:?}");
    assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    let other = status_line(
        port,
        &format!(
            "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Forwarded-For: \
             198.51.100.8\r\n\r\n"
        ),
        PROMPT,
    );
    assert!(other.contains(" 200 "), "{other:?}");
}

struct Churn {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Churn {
    fn start(port: u16, threads: usize, forwarded_for: &'static str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..threads)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        churn_once(port, forwarded_for);
                    }
                })
            })
            .collect();
        std::thread::sleep(CHURN_HOLD);
        Self { stop, threads }
    }
}

fn churn_once(port: u16, forwarded_for: &str) {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        std::thread::sleep(CHURN_HOLD);
        return;
    };
    std::thread::sleep(CHURN_HOLD);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = format!(
        "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Forwarded-For: \
         {forwarded_for}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return;
    }
    let mut buf = [0u8; 4096];
    while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
}

impl Drop for Churn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn slow_login(port: u16, forwarded_for: &str, over: Duration) -> String {
    let body = format!("token={}", "0".repeat(64));
    let mut stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(e) => return format!("connect: {e}"),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let head = format!(
        "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Forwarded-For: \
         {forwarded_for}\r\nContent-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if let Err(e) = stream.write_all(head.as_bytes()) {
        return format!("head: {e}");
    }
    let chunks: Vec<&[u8]> = body.as_bytes().chunks(8).collect();
    let pause = over / u32::try_from(chunks.len()).unwrap();
    for chunk in chunks {
        std::thread::sleep(pause);
        if let Err(e) = stream.write_all(chunk) {
            return format!("body: {e}");
        }
    }
    first_line(&mut stream)
}

#[test]
fn a_churning_forwarded_client_does_not_reset_another_clients_login() {
    let env = Env::new();
    let port = env.start();
    let baseline = slow_login(port, "203.0.113.5", Duration::from_millis(1500));
    assert!(baseline.contains(" 401 "), "{baseline:?}");

    let _churn = Churn::start(port, CHURNERS, "198.51.100.66");
    for attempt in 0..3 {
        let login = slow_login(port, "203.0.113.5", Duration::from_millis(1500));
        assert!(login.contains(" 401 "), "attempt {attempt}: {login:?}");
    }
    let token = env.token();
    for attempt in 0..20 {
        let status = authenticated_get(port, &token);
        assert!(status.contains(" 200 "), "attempt {attempt}: {status:?}");
    }
}

fn lan_address() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

#[test]
fn a_slow_flood_from_this_hosts_own_address_does_not_lock_out_the_operator() {
    let Some(lan) = lan_address() else {
        eprintln!("skipped: no non-loopback address");
        return;
    };
    let env = Env::new();
    let port = env.start_with(&["--bind", &lan]);
    let token = env.token();
    let _flood = Flood::start_on(&lan, port, 12, 0, "");
    for _ in 0..3 {
        let started = Instant::now();
        let status = authenticated_get_on(&lan, port, &token);
        assert!(
            status.contains(" 200 "),
            "{status:?} after {:?}",
            started.elapsed()
        );
        assert!(started.elapsed() < PROMPT, "{:?}", started.elapsed());
    }
    let started = Instant::now();
    env.ok(&["ls", "--json"]);
    assert!(
        started.elapsed() < PROMPT,
        "`fw hub ls` took {:?}",
        started.elapsed()
    );
}
