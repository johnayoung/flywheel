use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DRIVER: &str = include_str!("drive/driver.mjs");
const RECORD: &str = "drive.json";
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const HUB_START: Duration = Duration::from_secs(120);
const BROWSER_START: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(10);
const INSTALL_HINT: &str =
    "install it with `npx playwright install chromium` (or set $CHROMIUM to a chrome binary)";

#[derive(Debug, clap::Args)]
pub(crate) struct DriveArgs {
    #[command(subcommand)]
    command: DriveCommand,
    #[command(flatten)]
    common: Common,
}

#[derive(Debug, Clone, clap::Args)]
struct Common {
    /// The drive dir: hub state, browser profile, drive.json (pids, URL,
    /// token path), logs [default: $FW_HUB_DRIVE_DIR, else
    /// $FLYWHEEL_SCRATCH/hub-drive, else $TMPDIR/fw-hub-drive-$UID].
    #[arg(long, global = true, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Print one JSON object on stdout ({"ok":true,...} or
    /// {"ok":false,"error":...}).
    #[arg(long, global = true)]
    json: bool,
    /// launch only: the isolated hub's state dir (seed it with fixtures
    /// first if you like) [default: DIR/state]; with --hub, its token file
    /// is the default --token-file. Never the operator's own state dir.
    #[arg(long, global = true, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

#[derive(Debug, clap::Args, Default)]
#[group(id = "target", multiple = true)]
struct TargetArgs {
    /// Target by accessible name (preferred): the button, link, field,
    /// tab... whose name contains NAME (whole name with --exact).
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// With --name: only this ARIA role (button, link, textbox, tab,
    /// dialog, ...).
    #[arg(long, value_name = "ROLE", requires = "name")]
    role: Option<String>,
    /// With --name or --text: match the whole string, case-sensitive.
    #[arg(long)]
    exact: bool,
    /// Target by visible text.
    #[arg(long, value_name = "TEXT")]
    text: Option<String>,
    /// Target by data-testid.
    #[arg(long, value_name = "ID")]
    testid: Option<String>,
    /// Target by any data-* handle: --attr data-action=VALUE.
    #[arg(long, value_name = "DATA-KEY=VALUE")]
    attr: Option<String>,
    /// Target by CSS selector (last resort: breaks when markup moves).
    #[arg(long, value_name = "SEL")]
    css: Option<String>,
}

#[derive(Debug, clap::Subcommand)]
enum DriveCommand {
    /// Start a fresh isolated hub (`fw hub serve --port 0 --no-flywheel`
    /// on an empty state dir under DIR) and a persistent headless
    /// Chromium, log in, wait until the app shell is up; print the hub
    /// URL, token file, state dir. Refused while a drive runs in DIR.
    Launch(LaunchArgs),
    /// Read-only health: drive.json, hub pid and /api with the token,
    /// browser CDP, current page URL and title, console errors since the
    /// last doctor. Each failing line names its fix. Exit 1 on a failure.
    Doctor,
    /// Navigate to ROUTE and wait for load: a path (`/`), a fragment
    /// (`#session=ID`), or a full URL on the driven hub.
    Open(OpenArgs),
    /// Click TARGET (exactly one visible match; an ambiguous one lists the
    /// candidates as role + name). On a touch viewport (phone) it is a
    /// finger tap at the element's centre: no hover first, like a phone.
    Click(ActArgs),
    /// Fill TEXT into TARGET (or type it key by key where it cannot be
    /// filled); without a TARGET, type into the focused element.
    Type(TypeArgs),
    /// Choose OPTION in the <select> TARGET by its visible label (the
    /// value attribute also matches): `select Folder --name "Velocity
    /// Workspace"`. A missing option lists the ones on offer.
    Select(SelectArgs),
    /// Press a key or chord (Playwright names: Escape, Enter, Control+k,
    /// Shift+Tab).
    Press(PressArgs),
    /// Wait until TARGET is visible (or gone with --gone).
    Wait(WaitArgs),
    /// Print the accessibility tree (Playwright ariaSnapshot) of the page
    /// or of TARGET: the roles and names the TARGET flags use.
    Snapshot(TargetOnly),
    /// Save a PNG of the viewport (or the full page, or TARGET) to PATH,
    /// creating parent dirs. Put evidence under $FLYWHEEL_ARTIFACTS.
    Screenshot(ScreenshotArgs),
    /// Switch the page size: desktop (1440x900), phone (390x844, touch,
    /// mobile user agent), or WxH. A holder process keeps the emulation
    /// (touch, coarse pointer) alive between verbs until the next
    /// viewport or stop.
    Viewport(ViewportArgs),
    /// Escape hatch: evaluate a JS expression in the page and print the
    /// result as JSON.
    Eval(EvalArgs),
    /// Kill only the pids drive.json records (viewport holder, browser,
    /// and the hub if launch started it). Never deletes screenshots or files outside DIR.
    Stop(StopArgs),
}

#[derive(Debug, clap::Args)]
struct LaunchArgs {
    /// Page size: desktop, phone, or WxH (e.g. 1280x720).
    #[arg(long, value_name = "SIZE", default_value = "desktop")]
    viewport: String,
    /// Show the browser window instead of running headless.
    #[arg(long)]
    headed: bool,
    /// Drive an already running hub at URL instead of starting an isolated
    /// one (explicit only: drive never picks the operator's hub itself).
    #[arg(long, value_name = "URL")]
    hub: Option<String>,
    /// With --hub: the file holding that hub's access token
    /// [default: --state-dir's token].
    #[arg(long, value_name = "FILE", requires = "hub")]
    token_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
struct OpenArgs {
    /// `/`, `#session=ID`, or a full URL on the driven hub.
    route: String,
}

#[derive(Debug, clap::Args)]
struct ActArgs {
    #[command(flatten)]
    target: TargetArgs,
}

#[derive(Debug, clap::Args)]
struct TypeArgs {
    /// The text to enter.
    #[arg(value_name = "TEXT")]
    input: String,
    #[command(flatten)]
    target: TargetArgs,
    /// Press Enter afterwards.
    #[arg(long)]
    submit: bool,
}

#[derive(Debug, clap::Args)]
struct SelectArgs {
    /// The option's visible label (or its value).
    option: String,
    #[command(flatten)]
    target: TargetArgs,
}

#[derive(Debug, clap::Args)]
struct PressArgs {
    /// Key or chord, Playwright names: Escape, Enter, ArrowDown,
    /// Control+k.
    key: String,
}

#[derive(Debug, clap::Args)]
struct WaitArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Wait until no match is visible instead.
    #[arg(long)]
    gone: bool,
    /// Give up after MS milliseconds (exit 1).
    #[arg(long, value_name = "MS", default_value_t = 10_000)]
    timeout: u64,
}

#[derive(Debug, clap::Args)]
struct TargetOnly {
    #[command(flatten)]
    target: TargetArgs,
}

#[derive(Debug, clap::Args)]
struct ScreenshotArgs {
    /// Where to write the PNG (parent dirs are created).
    path: PathBuf,
    #[command(flatten)]
    target: TargetArgs,
    /// The whole scrollable page, not just the viewport.
    #[arg(long, conflicts_with = "target")]
    full: bool,
}

#[derive(Debug, clap::Args)]
struct ViewportArgs {
    /// desktop, phone, or WxH.
    size: String,
}

#[derive(Debug, clap::Args)]
struct EvalArgs {
    /// A JS expression (or function source) run in the page.
    js: String,
}

#[derive(Debug, clap::Args)]
struct StopArgs {
    /// Leave the hub launch started running (stop it later with
    /// `fw hub stop --state-dir DIR/state`).
    #[arg(long)]
    keep_hub: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Viewport {
    name: String,
    width: u32,
    height: u32,
    mobile: bool,
}

impl Viewport {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "viewport `{text}`: use desktop, phone, or WxH with each side 200-4000 (e.g. 1280x720)"
            )
        };
        let (width, height, mobile) = match text {
            "desktop" => (1440, 900, false),
            "phone" => (390, 844, true),
            other => {
                let (w, h) = other.split_once('x').ok_or_else(bad)?;
                let w: u32 = w.parse().map_err(|_| bad())?;
                let h: u32 = h.parse().map_err(|_| bad())?;
                if !(200..=4000).contains(&w) || !(200..=4000).contains(&h) {
                    return Err(bad());
                }
                (w, h, false)
            }
        };
        Ok(Self {
            name: text.to_owned(),
            width,
            height,
            mobile,
        })
    }

    fn to_json(&self) -> Value {
        json!({"name": self.name, "width": self.width, "height": self.height, "mobile": self.mobile})
    }
}

fn target_of(args: &TargetArgs) -> Result<Option<Value>, String> {
    let mut chosen: Vec<(&str, &String)> = Vec::new();
    for (kind, value) in [
        ("name", &args.name),
        ("text", &args.text),
        ("testid", &args.testid),
        ("attr", &args.attr),
        ("css", &args.css),
    ] {
        if let Some(value) = value {
            chosen.push((kind, value));
        }
    }
    if chosen.len() > 1 {
        let names: Vec<String> = chosen.iter().map(|(k, _)| format!("--{k}")).collect();
        return Err(format!(
            "{} each pick a target: pass exactly one (prefer --name)",
            names.join(" and ")
        ));
    }
    let Some((kind, value)) = chosen.pop() else {
        if args.exact {
            return Err("--exact needs --name or --text".to_owned());
        }
        return Ok(None);
    };
    if value.is_empty() {
        return Err(format!("--{kind} is empty: give it the handle to match"));
    }
    if args.exact && !matches!(kind, "name" | "text") {
        return Err(format!("--exact applies to --name or --text, not --{kind}"));
    }
    let mut target = json!({"kind": kind, "value": value, "exact": args.exact});
    if let Some(role) = &args.role {
        target["role"] = json!(role);
    }
    if kind == "attr" {
        let (key, val) = value.split_once('=').ok_or_else(|| {
            format!("--attr {value}: write it as data-KEY=VALUE (e.g. --attr data-action=close)")
        })?;
        let valid = key.len() > 5
            && key.starts_with("data-")
            && key[5..]
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err(format!(
                "--attr {value}: the key must be a data-* attribute (e.g. data-action); for others use --css"
            ));
        }
        target["attr"] = json!(key);
        target["value"] = json!(val);
    }
    Ok(Some(target))
}

fn require_target(args: &TargetArgs, verb: &str) -> Result<Value, String> {
    target_of(args)?.ok_or_else(|| {
        format!("{verb} needs a TARGET: --name NAME [--role ROLE], --text, --testid, --attr data-KEY=VALUE, or --css")
    })
}

pub(crate) fn resolve_dir(
    flag: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    uid: u32,
) -> PathBuf {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    if let Some(dir) = flag {
        return dir.to_path_buf();
    }
    if let Some(dir) = set("FW_HUB_DRIVE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(scratch) = set("FLYWHEEL_SCRATCH") {
        return Path::new(&scratch).join("hub-drive");
    }
    let tmp = set("TMPDIR").unwrap_or_else(|| "/tmp".to_owned());
    Path::new(&tmp).join(format!("fw-hub-drive-{uid}"))
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getuid cannot fail.
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub(crate) fn chromium_from(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(path) = env("CHROMIUM").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "$CHROMIUM={} is not a file: point it at a chrome binary or unset it",
                path.display()
            ))
        };
    }
    let home = env("HOME").unwrap_or_default();
    let cache = Path::new(&home).join(".cache/ms-playwright");
    let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&cache)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let build: u64 = name.strip_prefix("chromium-")?.parse().ok()?;
            let chrome = entry.path().join("chrome-linux64/chrome");
            chrome.is_file().then_some((build, chrome))
        })
        .collect();
    found.sort();
    found
        .pop()
        .map(|(_, path)| path)
        .ok_or_else(|| format!("no Chromium under {}: {INSTALL_HINT}", cache.display()))
}

fn say(
    err: &mut dyn Write,
    out: &mut dyn Write,
    json: bool,
    code: i32,
    message: &str,
    extra: Option<&Value>,
) -> i32 {
    if json {
        let mut body = json!({"ok": false, "error": message});
        if let Some(Value::Object(more)) = extra {
            for (k, v) in more {
                if k != "ok" && k != "error" {
                    body[k] = v.clone();
                }
            }
        }
        let _ = writeln!(out, "{body}");
    }
    let _ = writeln!(err, "fw hub drive: {message}");
    code
}

fn read_record(dir: &Path) -> Result<Value, String> {
    let path = dir.join(RECORD);
    let text = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "no drive runs in {}: start one with `fw hub drive launch{}`",
            dir.display(),
            dir_flag(dir)
        )
    })?;
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "{} is unreadable ({e}): `fw hub drive stop{}` clears it",
            path.display(),
            dir_flag(dir)
        )
    })
}

fn dir_flag(dir: &Path) -> String {
    let default = resolve_dir(None, &|name| std::env::var(name).ok(), current_uid());
    if default == dir {
        String::new()
    } else {
        format!(" --dir {}", dir.display())
    }
}

fn write_record(dir: &Path, record: &Value) -> Result<(), String> {
    let path = dir.join(RECORD);
    let tmp = dir.join(format!("{RECORD}.tmp"));
    let text = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn pid_of(record: &Value, part: &str) -> Option<u32> {
    record[part]["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
}

fn alive(pid: Option<u32>) -> bool {
    pid.is_some_and(crate::daemon::process_alive)
}

fn cmdline_has(pid: u32, needle: &Path) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return !Path::new("/proc/self").exists();
    };
    let needle = needle.to_string_lossy();
    raw.split(|b| *b == 0)
        .any(|arg| String::from_utf8_lossy(arg).contains(needle.as_ref()))
}

fn driver_script(dir: &Path) -> Result<PathBuf, String> {
    let script = dir.join("driver.mjs");
    if std::fs::read_to_string(&script).ok().as_deref() != Some(DRIVER) {
        std::fs::write(&script, DRIVER)
            .map_err(|e| format!("cannot write {}: {e}", script.display()))?;
    }
    Ok(script)
}

fn emulator_spawn(record: &Value, dir: &Path) -> Result<Value, String> {
    let script = driver_script(dir)?;
    let ready = dir.join("emulator.ready");
    let _ = std::fs::remove_file(&ready);
    let mut req = request(record, dir, "hold");
    req["ready"] = json!(ready);
    let req_file = dir.join("emulator.json");
    std::fs::write(&req_file, req.to_string())
        .map_err(|e| format!("cannot write {}: {e}", req_file.display()))?;
    let log = dir.join("emulator.log");
    let argv = vec![
        script.to_string_lossy().into_owned(),
        "--hold".to_owned(),
        req_file.to_string_lossy().into_owned(),
    ];
    let mut child = crate::daemon::spawn_detached(Path::new("node"), &argv, &log).map_err(|e| {
        format!("cannot run node ({e}): install Node.js 18+ and put `node` on PATH")
    })?;
    let pid = child.id();
    let deadline = Instant::now() + BROWSER_START;
    loop {
        if std::fs::read_to_string(&ready).is_ok_and(|t| t.trim() == pid.to_string()) {
            return Ok(json!({"pid": pid, "log": log}));
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = std::fs::read_to_string(&log).unwrap_or_default();
            let tail: Vec<&str> = tail.lines().rev().take(4).collect();
            return Err(format!(
                "the viewport holder exited ({status}): {} (log {})",
                tail.into_iter().rev().collect::<Vec<_>>().join(" | "),
                log.display()
            ));
        }
        if Instant::now() > deadline {
            kill_tree(pid, true);
            let _ = child.wait();
            return Err(format!(
                "the viewport holder was not ready within {}s: see {}",
                BROWSER_START.as_secs(),
                log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn emulator_halt(record: &Value, dir: &Path) -> Option<Value> {
    let pid = pid_of(record, "emulator")?;
    let state = if !alive(Some(pid)) {
        "already gone"
    } else if cmdline_has(pid, &dir.join("driver.mjs")) {
        kill_tree(pid, true);
        if alive(Some(pid)) {
            "still running"
        } else {
            "stopped"
        }
    } else {
        "pid reused by another program; left alone"
    };
    Some(json!({"what": "viewport holder", "pid": pid, "state": state}))
}

fn run_driver(dir: &Path, request: &Value) -> Result<Value, (String, Option<Value>)> {
    let script = driver_script(dir).map_err(|e| (e, None))?;
    let mut child = Command::new("node")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            (
                format!("cannot run node ({e}): install Node.js 18+ and put `node` on PATH"),
                None,
            )
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.to_string().as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| (format!("node driver: {e}"), None))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(reply) = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
    else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err((
            format!(
                "the node driver gave no answer (exit {}): {}",
                output.status,
                tail.join(" | ")
            ),
            None,
        ));
    };
    if reply["ok"].as_bool() == Some(true) {
        Ok(reply)
    } else {
        let message = reply["error"]
            .as_str()
            .unwrap_or("driver failed")
            .to_owned();
        Err((message, Some(reply)))
    }
}

fn request(record: &Value, dir: &Path, action: &str) -> Value {
    json!({
        "action": action,
        "cdp": record["browser"]["cdp"],
        "base": record["hub"]["url"],
        "viewport": if action == "hold" { record["viewport"].clone() } else { Value::Null },
        "console_file": dir.join("console.jsonl"),
    })
}

fn token_of(record: &Value) -> Result<String, String> {
    let file = record["hub"]["token_file"].as_str().unwrap_or_default();
    std::fs::read_to_string(file)
        .map(|t| t.trim().to_owned())
        .map_err(|e| format!("cannot read the hub token {file}: {e}"))
}

pub(crate) fn main(args: &DriveArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let env = |name: &str| std::env::var(name).ok();
    let dir = resolve_dir(args.common.dir.as_deref(), &env, current_uid());
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let json = args.common.json;
    match &args.command {
        DriveCommand::Launch(launch_args) => launch(launch_args, &args.common, &dir, out, err),
        DriveCommand::Stop(stop_args) => stop(stop_args, &dir, json, out, err),
        DriveCommand::Doctor => doctor(&dir, json, out, err),
        verb => act(verb, &dir, json, out, err),
    }
}

fn act(
    verb: &DriveCommand,
    dir: &Path,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let record = match read_record(dir) {
        Ok(record) => record,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    if !alive(pid_of(&record, "browser")) {
        let flag = dir_flag(dir);
        let message = format!(
            "the drive's browser (pid {}) is gone: `fw hub drive stop{flag}` then `fw hub drive launch{flag}`",
            pid_of(&record, "browser").unwrap_or(0)
        );
        return say(err, out, json, EXIT_USAGE, &message, None);
    }
    let built: Result<Value, String> = (|| {
        let mut req = match verb {
            DriveCommand::Open(a) => {
                let mut r = request(&record, dir, "open");
                r["route"] = json!(a.route);
                r
            }
            DriveCommand::Click(a) => {
                let mut r = request(&record, dir, "click");
                r["target"] = require_target(&a.target, "click")?;
                r
            }
            DriveCommand::Type(a) => {
                let mut r = request(&record, dir, "type");
                r["target"] = target_of(&a.target)?.unwrap_or(Value::Null);
                r["text"] = json!(a.input);
                r["submit"] = json!(a.submit);
                r
            }
            DriveCommand::Select(a) => {
                let mut r = request(&record, dir, "select");
                r["target"] = require_target(&a.target, "select")?;
                r["option"] = json!(a.option);
                r
            }
            DriveCommand::Press(a) => {
                let mut r = request(&record, dir, "press");
                r["key"] = json!(a.key);
                r
            }
            DriveCommand::Wait(a) => {
                let mut r = request(&record, dir, "wait");
                r["target"] = require_target(&a.target, "wait")?;
                r["gone"] = json!(a.gone);
                r["timeout"] = json!(a.timeout.max(1));
                r
            }
            DriveCommand::Snapshot(a) => {
                let mut r = request(&record, dir, "snapshot");
                r["target"] = target_of(&a.target)?.unwrap_or(Value::Null);
                r
            }
            DriveCommand::Screenshot(a) => {
                let mut r = request(&record, dir, "screenshot");
                r["target"] = target_of(&a.target)?.unwrap_or(Value::Null);
                let path = std::path::absolute(&a.path).unwrap_or_else(|_| a.path.clone());
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
                }
                r["path"] = json!(path);
                r["full"] = json!(a.full);
                r
            }
            DriveCommand::Viewport(a) => {
                let mut r = request(&record, dir, "viewport");
                r["viewport"] = Viewport::parse(&a.size)?.to_json();
                r
            }
            DriveCommand::Eval(a) => {
                let mut r = request(&record, dir, "eval");
                r["js"] = json!(a.js);
                r
            }
            DriveCommand::Launch(_) | DriveCommand::Stop(_) | DriveCommand::Doctor => {
                return Err("internal: verb routed wrongly".to_owned());
            }
        };
        if req["target"].is_null() {
            req.as_object_mut().map(|o| o.remove("target"));
        }
        Ok(req)
    })();
    let req = match built {
        Ok(req) => req,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    if let DriveCommand::Viewport(_) = verb {
        let mut next = record.clone();
        next["viewport"] = req["viewport"].clone();
        if let Some(gone) = emulator_halt(&record, dir)
            && gone["state"] == "still running"
        {
            let message = format!(
                "the old viewport holder (pid {}) survived SIGKILL",
                gone["pid"]
            );
            return say(err, out, json, EXIT_FAILED, &message, None);
        }
        match emulator_spawn(&next, dir) {
            Ok(holder) => next["emulator"] = holder,
            Err(message) => {
                if let Some(o) = next.as_object_mut() {
                    o.remove("emulator");
                }
                let _ = write_record(dir, &next);
                return say(err, out, json, EXIT_FAILED, &message, None);
            }
        }
        if let Err(message) = write_record(dir, &next) {
            return say(err, out, json, EXIT_FAILED, &message, None);
        }
    }
    let mut req = req;
    if let DriveCommand::Viewport(_) = verb {
        req["name"] = req["viewport"]["name"].clone();
        req["viewport"] = Value::Null;
    }
    let reply = match run_driver(dir, &req) {
        Ok(reply) => reply,
        Err((message, extra)) => return say(err, out, json, EXIT_FAILED, &message, extra.as_ref()),
    };
    if json {
        let _ = writeln!(out, "{reply}");
        return 0;
    }
    let line = match verb {
        DriveCommand::Open(_) => format!(
            "{}  {}",
            reply["url"].as_str().unwrap_or(""),
            reply["title"].as_str().unwrap_or("")
        ),
        DriveCommand::Click(_) => format!("clicked {}", reply["clicked"].as_str().unwrap_or("")),
        DriveCommand::Type(_) => format!(
            "typed {} chars{}",
            reply["typed"],
            if reply["submitted"] == json!(true) {
                ", pressed Enter"
            } else {
                ""
            }
        ),
        DriveCommand::Select(_) => format!(
            "selected {} in {}",
            reply["selected"].as_str().unwrap_or(""),
            reply["in"].as_str().unwrap_or("")
        ),
        DriveCommand::Press(_) => format!("pressed {}", reply["pressed"].as_str().unwrap_or("")),
        DriveCommand::Wait(_) => format!("visible matches: {}", reply["visible"]),
        DriveCommand::Snapshot(_) => reply["snapshot"].as_str().unwrap_or("").to_owned(),
        DriveCommand::Screenshot(_) => format!(
            "{} ({} bytes)",
            reply["path"].as_str().unwrap_or(""),
            reply["bytes"]
        ),
        DriveCommand::Viewport(_) => format!(
            "viewport {}: {}x{} (touch points {})",
            reply["viewport"].as_str().unwrap_or(""),
            reply["width"],
            reply["height"],
            reply["touch"]
        ),
        DriveCommand::Eval(_) => serde_json::to_string_pretty(&reply["value"]).unwrap_or_default(),
        DriveCommand::Launch(_) | DriveCommand::Stop(_) | DriveCommand::Doctor => String::new(),
    };
    let _ = writeln!(out, "{line}");
    0
}

fn launch(
    args: &LaunchArgs,
    common: &Common,
    dir: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json = common.json;
    let viewport = match Viewport::parse(&args.viewport) {
        Ok(v) => v,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    if let Ok(record) = read_record(dir)
        && (alive(pid_of(&record, "browser")) || alive(pid_of(&record, "hub")))
    {
        let message = format!(
            "a drive already runs in {} (hub {}): `fw hub drive stop{}` first, or pass another --dir",
            dir.display(),
            record["hub"]["url"].as_str().unwrap_or("?"),
            dir_flag(dir)
        );
        return say(err, out, json, EXIT_USAGE, &message, None);
    }
    let chrome = match chromium_from(&|name| std::env::var(name).ok()) {
        Ok(path) => path,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    if let Err(e) = std::fs::create_dir_all(dir) {
        let message = format!("cannot create the drive dir {}: {e}", dir.display());
        return say(err, out, json, EXIT_FAILED, &message, None);
    }
    let mut record = json!({
        "version": 1,
        "dir": dir,
        "viewport": viewport.to_json(),
        "headed": args.headed,
        "started_at": chrono::Utc::now().to_rfc3339(),
    });
    let hub = if let Some(url) = &args.hub {
        hub_attach(url, args.token_file.as_deref(), common.state_dir.as_deref())
    } else {
        hub_spawn(dir, common.state_dir.as_deref())
    };
    let hub = match hub {
        Ok(hub) => hub,
        Err(message) => return say(err, out, json, EXIT_FAILED, &message, None),
    };
    record["hub"] = hub;
    if let Err(message) = write_record(dir, &record) {
        abort(&record, dir);
        return say(err, out, json, EXIT_FAILED, &message, None);
    }
    match browser_spawn(&chrome, dir, &viewport, args.headed) {
        Ok(browser) => record["browser"] = browser,
        Err(message) => {
            abort(&record, dir);
            return say(err, out, json, EXIT_FAILED, &message, None);
        }
    }
    if let Err(message) = write_record(dir, &record) {
        abort(&record, dir);
        return say(err, out, json, EXIT_FAILED, &message, None);
    }
    match emulator_spawn(&record, dir) {
        Ok(holder) => record["emulator"] = holder,
        Err(message) => {
            abort(&record, dir);
            return say(err, out, json, EXIT_FAILED, &message, None);
        }
    }
    if let Err(message) = write_record(dir, &record) {
        abort(&record, dir);
        return say(err, out, json, EXIT_FAILED, &message, None);
    }
    let token = match token_of(&record) {
        Ok(token) => token,
        Err(message) => {
            abort(&record, dir);
            return say(err, out, json, EXIT_FAILED, &message, None);
        }
    };
    let mut req = request(&record, dir, "login");
    req["token"] = json!(token);
    let reply = match run_driver(dir, &req) {
        Ok(reply) => reply,
        Err((message, extra)) => {
            abort(&record, dir);
            let message = format!("{message} (launch undone; logs in {})", dir.display());
            return say(err, out, json, EXIT_FAILED, &message, extra.as_ref());
        }
    };
    let summary = json!({
        "ok": true,
        "dir": dir,
        "hub_url": record["hub"]["url"],
        "token_file": record["hub"]["token_file"],
        "state_dir": record["hub"]["state_dir"],
        "hub_pid": record["hub"]["pid"],
        "browser_pid": record["browser"]["pid"],
        "emulator_pid": record["emulator"]["pid"],
        "cdp": record["browser"]["cdp"],
        "viewport": viewport.name,
        "page": reply["url"],
    });
    if json {
        let _ = writeln!(out, "{summary}");
    } else {
        let _ = writeln!(
            out,
            "hub        {}",
            record["hub"]["url"].as_str().unwrap_or("")
        );
        let _ = writeln!(
            out,
            "token file {}",
            record["hub"]["token_file"].as_str().unwrap_or("")
        );
        if let Some(state) = record["hub"]["state_dir"].as_str() {
            let _ = writeln!(out, "state dir  {state}");
        }
        let _ = writeln!(out, "drive dir  {}", dir.display());
        let _ = writeln!(
            out,
            "browser    pid {}, {} {}",
            record["browser"]["pid"],
            if args.headed { "headed" } else { "headless" },
            viewport.name
        );
        let _ = writeln!(out, "page       {}", reply["url"].as_str().unwrap_or(""));
    }
    0
}

fn abort(record: &Value, dir: &Path) {
    let _ = halt(record, dir, false);
    let _ = std::fs::remove_file(dir.join(RECORD));
}

fn hub_attach(
    url: &str,
    token_file: Option<&Path>,
    state_dir: Option<&Path>,
) -> Result<Value, String> {
    let url = url.trim_end_matches('/');
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!(
            "--hub {url}: give the hub's base URL, e.g. http://127.0.0.1:7420"
        ));
    }
    let token_file = match (token_file, state_dir) {
        (Some(file), _) => file.to_path_buf(),
        (None, Some(state)) => state.join("token"),
        (None, None) => {
            return Err(
                "--hub needs --token-file FILE (or --state-dir DIR holding its token)".to_owned(),
            );
        }
    };
    let token_file = std::path::absolute(&token_file).unwrap_or(token_file);
    if !token_file.is_file() {
        return Err(format!(
            "no token file at {}: pass --token-file (`fw hub token` prints the token on the hub's machine)",
            token_file.display()
        ));
    }
    Ok(json!({"url": url, "token_file": token_file, "launched": false}))
}

fn hub_spawn(dir: &Path, state_dir: Option<&Path>) -> Result<Value, String> {
    let state = state_dir.map_or_else(|| dir.join("state"), Path::to_path_buf);
    let state = std::path::absolute(&state).unwrap_or(state);
    if crate::paths::default_state_dir()
        .and_then(|d| std::path::absolute(d).ok())
        .is_some_and(|d| d == state)
    {
        return Err(format!(
            "{} is the operator's own hub state dir: drive launches an isolated hub; to drive the live hub pass --hub URL explicitly",
            state.display()
        ));
    }
    std::fs::create_dir_all(&state)
        .map_err(|e| format!("cannot create {}: {e}", state.display()))?;
    let runtime = state.join(crate::remote::RUNTIME_FILE);
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this fw binary: {e}"))?;
    let log = dir.join("hub.log");
    let argv: Vec<String> = [
        "hub",
        "serve",
        "--state-dir",
        &state.to_string_lossy(),
        "--port",
        "0",
        "--no-flywheel",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let mut child = crate::daemon::spawn_detached(&exe, &argv, &log)
        .map_err(|e| format!("cannot start the hub ({}): {e}", exe.display()))?;
    let pid = child.id();
    let deadline = Instant::now() + HUB_START;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "the hub exited ({status}) before it listened: see {}",
                log.display()
            ));
        }
        let info: Option<Value> = std::fs::read_to_string(&runtime)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        if let Some(info) = info
            && info["pid"].as_u64() == Some(u64::from(pid))
            && let Some(port) = info["listen"]
                .as_str()
                .and_then(|l| l.rsplit(':').next())
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|p| *p > 0)
        {
            return Ok(json!({
                "url": format!("http://127.0.0.1:{port}"),
                "token_file": state.join("token"),
                "state_dir": state,
                "pid": pid,
                "launched": true,
                "log": log,
            }));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "the hub did not listen within {}s: see {}",
                HUB_START.as_secs(),
                log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn browser_spawn(
    chrome: &Path,
    dir: &Path,
    viewport: &Viewport,
    headed: bool,
) -> Result<Value, String> {
    let profile = dir.join("profile");
    std::fs::create_dir_all(&profile)
        .map_err(|e| format!("cannot create {}: {e}", profile.display()))?;
    let port_file = profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);
    let mut argv = vec![
        "--remote-debugging-port=0".to_owned(),
        "--remote-debugging-address=127.0.0.1".to_owned(),
        format!("--user-data-dir={}", profile.display()),
        format!("--window-size={},{}", viewport.width, viewport.height),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--no-sandbox".to_owned(),
        "--disable-gpu".to_owned(),
        "--disable-dev-shm-usage".to_owned(),
        "--disable-background-timer-throttling".to_owned(),
        "--disable-renderer-backgrounding".to_owned(),
        "--disable-backgrounding-occluded-windows".to_owned(),
    ];
    if !headed {
        argv.push("--headless=new".to_owned());
        argv.push("--hide-scrollbars".to_owned());
        argv.push("--mute-audio".to_owned());
    }
    argv.push("about:blank".to_owned());
    let log = dir.join("browser.log");
    let mut child = crate::daemon::spawn_detached(chrome, &argv, &log)
        .map_err(|e| format!("cannot start {}: {e}; {INSTALL_HINT}", chrome.display()))?;
    let pid = child.id();
    let deadline = Instant::now() + BROWSER_START;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "Chromium exited ({status}) at start: see {}",
                log.display()
            ));
        }
        let port = std::fs::read_to_string(&port_file)
            .ok()
            .and_then(|t| t.lines().next().and_then(|l| l.trim().parse::<u16>().ok()))
            .filter(|p| *p > 0);
        if let Some(port) = port {
            return Ok(json!({
                "pid": pid,
                "cdp": format!("http://127.0.0.1:{port}"),
                "profile": profile,
                "binary": chrome,
                "log": log,
            }));
        }
        if Instant::now() > deadline {
            kill_tree(pid, true);
            let _ = child.wait();
            return Err(format!(
                "Chromium opened no debugging port within {}s: see {}",
                BROWSER_START.as_secs(),
                log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn kill_tree(pid: u32, group: bool) {
    #[cfg(unix)]
    {
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            return;
        };
        let send = |signal: libc::c_int| {
            // SAFETY: kill(2)/killpg(2) on a pid this drive spawned in its own session; no memory is touched.
            unsafe {
                if group {
                    libc::killpg(raw, signal);
                } else {
                    libc::kill(raw, signal);
                }
            }
        };
        send(libc::SIGTERM);
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline && crate::daemon::process_alive(pid) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if crate::daemon::process_alive(pid) {
            send(libc::SIGKILL);
            // SAFETY: as above; the group is the one this drive created with setsid.
            unsafe {
                libc::killpg(raw, libc::SIGKILL);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && crate::daemon::process_alive(pid) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, group);
    }
}

fn halt(record: &Value, dir: &Path, keep_hub: bool) -> Vec<Value> {
    let mut done: Vec<Value> = emulator_halt(record, dir).into_iter().collect();
    if let Some(pid) = pid_of(record, "browser") {
        let profile = dir.join("profile");
        let state = if !alive(Some(pid)) {
            "already gone"
        } else if cmdline_has(pid, &profile) {
            kill_tree(pid, true);
            if alive(Some(pid)) {
                "still running"
            } else {
                "stopped"
            }
        } else {
            "pid reused by another program; left alone"
        };
        done.push(json!({"what": "browser", "pid": pid, "state": state}));
    }
    if record["hub"]["launched"] == json!(true)
        && let Some(pid) = pid_of(record, "hub")
    {
        let state_dir = PathBuf::from(record["hub"]["state_dir"].as_str().unwrap_or_default());
        let state = if keep_hub {
            "kept"
        } else if !alive(Some(pid)) {
            "already gone"
        } else if cmdline_has(pid, &state_dir) {
            kill_tree(pid, false);
            if alive(Some(pid)) {
                "still running"
            } else {
                "stopped"
            }
        } else {
            "pid reused by another program; left alone"
        };
        done.push(json!({"what": "hub", "pid": pid, "state": state}));
    }
    done
}

fn stop(args: &StopArgs, dir: &Path, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let record = match read_record(dir) {
        Ok(record) => record,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    let done = halt(&record, dir, args.keep_hub);
    let survivors = done.iter().any(|d| d["state"] == "still running");
    if !survivors {
        let _ = std::fs::remove_file(dir.join(RECORD));
    }
    if json {
        let mut body = json!({"ok": !survivors, "dir": dir, "stopped": done});
        if args.keep_hub {
            body["hub_url"] = record["hub"]["url"].clone();
        }
        let _ = writeln!(out, "{body}");
    } else {
        for d in &done {
            let _ = writeln!(
                out,
                "{:<8} pid {:<8} {}",
                d["what"].as_str().unwrap_or(""),
                d["pid"],
                d["state"].as_str().unwrap_or("")
            );
        }
        if args.keep_hub && record["hub"]["launched"] == json!(true) {
            let _ = writeln!(
                out,
                "hub still serves {}; stop it with `fw hub stop --state-dir {}`",
                record["hub"]["url"].as_str().unwrap_or(""),
                record["hub"]["state_dir"].as_str().unwrap_or("")
            );
        }
    }
    if survivors {
        let _ = writeln!(
            err,
            "fw hub drive: a recorded pid survived SIGKILL; drive.json kept in {}",
            dir.display()
        );
        return EXIT_FAILED;
    }
    0
}

fn doctor(dir: &Path, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut checks: Vec<Value> = Vec::new();
    let mut add = |name: &str, ok: bool, detail: String, fix: &str| {
        checks.push(json!({"check": name, "ok": ok, "detail": detail, "fix": if ok { Value::Null } else { json!(fix) }}));
    };
    let flag = dir_flag(dir);
    let record = match read_record(dir) {
        Ok(record) => record,
        Err(message) => return say(err, out, json, EXIT_USAGE, &message, None),
    };
    add(
        "drive.json",
        true,
        dir.join(RECORD).display().to_string(),
        "",
    );
    let relaunch = format!("`fw hub drive stop{flag}` then `fw hub drive launch{flag}`");
    if record["hub"]["launched"] == json!(true) {
        let pid = pid_of(&record, "hub");
        add(
            "hub process",
            alive(pid),
            format!("pid {}", pid.unwrap_or(0)),
            &format!("{relaunch} (hub log: {})", dir.join("hub.log").display()),
        );
    }
    let browser_pid = pid_of(&record, "browser");
    let browser_up = alive(browser_pid);
    add(
        "browser process",
        browser_up,
        format!("pid {}", browser_pid.unwrap_or(0)),
        &format!(
            "{relaunch} (browser log: {})",
            dir.join("browser.log").display()
        ),
    );
    let holder = pid_of(&record, "emulator");
    add(
        "viewport holder",
        alive(holder),
        format!(
            "pid {} keeps {} emulation between verbs",
            holder.unwrap_or(0),
            record["viewport"]["name"].as_str().unwrap_or("the")
        ),
        &format!(
            "`fw hub drive viewport {}{flag}` restarts it (log: {})",
            record["viewport"]["name"].as_str().unwrap_or("desktop"),
            dir.join("emulator.log").display()
        ),
    );
    let mut console: Vec<Value> = Vec::new();
    if browser_up {
        let mut req = request(&record, dir, "doctor");
        match token_of(&record) {
            Ok(token) => req["token"] = json!(token),
            Err(message) => add("token", false, message, "pass --token-file at launch"),
        }
        match run_driver(dir, &req) {
            Ok(reply) => {
                let api = &reply["api"];
                add(
                    "hub /api",
                    api["ok"] == json!(true),
                    format!(
                        "{} answers {}",
                        record["hub"]["url"].as_str().unwrap_or(""),
                        api.get("status")
                            .or(api.get("error"))
                            .cloned()
                            .unwrap_or(Value::Null)
                    ),
                    &format!("check the hub is up and its token file is current; else {relaunch}"),
                );
                add(
                    "browser CDP",
                    true,
                    record["browser"]["cdp"].as_str().unwrap_or("").to_owned(),
                    "",
                );
                add(
                    "page",
                    true,
                    format!(
                        "{}  {}",
                        reply["url"].as_str().unwrap_or(""),
                        reply["title"].as_str().unwrap_or("")
                    ),
                    "",
                );
                console = reply["console_errors"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
            }
            Err((message, _)) => add("browser CDP", false, message, &relaunch),
        }
    }
    let ok = checks.iter().all(|c| c["ok"] == json!(true));
    if json {
        let _ = writeln!(
            out,
            "{}",
            json!({"ok": ok, "dir": dir, "checks": checks, "console_errors": console})
        );
    } else {
        for c in &checks {
            let mark = if c["ok"] == json!(true) {
                "ok  "
            } else {
                "FAIL"
            };
            let _ = write!(
                out,
                "{mark} {:<16} {}",
                c["check"].as_str().unwrap_or(""),
                c["detail"].as_str().unwrap_or("")
            );
            if let Some(fix) = c["fix"].as_str() {
                let _ = write!(out, " -- fix: {fix}");
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(
            out,
            "console errors since the last doctor: {}",
            console.len()
        );
        for e in &console {
            let _ = writeln!(
                out,
                "  {} {}",
                e["at"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or("")
            );
        }
    }
    if ok { 0 } else { EXIT_FAILED }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Probe {
        #[command(flatten)]
        drive: DriveArgs,
    }

    fn parse(argv: &[&str]) -> Result<DriveArgs, String> {
        let mut full = vec!["drive"];
        full.extend_from_slice(argv);
        Probe::try_parse_from(full)
            .map(|p| p.drive)
            .map_err(|e| e.to_string())
    }

    fn target(argv: &[&str]) -> Result<Option<Value>, String> {
        let mut full = vec!["snapshot"];
        full.extend_from_slice(argv);
        match parse(&full)?.command {
            DriveCommand::Snapshot(a) => target_of(&a.target),
            other => panic!("parsed {other:?}"),
        }
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn drive_target_by_name_with_role_and_exact() {
        let t = target(&["--name", "Everything", "--role", "button", "--exact"])
            .unwrap()
            .unwrap();
        assert_eq!(
            t,
            json!({"kind": "name", "value": "Everything", "role": "button", "exact": true})
        );
    }

    #[test]
    fn drive_target_absent_is_none_and_role_needs_name() {
        assert_eq!(target(&[]).unwrap(), None);
        assert!(target(&["--role", "button"]).is_err());
        assert_eq!(
            target(&["--exact"]).unwrap_err(),
            "--exact needs --name or --text"
        );
    }

    #[test]
    fn drive_target_two_kinds_is_refused_naming_both() {
        let e = target(&["--name", "A", "--css", ".b"]).unwrap_err();
        assert!(e.contains("--name and --css"), "{e}");
        assert!(e.contains("exactly one"), "{e}");
    }

    #[test]
    fn drive_target_attr_must_be_data_key_value() {
        let t = target(&["--attr", "data-action=close"]).unwrap().unwrap();
        assert_eq!(t["attr"], "data-action");
        assert_eq!(t["value"], "close");
        assert!(
            target(&["--attr", "data-action"])
                .unwrap_err()
                .contains("data-KEY=VALUE")
        );
        assert!(
            target(&["--attr", "class=x"])
                .unwrap_err()
                .contains("use --css")
        );
        assert!(
            target(&["--testid", "t", "--exact"])
                .unwrap_err()
                .contains("not --testid")
        );
        assert!(target(&["--css", ""]).unwrap_err().contains("is empty"));
    }

    #[test]
    fn drive_click_without_target_names_the_handles() {
        let e = require_target(&TargetArgs::default(), "click").unwrap_err();
        assert!(e.starts_with("click needs a TARGET: --name NAME"), "{e}");
    }

    #[test]
    fn drive_verbs_are_a_valid_clap_definition() {
        use clap::CommandFactory;
        Probe::command().debug_assert();
    }

    #[test]
    fn drive_type_takes_text_then_a_text_target() {
        let args = parse(&["type", "phone hello", "--text", "Prompt", "--submit"]).unwrap();
        let DriveCommand::Type(a) = args.command else {
            panic!("not type");
        };
        assert_eq!(a.input, "phone hello");
        assert!(a.submit);
        assert_eq!(
            target_of(&a.target).unwrap(),
            Some(json!({"kind": "text", "value": "Prompt", "exact": false}))
        );
    }

    #[test]
    fn drive_select_takes_option_then_target() {
        let args = parse(&["select", "Folder", "--name", "Velocity Workspace"]).unwrap();
        match args.command {
            DriveCommand::Select(a) => {
                assert_eq!(a.option, "Folder");
                assert_eq!(
                    target_of(&a.target).unwrap(),
                    Some(json!({"kind": "name", "value": "Velocity Workspace", "exact": false}))
                );
            }
            other => panic!("parsed {other:?}"),
        }
        let bare = parse(&["select", "Folder"]).unwrap();
        let DriveCommand::Select(a) = bare.command else {
            panic!("not select");
        };
        let e = require_target(&a.target, "select").unwrap_err();
        assert!(e.starts_with("select needs a TARGET"), "{e}");
        assert!(parse(&["select"]).is_err());
    }

    #[test]
    fn drive_launched_hub_inherits_the_callers_environment() {
        let dir = std::env::temp_dir().join(format!("fw-drive-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("env.log");
        let mut child =
            crate::daemon::spawn_detached(Path::new("/usr/bin/env"), &[], &log).unwrap();
        assert!(child.wait().unwrap().success());
        let seen = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let mut checked = 0;
        for name in ["PATH", "HOME", "SHELL", "CLAUDE_CONFIG_DIR", "FW_SEED_DIR"] {
            if let Ok(value) = std::env::var(name) {
                let line = format!("{name}={value}");
                assert!(
                    seen.lines().any(|l| l == line),
                    "{line} not inherited:\n{seen}"
                );
                checked += 1;
            }
        }
        assert!(
            checked >= 2,
            "PATH and HOME must be set to check inheritance"
        );
    }

    #[test]
    fn drive_viewport_names_and_sizes() {
        let phone = Viewport::parse("phone").unwrap();
        assert_eq!((phone.width, phone.height, phone.mobile), (390, 844, true));
        let desk = Viewport::parse("desktop").unwrap();
        assert_eq!((desk.width, desk.height, desk.mobile), (1440, 900, false));
        let custom = Viewport::parse("1280x720").unwrap();
        assert_eq!((custom.width, custom.height), (1280, 720));
        for bad in ["tablet", "1280", "10x10", "x720", "1280x"] {
            assert!(
                Viewport::parse(bad)
                    .unwrap_err()
                    .contains("use desktop, phone, or WxH"),
                "{bad}"
            );
        }
    }

    #[test]
    fn drive_dir_precedence() {
        let flag = Path::new("/x/flag");
        let all = env_of(&[
            ("FW_HUB_DRIVE_DIR", "/x/env"),
            ("FLYWHEEL_SCRATCH", "/x/scratch"),
            ("TMPDIR", "/x/tmp"),
        ]);
        assert_eq!(resolve_dir(Some(flag), &all, 7), PathBuf::from("/x/flag"));
        assert_eq!(resolve_dir(None, &all, 7), PathBuf::from("/x/env"));
        let scratch = env_of(&[
            ("FW_HUB_DRIVE_DIR", ""),
            ("FLYWHEEL_SCRATCH", "/x/scratch"),
            ("TMPDIR", "/x/tmp"),
        ]);
        assert_eq!(
            resolve_dir(None, &scratch, 7),
            PathBuf::from("/x/scratch/hub-drive")
        );
        let tmp = env_of(&[("TMPDIR", "/x/tmp")]);
        assert_eq!(
            resolve_dir(None, &tmp, 7),
            PathBuf::from("/x/tmp/fw-hub-drive-7")
        );
        assert_eq!(
            resolve_dir(None, &env_of(&[]), 7),
            PathBuf::from("/tmp/fw-hub-drive-7")
        );
    }

    #[test]
    fn drive_verbs_without_a_record_say_how_to_launch() {
        let dir = std::env::temp_dir().join(format!("fw-drive-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for argv in [vec!["doctor"], vec!["click", "--name", "x"], vec!["stop"]] {
            let mut full = argv.clone();
            let d = dir.to_string_lossy().into_owned();
            full.extend(["--dir", &d, "--json"]);
            let args = parse(&full).unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            assert_eq!(main(&args, &mut out, &mut err), EXIT_USAGE, "{argv:?}");
            let err = String::from_utf8(err).unwrap();
            assert!(
                err.contains("no drive runs in") && err.contains("fw hub drive launch --dir"),
                "{err}"
            );
            let body: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(body["ok"], false);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drive_launch_refuses_the_operator_state_dir_and_bare_hub() {
        let Some(live) = crate::paths::default_state_dir() else {
            return;
        };
        let e = hub_spawn(Path::new("/nonexistent"), Some(&live)).unwrap_err();
        assert!(
            e.contains("operator's own hub state dir") && e.contains("--hub URL"),
            "{e}"
        );
        assert!(
            hub_attach("127.0.0.1:7420", None, None)
                .unwrap_err()
                .contains("base URL")
        );
        assert!(
            hub_attach("http://127.0.0.1:1", None, None)
                .unwrap_err()
                .contains("--token-file FILE")
        );
        assert!(parse(&["launch", "--token-file", "/t"]).is_err());
    }

    #[test]
    fn drive_chromium_override_must_exist() {
        let e = chromium_from(&env_of(&[("CHROMIUM", "/nonexistent/chrome")])).unwrap_err();
        assert!(e.contains("not a file"), "{e}");
        let e = chromium_from(&env_of(&[("HOME", "/nonexistent")])).unwrap_err();
        assert!(e.contains("npx playwright install chromium"), "{e}");
    }
}
