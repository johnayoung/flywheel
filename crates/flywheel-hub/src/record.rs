use crate::hub::{Hub, HubError, HubEvent};
use crate::pty::{Attachment, PtySession, SessionEvent};
use crate::state::StateError;
use crate::vt::Emulator;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub const RECORDINGS_DIR: &str = "recordings";
const ACTIVE_FILE: &str = "active.json";
pub const DEFAULT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const EVENT_OVERHEAD: u64 = 64;
const END_RESERVE: u64 = 512;
const MAX_HEADER: u64 = 64 * 1024;
const TAIL: u64 = 256 * 1024;

pub const MIN_PART_BYTES: u64 = 64 * 1024;
pub const MAX_PART_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const MAX_DIR_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

const SIZE_UNITS: &[(&str, u64)] = &[
    ("tib", 1 << 40),
    ("gib", 1 << 30),
    ("mib", 1 << 20),
    ("kib", 1 << 10),
    ("tb", 1 << 40),
    ("gb", 1 << 30),
    ("mb", 1 << 20),
    ("kb", 1 << 10),
    ("t", 1 << 40),
    ("g", 1 << 30),
    ("m", 1 << 20),
    ("k", 1 << 10),
    ("b", 1),
];

pub fn parse_size(raw: &str) -> Result<u64, String> {
    let text = raw.trim().to_ascii_lowercase().replace(' ', "");
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    let bad =
        || format!("bad size {raw:?}: a number of bytes, or with a unit like 512KiB, 64MiB, 1GiB");
    let n: u64 = number.parse().map_err(|_| bad())?;
    let scale = if unit.is_empty() {
        1
    } else {
        SIZE_UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .map(|(_, scale)| *scale)
            .ok_or_else(bad)?
    };
    n.checked_mul(scale).ok_or_else(bad)
}

pub fn format_size(bytes: u64) -> String {
    for (name, scale) in [
        ("TiB", 1u64 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ] {
        if bytes >= scale && bytes.is_multiple_of(scale) {
            return format!("{}{name}", bytes / scale);
        }
    }
    bytes.to_string()
}

const RUN: u8 = 0;
const STOP: u8 = 1;
const FREEZE: u8 = 2;

struct Control {
    state: AtomicU8,
    changed: tokio::sync::Notify,
}

impl Control {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(RUN),
            changed: tokio::sync::Notify::new(),
        })
    }

    fn set(&self, state: u8) {
        self.state.store(state, Ordering::Release);
        self.changed.notify_one();
    }

    fn get(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordLimits {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for RecordLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("recording {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn io_error(path: &Path) -> impl Fn(std::io::Error) -> RecordError + '_ {
    move |source| RecordError::Io {
        path: path.to_owned(),
        source,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingInfo {
    pub name: String,
    pub session_id: Option<String>,
    pub title: Option<String>,
    pub part: u32,
    pub size: u64,
    pub started: Option<u64>,
    pub modified: Option<u64>,
    pub cols: Option<u64>,
    pub rows: Option<u64>,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ActiveEntry {
    session_id: String,
    file: String,
    base: String,
    part: u32,
    started_ms: u64,
    title: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ActiveFile {
    recordings: Vec<ActiveEntry>,
}

pub type EndNotice = Arc<dyn Fn(&str, &str) + Send + Sync>;

struct Recorder {
    entry: Arc<Mutex<ActiveEntry>>,
    generation: u64,
    control: Arc<Control>,
    thread: Option<std::thread::JoinHandle<()>>,
}

pub struct Recordings {
    dir: PathBuf,
    limits: Mutex<RecordLimits>,
    recorders: Mutex<HashMap<String, Recorder>>,
    generation: std::sync::atomic::AtomicU64,
    sweeping: Mutex<()>,
}

impl std::fmt::Debug for Recordings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recordings")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 200
        && name.ends_with(".cast")
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !name.contains("..")
}

fn file_label(name: &str, session_id: &str) -> String {
    let mut label = String::new();
    for c in name.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '-'
        };
        if c == '-' && (label.is_empty() || label.ends_with('-')) {
            continue;
        }
        label.push(c);
        if label.len() >= 48 {
            break;
        }
    }
    let label = label.trim_end_matches('-');
    if label.is_empty() {
        session_id.chars().take(12).collect()
    } else {
        label.to_owned()
    }
}

fn base_of(name: &str) -> &str {
    let stem = name.strip_suffix(".cast").unwrap_or(name);
    match stem.rsplit_once(".part") {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => stem,
    }
}

fn part_file(base: &str, part: u32) -> String {
    if part <= 1 {
        format!("{base}.cast")
    } else {
        format!("{base}.part{part}.cast")
    }
}

impl Recordings {
    pub fn new(state_dir: &Path, limits: RecordLimits) -> Self {
        Self {
            dir: state_dir.join(RECORDINGS_DIR),
            limits: Mutex::new(limits),
            recorders: Mutex::new(HashMap::new()),
            generation: std::sync::atomic::AtomicU64::new(0),
            sweeping: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn limits(&self) -> RecordLimits {
        *self.limits.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_limits(&self, limits: RecordLimits) {
        *self.limits.lock().unwrap_or_else(PoisonError::into_inner) = limits;
    }

    fn recorders(&self) -> MutexGuard<'_, HashMap<String, Recorder>> {
        self.recorders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn ensure_dir(&self) -> Result<(), RecordError> {
        crate::paths::ensure_private_dir(&self.dir).map_err(io_error(&self.dir))
    }

    pub fn clear_stale(&self) {
        let path = self.dir.join(ACTIVE_FILE);
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }

    fn save_active(&self) {
        let recordings: Vec<ActiveEntry> = self
            .recorders()
            .values()
            .map(|r| {
                r.entry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            })
            .collect();
        let path = self.dir.join(ACTIVE_FILE);
        if recordings.is_empty() {
            let _ = fs::remove_file(&path);
            return;
        }
        if self.ensure_dir().is_err() {
            return;
        }
        if let Ok(json) = serde_json::to_vec_pretty(&ActiveFile { recordings })
            && let Err(e) = crate::auth::write_private(&path, &json)
        {
            eprintln!("fw hub: {}: {e}", path.display());
        }
    }

    pub fn active_file(&self, id: &str) -> Option<String> {
        self.recorders().get(id).map(|r| {
            r.entry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .file
                .clone()
        })
    }

    pub fn is_recording(&self, id: &str) -> bool {
        self.recorders().get(id).is_some_and(|r| r.thread.is_some())
    }

    pub fn start(
        self: &Arc<Self>,
        session_id: &str,
        label: &str,
        title: &str,
        session: &Arc<PtySession>,
        ended: EndNotice,
    ) -> Result<(RecordingInfo, bool), RecordError> {
        if let Some(file) = self.active_file(session_id) {
            return Ok((self.info_of(&file)?, false));
        }
        if session.exit_info().is_some() || session.is_released() {
            return Err(RecordError::Conflict(format!(
                "session {session_id} is not running: nothing to record"
            )));
        }
        self.ensure_dir()?;
        let started_ms = now_ms();
        let stamp =
            chrono::DateTime::<chrono::Utc>::from(UNIX_EPOCH + Duration::from_millis(started_ms))
                .format("%Y%m%dT%H%M%S%3fZ")
                .to_string();
        let mut base = format!("{}-{stamp}", file_label(label, session_id));
        if self.dir.join(part_file(&base, 1)).exists() {
            let short: String = session_id.chars().take(8).collect();
            base = format!("{base}-{short}");
        }
        let entry = ActiveEntry {
            session_id: session_id.to_owned(),
            file: part_file(&base, 1),
            base,
            part: 1,
            started_ms,
            title: title.to_owned(),
        };
        self.sweep();
        let attachment = session.attach_with(0);
        if attachment.exit.is_some() {
            return Err(RecordError::Conflict(format!(
                "session {session_id} is not running: nothing to record"
            )));
        }
        let path = self.dir.join(&entry.file);
        let mut writer = CastWriter::create(&path, attachment.cols, attachment.rows, &entry)
            .map_err(io_error(&path))?;
        writer
            .snapshot(&attachment.replay)
            .map_err(io_error(&path))?;
        writer.flush().map_err(io_error(&path))?;
        let file = entry.file.clone();
        let started = {
            let mut recorders = self.recorders();
            if recorders.contains_key(session_id) {
                drop(recorders);
                let _ = fs::remove_file(&path);
                return Ok((
                    self.info_of(&self.active_file(session_id).unwrap_or_default())?,
                    false,
                ));
            }
            let recorder = self.spawn(entry, writer, attachment, session, ended);
            recorders.insert(session_id.to_owned(), recorder);
            true
        };
        self.save_active();
        Ok((self.info_of(&file)?, started))
    }

    fn spawn(
        self: &Arc<Self>,
        entry: ActiveEntry,
        writer: CastWriter,
        attachment: Attachment,
        session: &Arc<PtySession>,
        ended: EndNotice,
    ) -> Recorder {
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let entry = Arc::new(Mutex::new(entry));
        let control = Control::new();
        let worker = Worker {
            owner: Arc::downgrade(self),
            entry: Arc::clone(&entry),
            generation,
            control: Arc::clone(&control),
            session: Arc::downgrade(session),
            mirror: mirror_of(attachment.cols, attachment.rows, &attachment.replay),
            events: attachment.events,
            writer,
            ended,
        };
        let thread = std::thread::Builder::new()
            .name("hub-recorder".into())
            .spawn(move || worker.run())
            .ok();
        Recorder {
            entry,
            generation,
            control,
            thread,
        }
    }

    pub fn stop(&self, id: &str) -> Result<RecordingInfo, RecordError> {
        let (entry, generation, thread) = {
            let mut recorders = self.recorders();
            let Some(recorder) = recorders.get_mut(id) else {
                return Err(RecordError::Conflict(format!(
                    "session {id} is not being recorded"
                )));
            };
            recorder.control.set(STOP);
            (
                Arc::clone(&recorder.entry),
                recorder.generation,
                recorder.thread.take(),
            )
        };
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        {
            let mut recorders = self.recorders();
            if recorders
                .get(id)
                .is_some_and(|r| r.generation == generation)
            {
                recorders.remove(id);
            }
        }
        self.save_active();
        let file = entry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .file
            .clone();
        self.info_of(&file)
    }

    pub fn stop_all(&self) {
        let recorders: Vec<Recorder> = self.recorders().drain().map(|(_, r)| r).collect();
        for recorder in &recorders {
            recorder.control.set(STOP);
        }
        for mut recorder in recorders {
            if let Some(thread) = recorder.thread.take() {
                let _ = thread.join();
            }
        }
        self.clear_stale();
    }

    pub fn freeze(&self) {
        let threads: Vec<std::thread::JoinHandle<()>> = {
            let mut recorders = self.recorders();
            recorders
                .values_mut()
                .filter_map(|r| {
                    r.control.set(FREEZE);
                    r.thread.take()
                })
                .collect()
        };
        for thread in threads {
            let _ = thread.join();
        }
        self.save_active();
    }

    pub fn load_active(&self) {
        let path = self.dir.join(ACTIVE_FILE);
        let Ok(bytes) = fs::read(&path) else {
            return;
        };
        let Ok(file) = serde_json::from_slice::<ActiveFile>(&bytes) else {
            eprintln!(
                "fw hub: {}: unreadable; recordings not resumed",
                path.display()
            );
            return;
        };
        let mut recorders = self.recorders();
        for entry in file.recordings {
            if !valid_name(&entry.file) || recorders.contains_key(&entry.session_id) {
                continue;
            }
            let generation = self
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            recorders.insert(
                entry.session_id.clone(),
                Recorder {
                    entry: Arc::new(Mutex::new(entry)),
                    generation,
                    control: Control::new(),
                    thread: None,
                },
            );
        }
    }

    pub fn resume(
        self: &Arc<Self>,
        live: impl Fn(&str) -> Option<Arc<PtySession>>,
        ended: &EndNotice,
    ) {
        let ids: Vec<String> = self
            .recorders()
            .iter()
            .filter(|(_, r)| r.thread.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let Some(old) = self.recorders().remove(&id) else {
                continue;
            };
            let entry = old
                .entry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let path = self.dir.join(&entry.file);
            let Some(session) = live(&id) else {
                continue;
            };
            let attachment = session.attach_with(0);
            let mut writer = match CastWriter::append(&path, entry.started_ms) {
                Ok(writer) => writer,
                Err(e) => {
                    eprintln!("fw hub: recording {}: {e}; not resumed", path.display());
                    continue;
                }
            };
            if let Some(exit) = &attachment.exit {
                let _ = writer.marker(&exit_label(exit.code, exit.signal.as_deref()));
                let _ = writer.flush();
                continue;
            }
            let recorder = self.spawn(entry, writer, attachment, &session, Arc::clone(ended));
            self.recorders().insert(id, recorder);
        }
        self.save_active();
    }

    fn ended(&self, id: &str, generation: u64) -> bool {
        let removed = {
            let mut recorders = self.recorders();
            if recorders
                .get(id)
                .is_some_and(|r| r.generation == generation)
            {
                recorders.remove(id);
                true
            } else {
                false
            }
        };
        if removed {
            self.save_active();
        }
        removed
    }

    fn sweep(&self) {
        let _sweeping = self.sweeping.lock().unwrap_or_else(PoisonError::into_inner);
        let active: HashSet<String> = self
            .recorders()
            .values()
            .map(|r| {
                r.entry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .file
                    .clone()
            })
            .collect();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf, String)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !valid_name(&name) {
                    return None;
                }
                let meta = e.metadata().ok()?;
                meta.is_file().then(|| {
                    (
                        meta.modified().unwrap_or(UNIX_EPOCH),
                        meta.len(),
                        e.path(),
                        name,
                    )
                })
            })
            .collect();
        let max_total = self.limits().max_total_bytes;
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        files.sort_by_key(|f| f.0);
        for (_, size, path, name) in files {
            if total <= max_total {
                break;
            }
            if active.contains(&name) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
    }

    pub fn list(&self) -> Result<Vec<RecordingInfo>, RecordError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(RecordError::Io {
                    path: self.dir.clone(),
                    source,
                });
            }
        };
        let mut list: Vec<RecordingInfo> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                valid_name(&name)
                    .then(|| self.info_of(&name).ok())
                    .flatten()
            })
            .collect();
        let mut latest: HashMap<String, (Option<u64>, Option<u64>)> = HashMap::new();
        for info in &list {
            let slot = latest.entry(base_of(&info.name).to_owned()).or_default();
            *slot = (*slot).max((info.started, info.modified));
        }
        list.sort_by(|a, b| {
            let (ka, kb) = (base_of(&a.name), base_of(&b.name));
            latest[kb]
                .cmp(&latest[ka])
                .then(kb.cmp(ka))
                .then(a.part.cmp(&b.part))
        });
        Ok(list)
    }

    pub fn path_of(&self, name: &str) -> Result<PathBuf, RecordError> {
        if !valid_name(name) {
            return Err(RecordError::Invalid(format!(
                "{name:?} is not a recording name"
            )));
        }
        let path = self.dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(path),
            _ => Err(RecordError::NotFound(format!("recording {name}"))),
        }
    }

    pub fn delete(&self, name: &str) -> Result<(), RecordError> {
        let path = self.path_of(name)?;
        let active = self
            .recorders()
            .values()
            .any(|r| r.entry.lock().unwrap_or_else(PoisonError::into_inner).file == name);
        if active {
            return Err(RecordError::Conflict(format!(
                "{name} is still being recorded: stop it first"
            )));
        }
        fs::remove_file(&path).map_err(io_error(&path))
    }

    fn info_of(&self, name: &str) -> Result<RecordingInfo, RecordError> {
        let path = self.path_of(name)?;
        let meta = fs::metadata(&path).map_err(io_error(&path))?;
        let header = read_header(&path).unwrap_or(Value::Null);
        let active = self
            .recorders()
            .values()
            .any(|r| r.entry.lock().unwrap_or_else(PoisonError::into_inner).file == name);
        let hub = &header["x_fw_hub"];
        Ok(RecordingInfo {
            name: name.to_owned(),
            session_id: hub["session_id"].as_str().map(str::to_owned),
            title: header["title"].as_str().map(str::to_owned),
            part: hub["part"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .unwrap_or(1),
            size: meta.len(),
            started: header["timestamp"].as_u64(),
            modified: meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
            cols: header["width"].as_u64(),
            rows: header["height"].as_u64(),
            active,
        })
    }
}

fn read_header(path: &Path) -> Option<Value> {
    let mut file = fs::File::open(path).ok()?;
    let mut head = Vec::new();
    (&mut file).take(MAX_HEADER).read_to_end(&mut head).ok()?;
    let line = head.split(|&b| b == b'\n').next()?;
    serde_json::from_slice(line).ok()
}

fn exit_label(code: Option<i32>, signal: Option<&str>) -> String {
    match (code, signal) {
        (_, Some(signal)) => format!("exit: killed by {signal}"),
        (Some(code), None) => format!("exit: {code}"),
        (None, None) => "exit".to_owned(),
    }
}

struct Worker {
    owner: Weak<Recordings>,
    entry: Arc<Mutex<ActiveEntry>>,
    generation: u64,
    control: Arc<Control>,
    session: Weak<PtySession>,
    mirror: Emulator,
    events: broadcast::Receiver<SessionEvent>,
    writer: CastWriter,
    ended: EndNotice,
}

fn mirror_of(cols: u16, rows: u16, replay: &[u8]) -> Emulator {
    let mut mirror = Emulator::new(cols, rows, 0);
    mirror.process(replay);
    drop(mirror.take_replies());
    mirror
}

impl Worker {
    fn run(mut self) {
        let mut stopping: Option<usize> = None;
        let waiter = tokio::runtime::Builder::new_current_thread().build();
        let mut held: Option<Result<SessionEvent, broadcast::error::TryRecvError>> = None;
        let finished = loop {
            match (stopping, self.control.get()) {
                (Some(0), _) => break false,
                (Some(left), _) => stopping = Some(left - 1),
                (None, STOP) => {
                    stopping = Some(self.events.len() + usize::from(held.is_some()));
                    continue;
                }
                (None, FREEZE) => {
                    let _ = self.writer.flush();
                    return;
                }
                (None, _) => {}
            }
            match held.take().unwrap_or_else(|| self.events.try_recv()) {
                Ok(SessionEvent::Output(bytes)) => {
                    let text = self.writer.output_text(&bytes);
                    if !text.is_empty() && !self.record_output(&text) {
                        break true;
                    }
                }
                Ok(SessionEvent::Resize { cols, rows }) => {
                    if !self.room_for(0) && !self.fresh() && !self.rotate() {
                        break true;
                    }
                    if let Err(e) = self.writer.resize(cols, rows) {
                        break self.failed(&e);
                    }
                    self.mirror.resize(cols, rows);
                }
                Ok(SessionEvent::Exit(info)) => {
                    let _ = self
                        .writer
                        .marker(&exit_label(info.code, info.signal.as_deref()));
                    break true;
                }
                Err(broadcast::error::TryRecvError::Closed) => break true,
                Err(broadcast::error::TryRecvError::Lagged(_)) if stopping.is_some() => {
                    break false;
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    let room = self.fresh()
                        || self.room_for(self.screen_estimate().saturating_mul(6))
                        || self.rotate();
                    if !room || !self.resync() {
                        break true;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    if stopping.is_some() {
                        break false;
                    }
                    if let Err(e) = self.writer.flush() {
                        break self.failed(&e);
                    }
                    let waiter = match &waiter {
                        Ok(waiter) => waiter,
                        Err(e) => break self.failed(e),
                    };
                    let control = &self.control;
                    let events = &mut self.events;
                    held = waiter.block_on(async {
                        tokio::select! {
                            event = events.recv() => Some(event.map_err(|e| match e {
                                broadcast::error::RecvError::Closed => {
                                    broadcast::error::TryRecvError::Closed
                                }
                                broadcast::error::RecvError::Lagged(n) => {
                                    broadcast::error::TryRecvError::Lagged(n)
                                }
                            })),
                            () = control.changed.notified() => None,
                        }
                    });
                }
            }
        };
        let _ = self.writer.finish();
        if finished && let Some(owner) = self.owner.upgrade() {
            let (id, file) = {
                let entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
                (entry.session_id.clone(), entry.file.clone())
            };
            if owner.ended(&id, self.generation) {
                (self.ended)(&id, &file);
            }
        }
    }

    fn record_output(&mut self, text: &str) -> bool {
        let mut rest = text;
        loop {
            let line = match self.writer.text_line(rest) {
                Ok(line) => line,
                Err(e) => return !self.failed(&e),
            };
            if self.room_for(line.len()) {
                if let Err(e) = self.writer.line(&line) {
                    return !self.failed(&e);
                }
                self.mirror_output(rest);
                return true;
            }
            if self.fresh() {
                let budget = self.room_left().saturating_sub(EVENT_OVERHEAD);
                let head = fitting_prefix(rest, budget);
                let wrote = self
                    .writer
                    .text_line(head)
                    .and_then(|line| self.writer.line(&line));
                if let Err(e) = wrote {
                    return !self.failed(&e);
                }
                self.mirror_output(head);
                rest = &rest[head.len()..];
                if rest.is_empty() {
                    return true;
                }
            }
            if !self.rotate() {
                return false;
            }
        }
    }

    fn mirror_output(&mut self, text: &str) {
        self.mirror.process(text.as_bytes());
        drop(self.mirror.take_replies());
    }

    fn room_for(&self, len: usize) -> bool {
        u64::try_from(len).is_ok_and(|len| len <= self.room_left())
    }

    fn room_left(&self) -> u64 {
        self.max_file_bytes()
            .saturating_sub(self.writer.bytes)
            .saturating_sub(1 + EVENT_OVERHEAD + END_RESERVE)
    }

    fn fresh(&self) -> bool {
        self.writer.bytes <= self.writer.opening
    }

    fn screen_estimate(&self) -> usize {
        self.session.upgrade().map_or(0, |s| {
            let (cols, rows) = s.size();
            usize::from(cols) * usize::from(rows) * 24
        })
    }

    fn max_file_bytes(&self) -> u64 {
        self.owner
            .upgrade()
            .map_or(DEFAULT_MAX_FILE_BYTES, |o| o.limits().max_file_bytes)
    }

    fn failed(&self, e: &std::io::Error) -> bool {
        eprintln!(
            "fw hub: recording {}: {e}; recording stopped",
            self.writer.path.display()
        );
        true
    }

    fn resync(&mut self) -> bool {
        let Some(session) = self.session.upgrade() else {
            return false;
        };
        let attachment = session.attach_with(0);
        self.events = attachment.events;
        self.mirror = mirror_of(attachment.cols, attachment.rows, &attachment.replay);
        let wrote = self.writer.marker("resync").and_then(|()| {
            self.writer.resize(attachment.cols, attachment.rows)?;
            match self.writer.output_line(&attachment.replay)? {
                Some(line) => self.writer.line(&line),
                None => Ok(()),
            }
        });
        wrote.is_ok() && !self.ended_meanwhile(attachment.exit.as_ref())
    }

    fn ended_meanwhile(&mut self, exit: Option<&crate::pty::ExitInfo>) -> bool {
        let Some(info) = exit else {
            return false;
        };
        let _ = self
            .writer
            .marker(&exit_label(info.code, info.signal.as_deref()));
        true
    }

    fn rotate(&mut self) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let snapshot = self.mirror.snapshot(0);
        let (cols, rows) = self.mirror.size();
        let cols = u16::try_from(cols).unwrap_or(u16::MAX);
        let rows = u16::try_from(rows).unwrap_or(u16::MAX);
        let next = {
            let entry = self.entry.lock().unwrap_or_else(PoisonError::into_inner);
            let part = entry.part + 1;
            ActiveEntry {
                file: part_file(&entry.base, part),
                part,
                started_ms: now_ms(),
                ..entry.clone()
            }
        };
        let pending = std::mem::take(&mut self.writer.pending);
        let _ = self.writer.marker(&format!("continued in {}", next.file));
        let _ = self.writer.finish();
        let path = owner.dir.join(&next.file);
        let created = CastWriter::create(&path, cols, rows, &next).and_then(|mut writer| {
            writer.snapshot(&snapshot)?;
            writer.flush()?;
            Ok(writer)
        });
        match created {
            Ok(writer) => {
                self.writer = writer;
                self.writer.pending = pending;
                *self.entry.lock().unwrap_or_else(PoisonError::into_inner) = next;
                owner.save_active();
                owner.sweep();
                true
            }
            Err(e) => {
                self.failed(&e);
                false
            }
        }
    }
}

fn fitting_prefix(text: &str, budget: u64) -> &str {
    let mut used = 0u64;
    for (at, c) in text.char_indices() {
        let escaped = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if u32::from(c) < 0x20 => 6,
            c => c.len_utf8() as u64,
        };
        used += escaped;
        if used > budget {
            let end = if at == 0 { c.len_utf8() } else { at };
            return &text[..end];
        }
    }
    text
}

struct CastWriter {
    path: PathBuf,
    file: BufWriter<fs::File>,
    started_ms: u64,
    last: f64,
    bytes: u64,
    opening: u64,
    pending: Vec<u8>,
}

impl CastWriter {
    fn create(path: &Path, cols: u16, rows: u16, entry: &ActiveEntry) -> std::io::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        let header = json!({
            "version": 2,
            "width": cols,
            "height": rows,
            "timestamp": entry.started_ms / 1000,
            "title": entry.title,
            "env": { "TERM": "xterm-256color" },
            "x_fw_hub": { "session_id": entry.session_id, "part": entry.part },
        });
        let mut writer = Self {
            path: path.to_owned(),
            file: BufWriter::new(file),
            started_ms: entry.started_ms,
            last: 0.0,
            bytes: 0,
            opening: 0,
            pending: Vec::new(),
        };
        writer.line(&header.to_string())?;
        Ok(writer)
    }

    fn append(path: &Path, started_ms: u64) -> std::io::Result<Self> {
        let mut file = fs::OpenOptions::new().read(true).append(true).open(path)?;
        let len = file.metadata()?.len();
        let last = last_event_time(&mut file, len).unwrap_or(0.0);
        let torn = len > 0 && {
            file.seek(SeekFrom::Start(len - 1))?;
            let mut byte = [0u8; 1];
            file.read_exact(&mut byte)?;
            byte[0] != b'\n'
        };
        let mut writer = Self {
            path: path.to_owned(),
            file: BufWriter::new(file),
            started_ms,
            last,
            bytes: len,
            opening: 0,
            pending: Vec::new(),
        };
        if torn {
            writer.file.write_all(b"\n")?;
            writer.bytes += 1;
        }
        Ok(writer)
    }

    fn time(&mut self) -> f64 {
        let elapsed = now_ms().saturating_sub(self.started_ms);
        #[allow(clippy::cast_precision_loss)]
        let t = elapsed as f64 / 1000.0;
        self.last = self.last.max(t);
        self.last
    }

    fn line(&mut self, text: &str) -> std::io::Result<()> {
        self.file.write_all(text.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.bytes += text.len() as u64 + 1;
        Ok(())
    }

    fn event(&mut self, code: &str, data: &str) -> std::io::Result<()> {
        let t = self.time();
        let line = serde_json::to_string(&(t, code, data)).map_err(std::io::Error::other)?;
        self.line(&line)
    }

    #[cfg(test)]
    fn output(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self.output_line(bytes)? {
            Some(line) => self.line(&line),
            None => Ok(()),
        }
    }

    fn output_line(&mut self, bytes: &[u8]) -> std::io::Result<Option<String>> {
        let text = self.output_text(bytes);
        if text.is_empty() {
            return Ok(None);
        }
        self.text_line(&text).map(Some)
    }

    fn output_text(&mut self, bytes: &[u8]) -> String {
        take_text(&mut self.pending, bytes)
    }

    fn text_line(&mut self, text: &str) -> std::io::Result<String> {
        let t = self.time();
        serde_json::to_string(&(t, "o", text)).map_err(std::io::Error::other)
    }

    fn snapshot(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let line = serde_json::to_string(&(0.0, "o", text)).map_err(std::io::Error::other)?;
        self.line(&line)?;
        self.opening = self.bytes;
        Ok(())
    }

    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.flush_pending()?;
        self.event("r", &format!("{cols}x{rows}"))
    }

    fn marker(&mut self, label: &str) -> std::io::Result<()> {
        self.flush_pending()?;
        self.event("m", label)
    }

    fn flush_pending(&mut self) -> std::io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
        self.event("o", &text)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.flush_pending()?;
        self.file.flush()?;
        self.file.get_ref().sync_data()
    }
}

fn take_text(pending: &mut Vec<u8>, bytes: &[u8]) -> String {
    pending.extend_from_slice(bytes);
    let mut out = String::new();
    let mut rest: &[u8] = pending;
    let keep = loop {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break Vec::new();
            }
            Err(e) => {
                let (valid, after) = rest.split_at(e.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                match e.error_len() {
                    Some(n) => {
                        out.push('\u{FFFD}');
                        rest = &after[n..];
                    }
                    None => break after.to_vec(),
                }
            }
        }
    };
    *pending = keep;
    out
}

fn last_event_time(file: &mut fs::File, len: u64) -> Option<f64> {
    let from = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    tail.split(|&b| b == b'\n')
        .rev()
        .filter(|line| line.first() == Some(&b'['))
        .find_map(|line| {
            let value: Value = serde_json::from_slice(line).ok()?;
            value.get(0)?.as_f64()
        })
}

impl From<RecordError> for HubError {
    fn from(e: RecordError) -> Self {
        match e {
            RecordError::Invalid(m) => StateError::Invalid(m).into(),
            RecordError::NotFound(m) => StateError::NotFound(m).into(),
            RecordError::Conflict(m) => StateError::Conflict(m).into(),
            e @ RecordError::Io { .. } => HubError::Internal(e.to_string()),
        }
    }
}

impl Hub {
    pub fn start_recording(self: &Arc<Self>, id: &str) -> Result<(RecordingInfo, bool), HubError> {
        let view = self.session(id)?;
        let Some(session) = self.live_session(&view.record.id) else {
            return Err(StateError::Conflict(format!(
                "session {} has no terminal on this hub: nothing to record",
                view.record.name
            ))
            .into());
        };
        let workspace = self
            .workspace(&view.record.workspace_id)
            .map(|w| w.name)
            .unwrap_or_default();
        let title = format!("{workspace}/{}", view.record.name);
        let started = self.recordings().start(
            &view.record.id,
            &view.record.name,
            &title,
            &session,
            self.recording_ended_notice(),
        )?;
        self.emit(HubEvent::Sessions);
        if started.1 {
            self.emit_lifecycle(
                "record.started",
                json!({
                    "session": self.event_session(&view.record.id),
                    "recording": started.0,
                }),
            );
        }
        Ok(started)
    }

    pub fn stop_recording(&self, id: &str) -> Result<RecordingInfo, HubError> {
        let view = self.session(id)?;
        let info = self.recordings().stop(&view.record.id)?;
        self.emit(HubEvent::Sessions);
        self.emit_lifecycle(
            "record.stopped",
            json!({
                "session": self.event_session(&view.record.id),
                "recording": info,
                "reason": "stopped",
            }),
        );
        Ok(info)
    }

    pub(crate) fn recording_ended_notice(self: &Arc<Self>) -> EndNotice {
        let weak = Arc::downgrade(self);
        Arc::new(move |id: &str, file: &str| {
            if let Some(hub) = weak.upgrade() {
                hub.emit(HubEvent::Sessions);
                let recording = hub
                    .recordings()
                    .info_of(file)
                    .map_or(Value::Null, |info| json!(info));
                hub.emit_lifecycle(
                    "record.stopped",
                    json!({
                        "session": hub.event_session(id),
                        "recording": recording,
                        "reason": "ended",
                    }),
                );
            }
        })
    }

    pub(crate) fn resume_recordings(self: &Arc<Self>) {
        let notice = self.recording_ended_notice();
        let hub = Arc::clone(self);
        self.recordings()
            .resume(move |id| hub.live_session(id), &notice);
    }
}

#[derive(Debug, Clone)]
pub struct Cast {
    pub header: Value,
    pub events: Vec<(f64, String, String)>,
}

impl Cast {
    pub fn output(&self) -> String {
        self.events
            .iter()
            .filter(|e| e.1 == "o")
            .map(|e| e.2.as_str())
            .collect()
    }
}

pub fn parse_cast(text: &str) -> Result<Cast, String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let header: Value = serde_json::from_str(lines.next().ok_or("empty recording")?)
        .map_err(|e| format!("header: {e}"))?;
    if header["version"] != 2 {
        return Err(format!("not asciinema v2: version {}", header["version"]));
    }
    for key in ["width", "height"] {
        if header[key].as_u64().is_none() {
            return Err(format!("header has no {key}"));
        }
    }
    let mut events = Vec::new();
    for (n, line) in lines.enumerate() {
        let (t, code, data): (f64, String, String) =
            serde_json::from_str(line).map_err(|e| format!("event {}: {e}", n + 1))?;
        events.push((t, code, data));
    }
    Ok(Cast { header, events })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_parse_and_round_trip() {
        assert_eq!(parse_size("65536").unwrap(), 65536);
        assert_eq!(parse_size("64KiB").unwrap(), 64 * 1024);
        assert_eq!(parse_size("64 mb").unwrap(), 64 << 20);
        assert_eq!(parse_size("1G").unwrap(), 1 << 30);
        for bad in ["", "MiB", "12xb", "-1", "1.5MiB", "99999999999999TiB"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        for bytes in [65536, 64 << 20, 3 << 30, 1 << 40, 100_000] {
            assert_eq!(parse_size(&format_size(bytes)).unwrap(), bytes);
        }
        assert_eq!(format_size(64 << 20), "64MiB");
        assert_eq!(format_size(100_000), "100000");
    }

    #[test]
    fn limits_change_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let recordings = Recordings::new(dir.path(), RecordLimits::default());
        let tighter = RecordLimits {
            max_file_bytes: MIN_PART_BYTES,
            max_total_bytes: 4 * MIN_PART_BYTES,
        };
        recordings.set_limits(tighter);
        assert_eq!(recordings.limits(), tighter);
    }

    #[test]
    fn split_utf8_sequences_are_joined_and_invalid_bytes_replaced() {
        let mut pending = Vec::new();
        let euro = "\u{20ac}".as_bytes();
        assert_eq!(take_text(&mut pending, &[b'a', euro[0]]), "a");
        assert_eq!(pending, vec![euro[0]]);
        assert_eq!(take_text(&mut pending, &euro[1..]), "\u{20ac}");
        assert!(pending.is_empty());
        assert_eq!(take_text(&mut pending, b"x\xffy"), "x\u{FFFD}y");
    }

    #[test]
    fn files_are_named_for_their_session() {
        assert_eq!(file_label("shell1", "abc"), "shell1");
        assert_eq!(file_label("fix: the ../bug!", "abc"), "fix-the-bug");
        assert_eq!(file_label("...", "0123456789abcdef"), "0123456789ab");
        assert!(valid_name(&part_file(&file_label("a b/c", "x"), 2)));
        assert_eq!(file_label(&"x".repeat(100), "id").len(), 48);
    }

    fn spawn_worker(
        path: &Path,
    ) -> (
        broadcast::Sender<SessionEvent>,
        Arc<Control>,
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<()>,
    ) {
        let entry = ActiveEntry {
            session_id: "s".into(),
            file: "x.cast".into(),
            base: "x".into(),
            part: 1,
            started_ms: now_ms(),
            title: "t".into(),
        };
        let mut writer = CastWriter::create(path, 80, 24, &entry).unwrap();
        writer.snapshot(b"").unwrap();
        let (tx, events) = broadcast::channel(1 << 16);
        let control = Control::new();
        let worker = Worker {
            owner: Weak::new(),
            entry: Arc::new(Mutex::new(entry)),
            generation: 0,
            control: Arc::clone(&control),
            session: Weak::new(),
            mirror: Emulator::new(80, 24, 0),
            events,
            writer,
            ended: Arc::new(|_: &str, _: &str| {}),
        };
        let (done_tx, done) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            worker.run();
            let _ = done_tx.send(());
        });
        (tx, control, done, thread)
    }

    #[test]
    fn an_idle_recorder_wakes_for_output_stop_and_freeze() {
        let dir = tempfile::tempdir().unwrap();
        for control_change in [STOP, FREEZE] {
            let path = dir.path().join(format!("idle-{control_change}.cast"));
            let (tx, control, done, thread) = spawn_worker(&path);
            for n in 0..3 {
                std::thread::sleep(Duration::from_millis(50));
                let line = format!("after idle {n}\n");
                tx.send(SessionEvent::Output(axum::body::Bytes::from(line.clone())))
                    .unwrap();
                let wanted = serde_json::to_string(&line).unwrap();
                let wanted = &wanted[1..wanted.len() - 1];
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !fs::read_to_string(&path).unwrap().contains(wanted) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "{line:?} never written out"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            control.set(control_change);
            assert!(
                done.recv_timeout(Duration::from_secs(10)).is_ok(),
                "an idle recorder never saw its control change"
            );
            thread.join().unwrap();
            drop(tx);
        }
    }

    #[test]
    fn a_stop_ends_a_recording_under_sustained_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.cast");
        let (tx, control, done, thread) = spawn_worker(&path);
        let producing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let producer = {
            let producing = Arc::clone(&producing);
            std::thread::spawn(move || {
                let mut n = 0u64;
                while producing.load(Ordering::Acquire) {
                    if tx.len() < 2000 {
                        n += 1;
                        let _ = tx.send(SessionEvent::Output(axum::body::Bytes::from(format!(
                            "line {n}\n"
                        ))));
                    } else {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        control.set(STOP);
        let stopped = done.recv_timeout(Duration::from_secs(10));
        producing.store(false, Ordering::Release);
        producer.join().unwrap();
        assert!(stopped.is_ok(), "the recorder never saw its stop");
        thread.join().unwrap();
        let cast = parse_cast(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(cast.output().contains("line 1\n"));
    }

    #[test]
    fn a_prefix_fits_its_escaped_budget_and_always_makes_progress() {
        assert_eq!(fitting_prefix("abcdef", 3), "abc");
        assert_eq!(fitting_prefix("a\"b", 3), "a\"");
        assert_eq!(fitting_prefix("\u{1}\u{1}x", 7), "\u{1}");
        assert_eq!(fitting_prefix("\u{20ac}\u{20ac}", 4), "\u{20ac}");
        assert_eq!(fitting_prefix("\u{1}x", 0), "\u{1}", "never empty");
        assert_eq!(fitting_prefix("short", 100), "short");
        let text = "\u{1}".repeat(1000);
        let cut = fitting_prefix(&text, 600);
        assert!(serde_json::to_string(cut).unwrap().len() <= 602);
    }

    fn parts_of(recordings: &Recordings) -> Vec<RecordingInfo> {
        let number = |name: &str| {
            name.strip_suffix(".cast")
                .and_then(|stem| stem.rsplit_once(".part"))
                .and_then(|(_, n)| n.parse::<u32>().ok())
                .unwrap_or(1)
        };
        let mut parts = recordings.list().unwrap();
        parts.sort_by_key(|p| number(&p.name));
        parts
    }

    fn read_parts(recordings: &Recordings) -> Option<Vec<(RecordingInfo, Cast)>> {
        parts_of(recordings)
            .into_iter()
            .map(|info| {
                let text = fs::read_to_string(recordings.path_of(&info.name).ok()?).ok()?;
                if !text.ends_with('\n') {
                    return None;
                }
                let cast = parse_cast(&text).ok()?;
                (!cast.events.is_empty()).then_some((info, cast))
            })
            .collect()
    }

    fn recorded(parts: &[(RecordingInfo, Cast)]) -> String {
        parts
            .iter()
            .flat_map(|(_, cast)| &cast.events[1..])
            .filter(|e| e.1 == "o")
            .map(|e| e.2.as_str())
            .collect()
    }

    fn wait_recorded(recordings: &Recordings, want: &str) -> Vec<(RecordingInfo, Cast)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(parts) = read_parts(recordings) {
                let got = recorded(&parts);
                if got == want {
                    return parts;
                }
                assert!(
                    want.starts_with(&got),
                    "recorded output is not a prefix of what was fed ({} of {} bytes)",
                    got.len(),
                    want.len()
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the recording never caught up with {} bytes",
                want.len()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn screen_at_end(cast: &Cast, opening_only: bool) -> crate::vt::ScreenText {
        let size = |key: &str| u16::try_from(cast.header[key].as_u64().unwrap()).unwrap();
        let mut term = Emulator::new(size("width"), size("height"), 0);
        let events = if opening_only {
            &cast.events[..1]
        } else {
            &cast.events[..]
        };
        for (_, code, data) in events {
            match code.as_str() {
                "o" => term.process(data.as_bytes()),
                "r" => {
                    let (cols, rows) = data.split_once('x').unwrap();
                    term.resize(cols.parse().unwrap(), rows.parse().unwrap());
                }
                _ => {}
            }
        }
        term.text(crate::vt::TextSource::Visible)
    }

    fn assert_parts_hold(parts: &[(RecordingInfo, Cast)], limits: RecordLimits, exit: &str) {
        let base = base_of(&parts[0].0.name).to_owned();
        let numbers: Vec<u32> = parts.iter().map(|(p, _)| p.part).collect();
        let expected: Vec<u32> = (1..=u32::try_from(parts.len()).unwrap()).collect();
        assert_eq!(numbers, expected);
        for (n, (info, cast)) in parts.iter().enumerate() {
            assert_eq!(base_of(&info.name), base, "{info:?}");
            assert!(info.size <= limits.max_file_bytes, "{info:?}");
            assert!(
                cast.events.windows(2).all(|w| w[0].0 <= w[1].0),
                "{}: times go back",
                info.name
            );
            let opening = &cast.events[0];
            assert_eq!((opening.0, opening.1.as_str()), (0.0, "o"), "{}", info.name);
            let markers: Vec<&str> = cast
                .events
                .iter()
                .filter(|e| e.1 == "m")
                .map(|e| e.2.as_str())
                .collect();
            let label = match parts.get(n + 1) {
                Some((next, _)) => format!("continued in {}", next.name),
                None => exit.to_owned(),
            };
            assert_eq!(markers, vec![label.as_str()], "{}", info.name);
            if let Some((_, next)) = parts.get(n + 1) {
                assert_eq!(
                    screen_at_end(cast, false),
                    screen_at_end(next, true),
                    "{} does not open where {} ended",
                    parts[n + 1].0.name,
                    info.name
                );
            }
        }
    }

    fn silent_session() -> Arc<PtySession> {
        PtySession::spawn(
            crate::pty::SpawnSpec {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "stty -echo; read go; exit 7".into(),
                ],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                env_remove: Vec::new(),
                cols: 20,
                rows: 5,
                scrollback_lines: 0,
            },
            |_| {},
        )
        .unwrap()
    }

    fn record(
        recordings: &Arc<Recordings>,
        session: &Arc<PtySession>,
    ) -> std::sync::mpsc::Receiver<()> {
        let (ended_tx, ended) = std::sync::mpsc::channel::<()>();
        let ended_tx = Mutex::new(ended_tx);
        let notice: EndNotice = Arc::new(move |_: &str, _: &str| {
            let _ = ended_tx.lock().unwrap().send(());
        });
        recordings
            .start("s", "big", "big", session, notice)
            .unwrap();
        ended
    }

    fn exit_and_end(session: &PtySession, ended: &std::sync::mpsc::Receiver<()>) {
        session.write(b"go\r".to_vec());
        assert!(session.wait_exit(Duration::from_secs(20)));
        ended
            .recv_timeout(Duration::from_secs(20))
            .expect("the recording ends with the process");
    }

    #[cfg(unix)]
    #[test]
    fn output_bigger_than_a_part_is_cut_to_fit() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RecordLimits {
            max_file_bytes: 8 * 1024,
            max_total_bytes: 1 << 30,
        };
        let recordings = Arc::new(Recordings::new(dir.path(), limits));
        let session = silent_session();
        let ended = record(&recordings, &session);
        let mut chunks: Vec<String> = "abcdefgh"
            .chars()
            .map(|c| c.to_string().repeat(3000))
            .collect();
        chunks.extend(std::iter::repeat_n("\u{1}".repeat(2000), 3));
        let mut fed = String::new();
        let mut counts = Vec::new();
        for chunk in &chunks {
            session.ingest(axum::body::Bytes::copy_from_slice(chunk.as_bytes()));
            fed.push_str(chunk);
            counts.push(wait_recorded(&recordings, &fed).len());
        }
        exit_and_end(&session, &ended);
        let parts = wait_recorded(&recordings, &fed);
        assert_eq!(counts, vec![1, 1, 2, 2, 3, 3, 4, 4, 6, 8, 10]);
        assert_eq!(parts.len(), 10);
        assert_parts_hold(&parts, limits, "exit: 7");
        for (n, pair) in ["ab", "cd", "ef", "gh"].iter().enumerate() {
            let want: String = pair.chars().map(|c| c.to_string().repeat(3000)).collect();
            assert_eq!(recorded(&parts[n..=n]), want, "part {}", n + 1);
        }
        for (n, pair) in parts[4..].chunks(2).enumerate() {
            assert_eq!(recorded(pair), chunks[8 + n], "control chunk {n}");
            let (head, _) = &pair[0];
            assert!(
                head.size + 1 + EVENT_OVERHEAD + END_RESERVE + 64 >= limits.max_file_bytes,
                "{head:?}"
            );
            let tail = recorded(&pair[1..]);
            assert!(!tail.is_empty() && tail.len() < 1000, "{}", tail.len());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_backlog_goes_on_across_parts_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RecordLimits {
            max_file_bytes: 8 * 1024,
            max_total_bytes: 1 << 30,
        };
        let recordings = Arc::new(Recordings::new(dir.path(), limits));
        let session = silent_session();
        let ended = record(&recordings, &session);
        let fed: String = (1..=40_000).map(|n| format!("{n}\r\n")).collect();
        for chunk in fed.as_bytes().chunks(1000) {
            session.ingest(axum::body::Bytes::copy_from_slice(chunk));
        }
        exit_and_end(&session, &ended);
        let parts = wait_recorded(&recordings, &fed);
        assert!(parts.len() > 20, "{}", parts.len());
        assert_parts_hold(&parts, limits, "exit: 7");
        let all = recorded(&parts);
        let lines: Vec<&str> = all.split("\r\n").collect();
        assert_eq!(lines.len(), 40_001);
        assert!(
            lines[..40_000]
                .iter()
                .enumerate()
                .all(|(n, l)| *l == (n + 1).to_string())
        );
    }

    #[test]
    fn parts_share_their_base() {
        assert_eq!(base_of("a-1Z.cast"), "a-1Z");
        assert_eq!(base_of("a-1Z.part12.cast"), "a-1Z");
        assert_eq!(base_of(&part_file("x", 3)), "x");
        assert_eq!(base_of("a.partx.cast"), "a.partx");
    }

    #[test]
    fn names_are_plain_cast_files() {
        assert!(valid_name("abc-20261103T101010123Z.cast"));
        assert!(valid_name("abc-1.part2.cast"));
        for bad in ["../x.cast", "x/y.cast", ".cast", "x.txt", "a..b.cast", ""] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn a_reopened_file_continues_after_its_last_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.cast");
        let entry = ActiveEntry {
            session_id: "s".into(),
            file: "x.cast".into(),
            base: "x".into(),
            part: 1,
            started_ms: now_ms() + 60_000,
            title: "t".into(),
        };
        let mut writer = CastWriter::create(&path, 80, 24, &entry).unwrap();
        writer.last = 5.5;
        writer.output(b"one").unwrap();
        writer.finish().unwrap();
        drop(writer);
        let mut again = CastWriter::append(&path, entry.started_ms).unwrap();
        assert!((again.last - 5.5).abs() < f64::EPSILON);
        again.resize(100, 30).unwrap();
        again.output(b"two").unwrap();
        again.finish().unwrap();
        let cast = parse_cast(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cast.header["width"], 80);
        assert_eq!(cast.output(), "onetwo");
        assert!(cast.events.windows(2).all(|w| w[0].0 <= w[1].0));
        assert!(cast.events.iter().any(|e| e.1 == "r" && e.2 == "100x30"));
    }
}
