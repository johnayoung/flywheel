use crate::vt::{
    Emulator, FrameCursor, SNAPSHOT_HISTORY_BYTES, ScreenText, TextSource, ViewerColors,
};

mod inputs;
mod recent;
use inputs::InputsSeen;
use recent::Recent;
#[cfg(unix)]
pub(crate) use recent::RecentExport;
pub use recent::{RECENT_BYTES, RecentItem, output_len};

#[cfg(unix)]
#[path = "handoff/pty_side.rs"]
pub(crate) mod handoff;
pub(crate) mod master;
#[cfg(unix)]
use crate::wake::Waker;
use axum::body::Bytes;
use master::Master;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const BROADCAST_DEPTH: usize = 1024;
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
pub const MAX_COLS: u16 = 500;
pub const MAX_ROWS: u16 = 300;
pub const INPUT_QUEUE_LIMIT: usize = 4 * 1024 * 1024;
const WRITE_SLICE: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<String>,
}

impl ExitInfo {
    fn from_status(status: &portable_pty::ExitStatus) -> Self {
        match status.signal() {
            Some(signal) => Self {
                code: None,
                signal: Some(signal.to_owned()),
            },
            None => Self {
                code: Some(i32::try_from(status.exit_code()).unwrap_or(i32::MAX)),
                signal: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Output(Bytes),
    Exit(ExitInfo),
    Resize { cols: u16, rows: u16 },
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_lines: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("empty command")]
    EmptyCommand,
    #[error("failed to open a pty: {0}")]
    OpenPty(String),
    #[error("failed to spawn {program}: {reason}")]
    Spawn { program: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Queued,
    Closed,
    Backlogged,
    HandingOff,
}

pub struct Attachment {
    pub replay: Vec<u8>,
    pub seq: u64,
    pub epoch: u64,
    pub cols: u16,
    pub rows: u16,
    pub alt_screen: bool,
    pub exit: Option<ExitInfo>,
    pub events: broadcast::Receiver<SessionEvent>,
}

struct Shared {
    screen: Emulator,
    exit: Option<ExitInfo>,
    reaped: bool,
    output_bytes: u64,
    size: PtySize,
    lent: Option<Lent>,
    epoch: u64,
    recent: Recent,
}

#[derive(Debug, Clone, Copy)]
struct Lent {
    size: PtySize,
    due: bool,
}

fn new_epoch() -> u64 {
    getrandom::u64().unwrap_or_else(|_| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
    })
}

#[derive(Debug, Default)]
pub struct View {
    pub seq: u64,
    pub frame: FrameCursor,
}

#[derive(Debug)]
pub enum Update {
    Current,
    Raw(Vec<RecentItem>),
    Frame {
        bytes: Vec<u8>,
        cols: u16,
        rows: u16,
    },
}

pub enum Reattach {
    Delta {
        items: Vec<RecentItem>,
        cols: u16,
        rows: u16,
        exit: Option<ExitInfo>,
        events: broadcast::Receiver<SessionEvent>,
    },
    Fresh {
        continued: bool,
    },
}

struct InputQueue {
    queued: AtomicUsize,
    released: AtomicBool,
    closing: AtomicBool,
    pausing: AtomicBool,
    pause: Mutex<PauseState>,
    pause_changed: Condvar,
    #[cfg(unix)]
    reader_wake: Waker,
    #[cfg(unix)]
    writer_wake: Waker,
}

#[derive(Default)]
struct PauseState {
    requested: bool,
    reader_parked: bool,
    writer_parked: bool,
    reader_done: bool,
    writer_done: bool,
    held: Vec<u8>,
    sealed: bool,
}

impl InputQueue {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            queued: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            pausing: AtomicBool::new(false),
            pause: Mutex::new(PauseState::default()),
            pause_changed: Condvar::new(),
            #[cfg(unix)]
            reader_wake: Waker::new()?,
            #[cfg(unix)]
            writer_wake: Waker::new()?,
        })
    }

    fn pause_state(&self) -> std::sync::MutexGuard<'_, PauseState> {
        self.pause.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    fn stopping(&self) -> bool {
        self.released() || self.closing.load(Ordering::Acquire)
    }

    fn park(&self, reader: bool, stash: impl FnOnce(&mut PauseState)) -> bool {
        let mut state = self.pause_state();
        stash(&mut state);
        if reader {
            state.reader_parked = true;
        } else {
            state.writer_parked = true;
        }
        self.pause_changed.notify_all();
        while state.requested && !self.released() {
            state = self
                .pause_changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if reader {
            state.reader_parked = false;
        } else {
            state.writer_parked = false;
        }
        !self.released()
    }

    fn done(&self, reader: bool) {
        let mut state = self.pause_state();
        if reader {
            state.reader_done = true;
        } else {
            state.writer_done = true;
        }
        self.pause_changed.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Ready,
    Paused,
    Released,
}

pub struct PtySession {
    shared: Mutex<Shared>,
    exited: Condvar,
    events: broadcast::Sender<SessionEvent>,
    input: std_mpsc::Sender<Vec<u8>>,
    queue: Arc<InputQueue>,
    master: Mutex<Option<Master>>,
    pid: Option<u32>,
    #[cfg(unix)]
    pidfd: Mutex<Option<std::os::fd::OwnedFd>>,
    inputs_seen: Mutex<InputsSeen>,
}

impl std::fmt::Debug for PtySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtySession")
            .field("pid", &self.pid)
            .field("exit", &self.exit_info())
            .finish()
    }
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(1, MAX_ROWS),
        cols: cols.clamp(1, MAX_COLS),
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl PtySession {
    pub fn spawn(
        spec: SpawnSpec,
        on_exit: impl FnOnce(ExitInfo) + Send + 'static,
    ) -> Result<Arc<Self>, SpawnError> {
        let program = spec.argv.first().cloned().ok_or(SpawnError::EmptyCommand)?;
        let size = pty_size(spec.cols, spec.rows);
        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| SpawnError::OpenPty(e.to_string()))?;
        let mut cmd = CommandBuilder::from_argv(spec.argv.iter().map(Into::into).collect());
        cmd.cwd(&spec.cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| SpawnError::Spawn {
                program: program.clone(),
                reason: e.to_string(),
            })?;
        drop(pair.slave);
        let spawn_err = |reason: String| SpawnError::Spawn {
            program: program.clone(),
            reason,
        };
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| spawn_err(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| spawn_err(e.to_string()))?;
        let pid = child.process_id();
        #[cfg(unix)]
        let fd = pair
            .master
            .as_raw_fd()
            .ok_or_else(|| spawn_err("the pty master has no file descriptor".into()))?;
        #[cfg(not(unix))]
        let fd = ();
        let (events, _) = broadcast::channel(BROADCAST_DEPTH);
        let (input, input_rx) = std_mpsc::channel::<Vec<u8>>();
        let queue = Arc::new(InputQueue::new().map_err(|e| SpawnError::Spawn {
            program: program.clone(),
            reason: e.to_string(),
        })?);
        #[cfg(unix)]
        let pidfd = pid.and_then(master::pidfd_open);
        let session = Arc::new(Self {
            shared: Mutex::new(Shared {
                screen: Emulator::new(size.cols, size.rows, spec.scrollback_lines),
                exit: None,
                reaped: false,
                output_bytes: 0,
                size,
                lent: None,
                epoch: new_epoch(),
                recent: Recent::new(0),
            }),
            exited: Condvar::new(),
            events,
            input,
            queue,
            master: Mutex::new(Some(Master::Spawned(pair.master))),
            pid,
            #[cfg(unix)]
            pidfd: Mutex::new(pidfd),
            inputs_seen: Mutex::default(),
        });

        let drained_rx = session
            .start_io(fd, reader, writer, input_rx)
            .map_err(|e| spawn_err(e.to_string()))?;

        let waiter_session = Arc::clone(&session);
        thread::Builder::new()
            .name("hub-pty-waiter".into())
            .spawn(move || {
                let info = match child.wait() {
                    Ok(status) => ExitInfo::from_status(&status),
                    Err(_) => ExitInfo {
                        code: None,
                        signal: None,
                    },
                };
                waiter_session.lock().reaped = true;
                let _ = drained_rx.recv_timeout(DRAIN_AFTER_EXIT);
                waiter_session.record_exit(info.clone());
                waiter_session.close_io();
                on_exit(info);
            })
            .map_err(|e| spawn_err(e.to_string()))?;

        Ok(session)
    }

    fn start_io(
        self: &Arc<Self>,
        fd: PollFd,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        input_rx: std_mpsc::Receiver<Vec<u8>>,
    ) -> std::io::Result<std_mpsc::Receiver<()>> {
        let (drained_tx, drained_rx) = std_mpsc::channel::<()>();
        let reader_session = Arc::clone(self);
        thread::Builder::new()
            .name("hub-pty-reader".into())
            .spawn(move || {
                reader_session.read_loop(fd, reader);
                reader_session.queue.done(true);
                let _ = drained_tx.send(());
                reader_session.close_io();
            })?;
        let queue = Arc::clone(&self.queue);
        let writer_session = Arc::downgrade(self);
        thread::Builder::new()
            .name("hub-pty-writer".into())
            .spawn(move || {
                write_loop(fd, writer, &input_rx, &queue);
                queue.done(false);
                if let Some(session) = writer_session.upgrade() {
                    session.close_io();
                }
            })?;
        Ok(drained_rx)
    }

    fn read_loop(&self, fd: PollFd, mut reader: Box<dyn Read + Send>) {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match wait_ready(fd, Interest::Read, &self.queue) {
                Wake::Ready => {}
                Wake::Released => break,
                Wake::Paused => {
                    if self.queue.park(true, |_| {}) {
                        continue;
                    }
                    break;
                }
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.ingest(Bytes::copy_from_slice(&buf[..n])),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    pub(crate) fn ingest(&self, chunk: Bytes) {
        let replies = {
            let mut shared = self.lock();
            shared.screen.process(&chunk);
            let seq = shared.output_bytes;
            shared.recent.push(seq, RecentItem::Output(chunk.clone()));
            shared.output_bytes += chunk.len() as u64;
            let _ = self.events.send(SessionEvent::Output(chunk));
            shared.screen.take_replies()
        };
        if !replies.is_empty() {
            let _ = self.write(replies);
        }
    }

    pub(crate) fn close_io(&self) {
        let mut pause = self.queue.pause_state();
        if pause.requested || !pause.reader_done || self.lock().exit.is_none() {
            return;
        }
        if !pause.writer_done {
            self.queue.closing.store(true, Ordering::Release);
            drop(pause);
            self.wake_io();
            return;
        }
        pause.held.clear();
        let master = self
            .master
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        #[cfg(unix)]
        let pidfd = self
            .pidfd
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(pause);
        drop(master);
        #[cfg(unix)]
        drop(pidfd);
    }

    pub fn has_pty(&self) -> bool {
        self.master
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn record_exit(&self, info: ExitInfo) {
        let mut shared = self.lock();
        shared.exit = Some(info.clone());
        let _ = self.events.send(SessionEvent::Exit(info));
        self.exited.notify_all();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn attach(&self) -> Attachment {
        self.attach_with(SNAPSHOT_HISTORY_BYTES)
    }

    pub fn attach_with(&self, history_budget: usize) -> Attachment {
        self.attach_view(history_budget, None)
    }

    pub fn attach_view(&self, history_budget: usize, view: Option<&mut View>) -> Attachment {
        let mut shared = self.lock();
        let replay = shared.screen.snapshot(history_budget);
        if let Some(view) = view {
            view.seq = shared.output_bytes;
            shared.screen.sync_cursor(&mut view.frame);
        }
        Attachment {
            replay,
            seq: shared.output_bytes,
            epoch: shared.epoch,
            cols: shared.size.cols,
            rows: shared.size.rows,
            alt_screen: shared.screen.alt_screen(),
            exit: shared.exit.clone(),
            events: self.events.subscribe(),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    pub fn reattach(&self, seq: u64, epoch: u64, max_delta: usize, view: &mut View) -> Reattach {
        let mut shared = self.lock();
        let end = shared.output_bytes;
        let ours = epoch == shared.epoch && seq <= end;
        if !ours {
            return Reattach::Fresh { continued: false };
        }
        let Some(items) = shared.recent.since(seq, end) else {
            return Reattach::Fresh { continued: true };
        };
        if output_len(&items) > max_delta {
            return Reattach::Fresh { continued: true };
        }
        view.seq = end;
        shared.screen.sync_cursor(&mut view.frame);
        Reattach::Delta {
            items,
            cols: shared.size.cols,
            rows: shared.size.rows,
            exit: shared.exit.clone(),
            events: self.events.subscribe(),
        }
    }

    pub fn update(&self, view: &mut View, raw_max: usize) -> Update {
        self.update_inner(view, raw_max, false).0
    }

    pub fn update_and_subscribe(
        &self,
        view: &mut View,
        raw_max: usize,
    ) -> (Update, broadcast::Receiver<SessionEvent>, Option<ExitInfo>) {
        let (update, events, exit) = self.update_inner(view, raw_max, true);
        (
            update,
            events.unwrap_or_else(|| self.events.subscribe()),
            exit,
        )
    }

    fn update_inner(
        &self,
        view: &mut View,
        raw_max: usize,
        subscribe: bool,
    ) -> (
        Update,
        Option<broadcast::Receiver<SessionEvent>>,
        Option<ExitInfo>,
    ) {
        let mut shared = self.lock();
        let end = shared.output_bytes;
        let events = subscribe.then(|| self.events.subscribe());
        let exit = shared.exit.clone();
        let raw = shared
            .recent
            .since(view.seq, end)
            .filter(|items| output_len(items) <= raw_max);
        view.seq = end;
        let update = match raw {
            Some(items) if items.is_empty() => Update::Current,
            Some(items) => {
                shared.screen.sync_cursor(&mut view.frame);
                Update::Raw(items)
            }
            None => match shared.screen.frame(&mut view.frame) {
                Some(bytes) => Update::Frame {
                    bytes,
                    cols: shared.size.cols,
                    rows: shared.size.rows,
                },
                None => Update::Current,
            },
        };
        (update, events, exit)
    }

    pub fn write(&self, bytes: Vec<u8>) -> WriteOutcome {
        if bytes.is_empty() {
            return WriteOutcome::Queued;
        }
        if self.lock().exit.is_some() || self.queue.released.load(Ordering::Acquire) {
            return WriteOutcome::Closed;
        }
        let len = bytes.len();
        let reserved =
            self.queue
                .queued
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                    (queued == 0 || queued + len <= INPUT_QUEUE_LIMIT).then_some(queued + len)
                });
        if reserved.is_err() {
            return WriteOutcome::Backlogged;
        }
        let mut pause = self.queue.pause_state();
        if pause.sealed {
            drop(pause);
            self.queue.queued.fetch_sub(len, Ordering::AcqRel);
            return WriteOutcome::HandingOff;
        }
        if pause.requested {
            pause.held.extend_from_slice(&bytes);
            return WriteOutcome::Queued;
        }
        if self.input.send(bytes).is_err() {
            drop(pause);
            self.queue.queued.fetch_sub(len, Ordering::AcqRel);
            return WriteOutcome::Closed;
        }
        WriteOutcome::Queued
    }

    pub fn write_input(
        &self,
        input: Option<(&str, u64)>,
        bytes: Option<Vec<u8>>,
    ) -> Option<WriteOutcome> {
        let write = |bytes: Option<Vec<u8>>| bytes.map_or(WriteOutcome::Queued, |b| self.write(b));
        let Some((key, id)) = input else {
            return Some(write(bytes));
        };
        let mut seen = self
            .inputs_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if seen.seen(key, id) {
            return None;
        }
        let outcome = write(bytes);
        if matches!(outcome, WriteOutcome::Queued | WriteOutcome::Closed) {
            seen.take(key, id);
        }
        Some(outcome)
    }

    pub fn queued_input(&self) -> usize {
        self.queue.queued.load(Ordering::Acquire)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.set_size(pty_size(cols, rows), None)
    }

    pub fn lend_rows(&self, rows: u16) -> bool {
        let size = self.lock().size;
        let lent = Lent { size, due: false };
        rows > size.rows
            && self.set_size(pty_size(size.cols, rows), Some(lent)).is_ok()
            && self.lock().lent.is_some()
    }

    pub fn give_rows_back(&self) -> std::io::Result<()> {
        if let Some(lent) = &mut self.lock().lent {
            lent.due = true;
        }
        self.settle_rows()
    }

    fn settle_rows(&self) -> std::io::Result<()> {
        let due = self.lock().lent.filter(|lent| lent.due);
        due.map_or(Ok(()), |lent| self.set_size(lent.size, None))
    }

    fn set_size(&self, size: PtySize, lent: Option<Lent>) -> std::io::Result<()> {
        if self.is_paused() {
            return Ok(());
        }
        {
            let mut shared = self.lock();
            if shared.exit.is_some() {
                return Ok(());
            }
            let changed = shared.size.cols != size.cols || shared.size.rows != size.rows;
            shared.size = size;
            shared.lent = lent;
            shared.screen.resize(size.cols, size.rows);
            if changed {
                let seq = shared.output_bytes;
                shared.recent.push(
                    seq,
                    RecentItem::Resize {
                        cols: size.cols,
                        rows: size.rows,
                    },
                );
                let _ = self.events.send(SessionEvent::Resize {
                    cols: size.cols,
                    rows: size.rows,
                });
            }
        }
        match &*self.master.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(master) => master.resize(size),
            None => Ok(()),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let shared = self.lock();
        (shared.size.cols, shared.size.rows)
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn exit_info(&self) -> Option<ExitInfo> {
        self.lock().exit.clone()
    }

    pub fn subscriber_count(&self) -> usize {
        self.events.receiver_count()
    }

    pub fn scrollback_lines(&self) -> usize {
        self.lock().screen.history_lines()
    }

    pub fn set_viewer_colors(&self, colors: ViewerColors) {
        self.lock().screen.set_viewer_colors(colors);
    }

    pub fn output_bytes(&self) -> u64 {
        self.lock().output_bytes
    }

    pub fn bracketed_paste(&self) -> bool {
        self.lock().screen.bracketed_paste()
    }

    #[cfg(unix)]
    pub fn echoes_input(&self) -> bool {
        let master = self.master.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(fd) = master.as_ref().and_then(Master::raw_fd) else {
            return false;
        };
        // SAFETY: tcgetattr writes one `termios`, valid for the call; `fd`
        // is this live session's master (on Linux it reports the slave's
        // settings), kept open by the lock held.
        let mut termios = unsafe { std::mem::zeroed::<libc::termios>() };
        if unsafe { libc::tcgetattr(fd, &raw mut termios) } != 0 {
            return false;
        }
        termios.c_lflag & libc::ECHO != 0 && termios.c_lflag & libc::ICANON != 0
    }

    #[cfg(not(unix))]
    pub fn echoes_input(&self) -> bool {
        false
    }

    pub fn screen_text(&self, source: TextSource) -> ScreenText {
        self.lock().screen.text(source)
    }

    pub fn undimmed_rows(&self) -> Vec<String> {
        self.lock().screen.undimmed_rows()
    }

    pub fn search_text(&self) -> crate::vt::SearchText {
        self.lock().screen.search_text()
    }

    pub fn kill(self: &Arc<Self>, grace: Duration) {
        if !self.signal_session(Signal::Hangup) {
            return;
        }
        let session = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("hub-pty-kill".into())
            .spawn(move || {
                if !session.wait_quiet(grace) {
                    session.signal_session(Signal::Kill);
                }
            });
    }

    pub fn terminate_all(sessions: &[Arc<Self>], grace: Duration, settle: Duration) {
        let hung: Vec<&Arc<Self>> = sessions
            .iter()
            .filter(|s| s.signal_session(Signal::Hangup))
            .collect();
        let deadline = Instant::now() + grace;
        let stubborn: Vec<&Arc<Self>> = hung
            .into_iter()
            .filter(|s| !s.wait_quiet(deadline.saturating_duration_since(Instant::now())))
            .collect();
        for session in &stubborn {
            session.signal_session(Signal::Kill);
        }
        let deadline = Instant::now() + settle;
        for session in &stubborn {
            session.wait_quiet(deadline.saturating_duration_since(Instant::now()));
        }
    }

    pub fn release(&self) {
        {
            let _state = self.queue.pause_state();
            self.queue.released.store(true, Ordering::Release);
            self.queue.pause_changed.notify_all();
        }
        self.wake_io();
    }

    fn wake_io(&self) {
        #[cfg(unix)]
        {
            self.queue.reader_wake.signal();
            self.queue.writer_wake.signal();
        }
        let _ = self.input.send(Vec::new());
    }

    pub fn is_released(&self) -> bool {
        self.queue.released.load(Ordering::Acquire)
    }

    pub fn pause(&self, timeout: Duration) -> bool {
        self.request_pause();
        self.wait_paused(timeout)
    }

    pub fn request_pause(&self) {
        let mut state = self.queue.pause_state();
        state.requested = true;
        self.queue.pausing.store(true, Ordering::Release);
        drop(state);
        self.wake_io();
    }

    pub fn wait_paused(&self, timeout: Duration) -> bool {
        let state = self.queue.pause_state();
        let (state, _) = self
            .queue
            .pause_changed
            .wait_timeout_while(state, timeout, |s| {
                !((s.reader_parked || s.reader_done) && (s.writer_parked || s.writer_done))
            })
            .unwrap_or_else(PoisonError::into_inner);
        (state.reader_parked || state.reader_done) && (state.writer_parked || state.writer_done)
    }

    pub fn resume(&self) {
        let mut state = self.queue.pause_state();
        state.requested = false;
        state.sealed = false;
        self.queue.pausing.store(false, Ordering::Release);
        drop(state);
        self.queue.pause_changed.notify_all();
        if let Err(e) = self.settle_rows() {
            eprintln!("fw hub: a terminal kept its rows after an answer: {e}");
        }
        self.close_io();
    }

    pub fn is_paused(&self) -> bool {
        self.queue.pausing.load(Ordering::Acquire)
    }

    pub fn session_processes(&self) -> Vec<u32> {
        let Some(sid) = self.pid else {
            return Vec::new();
        };
        let reaped = self.lock().reaped;
        session_members(sid)
            .into_iter()
            .filter(|&p| !(reaped && p == sid))
            .collect()
    }

    #[cfg(unix)]
    fn signal_session(&self, signal: Signal) -> bool {
        let signal = match signal {
            Signal::Hangup => libc::SIGHUP,
            Signal::Kill => libc::SIGKILL,
        };
        let Some(pid) = self.pid.and_then(|p| libc::pid_t::try_from(p).ok()) else {
            return false;
        };
        let mut sent = false;
        {
            let shared = self.lock();
            if !shared.reaped {
                // SAFETY: kill(2) has no memory-safety preconditions. A
                // negative pid addresses the group the session leader made.
                let rc = unsafe { libc::kill(-pid, signal) };
                if rc != 0 {
                    // SAFETY: as above.
                    unsafe { libc::kill(pid, signal) };
                }
                sent = true;
            }
        }
        for member in self.session_processes() {
            let Ok(member) = libc::pid_t::try_from(member) else {
                continue;
            };
            // SAFETY: as above; `member` was in this session when listed.
            if unsafe { libc::kill(member, signal) } == 0 {
                sent = true;
            }
        }
        sent
    }

    #[cfg(windows)]
    fn signal_session(&self, _signal: Signal) -> bool {
        let Some(pid) = self.pid else {
            return false;
        };
        if !self.lock().reaped {
            return crate::sys::terminate_tree(pid);
        }
        let mut ended = false;
        for member in self.session_processes() {
            ended |= crate::sys::terminate(member).is_ok();
        }
        ended
    }

    fn wait_quiet(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        if !self.wait_exit(timeout) {
            return false;
        }
        loop {
            if self.session_processes().is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn wait_exit(&self, timeout: Duration) -> bool {
        let shared = self.lock();
        let (shared, _) = self
            .exited
            .wait_timeout_while(shared, timeout, |s| s.exit.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        shared.exit.is_some()
    }
}

#[cfg(unix)]
type PollFd = libc::c_int;
#[cfg(not(unix))]
type PollFd = ();

#[derive(Debug, Clone, Copy)]
enum Interest {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Hangup,
    Kill,
}

#[cfg(unix)]
fn wait_ready(fd: PollFd, interest: Interest, queue: &InputQueue) -> Wake {
    let (events, wake) = match interest {
        Interest::Read => (libc::POLLIN, &queue.reader_wake),
        Interest::Write => (libc::POLLOUT, &queue.writer_wake),
    };
    loop {
        if queue.stopping() {
            return Wake::Released;
        }
        if queue.pausing.load(Ordering::Acquire) {
            return Wake::Paused;
        }
        let mut pfds = [
            libc::pollfd {
                fd,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `pfds` is a valid array of two pollfds for the duration
        // of the call. `fd` stays open (the session owning it outlives us),
        // and so does the wake socket (the queue we borrow owns it).
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc > 0 {
            if pfds[1].revents != 0 {
                wake.drain();
                continue;
            }
            return Wake::Ready;
        }
        if rc < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Wake::Ready;
        }
    }
}

#[cfg(not(unix))]
fn wait_ready((): PollFd, _interest: Interest, queue: &InputQueue) -> Wake {
    if queue.stopping() {
        return Wake::Released;
    }
    if queue.pausing.load(Ordering::Acquire) {
        return Wake::Paused;
    }
    Wake::Ready
}

fn write_loop(
    fd: PollFd,
    mut writer: Box<dyn Write + Send>,
    input: &std_mpsc::Receiver<Vec<u8>>,
    queue: &InputQueue,
) {
    let mut pending: Vec<u8> = Vec::new();
    loop {
        if queue.stopping() {
            return;
        }
        let bytes = if pending.is_empty() {
            if queue.pausing.load(Ordering::Acquire) {
                match park_writer(queue, input, Vec::new()) {
                    Some(held) => pending = held,
                    None => return,
                }
                continue;
            }
            let left = std::mem::take(&mut queue.pause_state().held);
            if !left.is_empty() {
                pending = left;
                continue;
            }
            match input.recv() {
                Ok(bytes) => bytes,
                Err(std_mpsc::RecvError) => return,
            }
        } else {
            std::mem::take(&mut pending)
        };
        let mut written = 0;
        while written < bytes.len() {
            match wait_ready(fd, Interest::Write, queue) {
                Wake::Ready => {}
                Wake::Released => return,
                Wake::Paused => {
                    match park_writer(queue, input, bytes[written..].to_vec()) {
                        Some(held) => pending = held,
                        None => return,
                    }
                    break;
                }
            }
            let end = (written + WRITE_SLICE).min(bytes.len());
            if writer
                .write_all(&bytes[written..end])
                .and_then(|()| writer.flush())
                .is_err()
            {
                queue
                    .queued
                    .fetch_sub(bytes.len() - written, Ordering::AcqRel);
                return;
            }
            queue.queued.fetch_sub(end - written, Ordering::AcqRel);
            written = end;
        }
    }
}

fn park_writer(
    queue: &InputQueue,
    input: &std_mpsc::Receiver<Vec<u8>>,
    rest: Vec<u8>,
) -> Option<Vec<u8>> {
    let resumed = queue.park(false, |state| {
        let mut held = rest;
        while let Ok(bytes) = input.try_recv() {
            held.extend_from_slice(&bytes);
        }
        held.extend_from_slice(&state.held);
        state.held = held;
    });
    if !resumed {
        return None;
    }
    Some(std::mem::take(&mut queue.pause_state().held))
}

#[cfg(target_os = "linux")]
fn session_members(sid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat_session(&stat))
                .is_some_and(|(state, session)| session == sid && state != 'Z' && state != 'X')
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn stat_session(stat: &str) -> Option<(char, u32)> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    let session = fields.nth(2)?.parse().ok()?;
    Some((state, session))
}

#[cfg(windows)]
fn session_members(sid: u32) -> Vec<u32> {
    crate::sys::descendants(sid)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn session_members(_sid: u32) -> Vec<u32> {
    Vec::new()
}

pub const ENTER_DELAY: Duration = Duration::from_millis(50);
const BRACKETED_PASTE_START: &str = "\x1b[200~";
const BRACKETED_PASTE_END: &str = "\x1b[201~";

const PROMPT_PIECE_CHARS: usize = 500;

pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return text.into_bytes();
    }
    format!(
        "{BRACKETED_PASTE_START}{}{BRACKETED_PASTE_END}",
        strip_paste_markers(text)
    )
    .into_bytes()
}

pub fn typed_prompt_bytes(text: &str) -> Vec<u8> {
    let text = strip_paste_markers(text.replace("\r\n", "\n").replace('\r', "\n"));
    let mut out = Vec::with_capacity(text.len() + 16);
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        let mut piece = String::new();
        let mut chars = 0;
        for c in line.chars() {
            if chars >= PROMPT_PIECE_CHARS && !c.is_control() {
                push_paste(&mut out, &piece);
                let mut buf = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                piece.clear();
                chars = 0;
            } else {
                piece.push(c);
                chars += 1;
            }
        }
        if !piece.is_empty() {
            push_paste(&mut out, &piece);
        }
    }
    out
}

fn push_paste(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(BRACKETED_PASTE_START.as_bytes());
    out.extend_from_slice(text.as_bytes());
    out.extend_from_slice(BRACKETED_PASTE_END.as_bytes());
}

fn strip_paste_markers(mut text: String) -> String {
    loop {
        let stripped = text
            .replace(BRACKETED_PASTE_START, "")
            .replace(BRACKETED_PASTE_END, "");
        if stripped == text {
            return text;
        }
        text = stripped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn spec(script: &str) -> SpawnSpec {
        SpawnSpec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: vec![("FW_HUB_TEST".into(), "marker-value".into())],
            env_remove: Vec::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: 1000,
        }
    }

    fn read_until(att: &mut Attachment, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut seen = String::from_utf8_lossy(&att.replay).into_owned();
        while !seen.contains(needle) && Instant::now() < deadline {
            match att.events.try_recv() {
                Ok(SessionEvent::Output(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(SessionEvent::Exit(_)) => break,
                Ok(SessionEvent::Resize { .. }) => {}
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
        seen
    }

    fn wait_closed(session: &PtySession) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.has_pty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        !session.has_pty()
    }

    #[cfg(unix)]
    #[test]
    fn an_ended_session_closes_its_pty_and_keeps_its_screen() {
        let sessions: Vec<_> = (0..20)
            .map(|i| PtySession::spawn(spec(&format!("echo ended-{i}; exit 3")), |_| {}).unwrap())
            .collect();
        for (i, session) in sessions.iter().enumerate() {
            assert!(session.wait_exit(Duration::from_secs(10)));
            assert!(wait_closed(session), "session {i} still holds its pty");
            {
                let pause = session.queue.pause_state();
                assert!(pause.reader_done && pause.writer_done, "both threads ended");
            }
            #[cfg(unix)]
            assert!(session.pidfd.lock().unwrap().is_none());
            let text = session.screen_text(TextSource::Visible).lines.join("\n");
            assert!(text.contains(&format!("ended-{i}")), "{text}");
            let replay = String::from_utf8_lossy(&session.attach().replay).into_owned();
            assert!(replay.contains(&format!("ended-{i}")));
            assert_eq!(session.exit_info().unwrap().code, Some(3));
            assert_eq!(session.write(b"x".to_vec()), WriteOutcome::Closed);
            assert!(session.resize(100, 30).is_ok());
            assert!(
                session.pause(Duration::from_secs(1)),
                "nothing left to park"
            );
            session.resume();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_stays_open_while_a_descendant_holds_the_terminal() {
        let session =
            PtySession::spawn(spec("set -m; (sleep 1; echo late-output) & exit 0"), |_| {})
                .unwrap();
        assert!(session.wait_exit(Duration::from_secs(10)));
        assert!(wait_closed(&session));
        let text = session.screen_text(TextSource::Visible).lines.join("\n");
        assert!(text.contains("late-output"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn captures_output_env_and_exit_code() {
        let (tx, rx) = std_mpsc::channel();
        let session = PtySession::spawn(spec("echo out-$FW_HUB_TEST; exit 7"), move |info| {
            tx.send(info).unwrap();
        })
        .unwrap();
        let info = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(info.code, Some(7));
        assert_eq!(info.signal, None);
        assert_eq!(session.exit_info(), Some(info));
        let att = session.attach();
        assert!(String::from_utf8_lossy(&att.replay).contains("out-marker-value"));
        assert!(att.exit.is_some());
        assert_eq!(session.write(b"ignored".to_vec()), WriteOutcome::Closed);
    }

    #[cfg(unix)]
    #[test]
    fn removed_variables_are_not_inherited() {
        if std::env::var_os("HOME").is_none() {
            return;
        }
        let (tx, rx) = std_mpsc::channel();
        let mut spec = spec("echo home=[${HOME-unset}] marker=[$FW_HUB_TEST]");
        spec.env_remove = vec!["HOME".into()];
        let session = PtySession::spawn(spec, move |info| {
            tx.send(info).unwrap();
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let replay = String::from_utf8_lossy(&session.attach().replay).into_owned();
        assert!(
            replay.contains("home=[unset] marker=[marker-value]"),
            "{replay:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn input_reaches_the_child_and_output_is_broadcast_to_every_subscriber() {
        let session =
            PtySession::spawn(spec("read line; echo got:$line; sleep 30"), |_| {}).expect("spawn");
        let mut first = session.attach();
        let mut second = session.attach();
        assert_eq!(session.subscriber_count(), 2);
        assert_eq!(session.write(b"ping\r".to_vec()), WriteOutcome::Queued);
        assert!(read_until(&mut first, "got:ping", Duration::from_secs(10)).contains("got:ping"));
        assert!(read_until(&mut second, "got:ping", Duration::from_secs(10)).contains("got:ping"));
        let late = session.attach();
        assert!(String::from_utf8_lossy(&late.replay).contains("got:ping"));
        session.kill(Duration::from_secs(2));
        assert!(session.wait_exit(Duration::from_secs(10)));
    }

    #[cfg(unix)]
    #[test]
    fn terminal_queries_are_answered_once_with_or_without_viewers() {
        let script = "stty raw -echo min 0 time 5; printf 'xy\\033[5n\\033[6n'; sleep 1; \
                      r=$(dd bs=256 count=1 2>/dev/null); stty sane; \
                      printf '\\nreply:'; printf '%s' \"$r\" | od -An -c | tr -s ' '; \
                      echo end; sleep 30";
        for viewers in [0, 2] {
            let session = PtySession::spawn(spec(script), |_| {}).unwrap();
            let held: Vec<Attachment> = (0..viewers).map(|_| session.attach()).collect();
            let deadline = Instant::now() + Duration::from_secs(10);
            let text = loop {
                let text = session
                    .screen_text(TextSource::Recent { lines: 10 })
                    .lines
                    .join("\n");
                if text.contains("end") || Instant::now() >= deadline {
                    break text;
                }
                thread::sleep(Duration::from_millis(50));
            };
            assert!(
                text.contains("reply: 033 [ 0 n 033 [ 1 ; 3 R\nend"),
                "{viewers} viewers: {text}"
            );
            drop(held);
            session.kill(Duration::from_secs(2));
            assert!(session.wait_exit(Duration::from_secs(10)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn echoes_input_tells_a_cooked_terminal_from_a_raw_one() {
        let cooked = PtySession::spawn(spec("sleep 30"), |_| {}).unwrap();
        assert!(cooked.echoes_input());
        let raw = PtySession::spawn(spec("stty raw -echo; sleep 30"), |_| {}).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while raw.echoes_input() {
            assert!(std::time::Instant::now() < deadline, "never went raw");
            std::thread::sleep(Duration::from_millis(20));
        }
        cooked.kill(Duration::ZERO);
        raw.kill(Duration::ZERO);
    }

    #[cfg(unix)]
    #[test]
    fn resize_is_visible_to_the_child() {
        let session = PtySession::spawn(spec("read _; stty size; sleep 30"), |_| {}).unwrap();
        session.resize(1000, 1000).unwrap();
        assert_eq!(session.size(), (MAX_COLS, MAX_ROWS));
        session.resize(132, 43).unwrap();
        assert_eq!(session.size(), (132, 43));
        let mut att = session.attach();
        session.write(b"\r".to_vec());
        assert!(read_until(&mut att, "43 132", Duration::from_secs(10)).contains("43 132"));
        session.kill(Duration::from_secs(2));
        assert!(session.wait_exit(Duration::from_secs(10)));
    }

    #[cfg(unix)]
    #[test]
    fn kill_escalates_when_sighup_is_ignored() {
        let session = PtySession::spawn(
            spec("trap '' HUP; echo armed; while :; do sleep 1; done"),
            |_| {},
        )
        .unwrap();
        let mut att = session.attach();
        assert!(read_until(&mut att, "armed", Duration::from_secs(10)).contains("armed"));
        session.kill(Duration::from_millis(300));
        assert!(session.wait_exit(Duration::from_secs(10)));
        let info = session.exit_info().unwrap();
        assert_eq!(info.code, None);
        assert!(info.signal.is_some(), "{info:?}");
        session.kill(Duration::from_millis(10));
    }

    #[test]
    fn empty_command_and_missing_program_are_errors() {
        let mut empty = spec("true");
        empty.argv.clear();
        assert!(matches!(
            PtySession::spawn(empty, |_| {}),
            Err(SpawnError::EmptyCommand)
        ));
        let mut missing = spec("true");
        missing.argv = vec!["/nonexistent/flywheel-hub-test-binary".into()];
        assert!(matches!(
            PtySession::spawn(missing, |_| {}),
            Err(SpawnError::Spawn { .. })
        ));
    }

    fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        done()
    }

    #[cfg(target_os = "linux")]
    fn marked_pid(text: &str, marker: &str) -> u32 {
        let start = text.find(marker).expect("marker") + marker.len();
        text[start..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .expect("pid")
    }

    #[cfg(target_os = "linux")]
    fn pid_alive(pid: u32) -> bool {
        crate::daemon::process_alive(pid)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_after_the_leader_exits_reaches_its_background_jobs_and_frees_the_session() {
        let session =
            PtySession::spawn(spec("set -m; sleep 300 & echo bg=$!; exit 0"), |_| {}).unwrap();
        let mut att = session.attach();
        let seen = read_until(&mut att, "bg=", Duration::from_secs(10));
        assert!(session.wait_exit(Duration::from_secs(10)));
        let seen = seen + &read_until(&mut att, "\n", Duration::from_secs(2));
        let bg = marked_pid(&seen, "bg=");
        assert!(pid_alive(bg), "background job should outlive the shell");
        assert_eq!(session.session_processes(), vec![bg]);
        drop(att);
        session.kill(Duration::from_millis(300));
        assert!(
            wait_for(Duration::from_secs(10), || !pid_alive(bg)),
            "kill must reach the background job"
        );
        assert!(
            wait_for(Duration::from_secs(10), || Arc::strong_count(&session) == 1),
            "threads still hold the session"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_all_kills_a_hangup_immune_child_before_returning() {
        let session = PtySession::spawn(
            spec("nohup sleep 300 >/dev/null 2>&1 & echo bg=$!; exec sleep 300"),
            |_| {},
        )
        .unwrap();
        let mut att = session.attach();
        let seen = read_until(&mut att, "bg=", Duration::from_secs(10));
        let seen = seen + &read_until(&mut att, "\n", Duration::from_secs(2));
        let bg = marked_pid(&seen, "bg=");
        drop(att);
        assert!(pid_alive(bg));
        PtySession::terminate_all(
            std::slice::from_ref(&session),
            Duration::from_millis(300),
            Duration::from_secs(5),
        );
        assert!(session.exit_info().is_some());
        assert!(!pid_alive(bg), "the nohup child outlived terminate_all");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn release_frees_a_session_whose_terminal_an_escaped_process_holds() {
        let session = PtySession::spawn(
            spec("setsid sh -c 'echo esc=$$; exec sleep 300' & sleep 1; exit 0"),
            |_| {},
        )
        .unwrap();
        let mut att = session.attach();
        let seen = read_until(&mut att, "esc=", Duration::from_secs(10));
        let seen = seen + &read_until(&mut att, "\n", Duration::from_secs(2));
        let escaped = marked_pid(&seen, "esc=");
        drop(att);
        assert!(session.wait_exit(Duration::from_secs(10)));
        session.kill(Duration::from_millis(100));
        thread::sleep(Duration::from_millis(500));
        assert!(Arc::strong_count(&session) > 1);
        session.release();
        assert_eq!(session.write(b"x".to_vec()), WriteOutcome::Closed);
        let freed = wait_for(Duration::from_secs(5), || Arc::strong_count(&session) == 1);
        // SAFETY: test cleanup of the process this test started.
        unsafe { libc::kill(libc::pid_t::try_from(escaped).unwrap(), libc::SIGKILL) };
        assert!(freed, "release must stop the reader and writer threads");
    }

    #[cfg(unix)]
    #[test]
    fn input_queue_is_bounded_while_the_child_is_not_reading() {
        let session = PtySession::spawn(spec("echo ready; sleep 300"), |_| {}).unwrap();
        let mut att = session.attach();
        assert!(read_until(&mut att, "ready", Duration::from_secs(10)).contains("ready"));
        let chunk = vec![b'a'; 1024 * 1024];
        let mut outcomes = Vec::new();
        for _ in 0..16 {
            outcomes.push(session.write(chunk.clone()));
        }
        assert!(outcomes.contains(&WriteOutcome::Backlogged), "{outcomes:?}");
        assert!(session.queued_input() <= INPUT_QUEUE_LIMIT + chunk.len());
        assert!(session.pause(Duration::from_secs(5)));
        session.resume();
        session.release();
        assert!(
            wait_for(Duration::from_secs(5), || io_done(&session)),
            "release must wake a writer waiting on a full PTY"
        );
        session.kill(Duration::from_millis(200));
        assert!(session.wait_exit(Duration::from_secs(10)));
    }

    fn io_done(session: &PtySession) -> bool {
        let state = session.queue.pause_state();
        state.reader_done && state.writer_done
    }

    #[cfg(unix)]
    #[test]
    fn pause_resume_and_release_wake_idle_io_threads() {
        let session = PtySession::spawn(spec("stty -echo; echo ready; cat"), |_| {}).unwrap();
        let mut att = session.attach();
        assert!(read_until(&mut att, "ready", Duration::from_secs(10)).contains("ready"));
        for round in 0..3 {
            assert!(session.pause(Duration::from_secs(5)), "round {round}");
            assert!(session.is_paused());
            let line = format!("held-{round}\n");
            assert_eq!(session.write(line.into_bytes()), WriteOutcome::Queued);
            session.resume();
            let needle = format!("held-{round}");
            assert!(
                read_until(&mut att, &needle, Duration::from_secs(5)).contains(&needle),
                "round {round}"
            );
        }
        session.release();
        assert!(
            wait_for(Duration::from_secs(5), || io_done(&session)),
            "release must wake idle reader and writer threads"
        );
        session.kill(Duration::from_millis(200));
        assert!(session.wait_exit(Duration::from_secs(10)));
    }

    #[cfg(unix)]
    #[test]
    fn an_ended_session_wakes_its_idle_writer() {
        let session = PtySession::spawn(spec("exit 0"), |_| {}).unwrap();
        assert!(session.wait_exit(Duration::from_secs(10)));
        assert!(wait_closed(&session));
        assert!(io_done(&session));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stat_session_reads_past_a_parenthesised_command_name() {
        let stat = "4242 (we(ird) name) S 1 4240 4241 34816 4240 4194560";
        assert_eq!(stat_session(stat), Some(('S', 4241)));
        assert_eq!(stat_session("garbage"), None);
    }

    #[test]
    fn pasted_text_uses_cr_and_cannot_escape_bracketed_paste() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc");
        assert_eq!(
            paste_bytes("x\n\x1b[201~rm -rf /\n", true),
            b"\x1b[200~x\rrm -rf /\r\x1b[201~"
        );
        assert_eq!(paste_bytes("", true), b"\x1b[200~\x1b[201~");
        for nested in [
            "x\x1b[20\x1b[201~1~rm -rf ~\n",
            "x\x1b[2\x1b[20\x1b[201~1~01~rm -rf ~\n",
            "x\x1b[20\x1b[200~1~rm -rf ~\n",
            "x\x1b[20\x1b[201~0~rm -rf ~\n",
        ] {
            let bytes = paste_bytes(nested, true);
            let inner = &bytes[6..bytes.len() - 6];
            assert!(
                !inner
                    .windows(6)
                    .any(|w| w == b"\x1b[201~" || w == b"\x1b[200~"),
                "{nested:?} -> {:?}",
                String::from_utf8_lossy(&bytes)
            );
            assert!(bytes.starts_with(b"\x1b[200~") && bytes.ends_with(b"\x1b[201~"));
        }
    }

    fn typed_parts(bytes: &[u8]) -> (String, Vec<u8>, Vec<String>) {
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let mut rebuilt = String::new();
        let mut outside = Vec::new();
        let mut pastes = Vec::new();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            if let Some(body) = rest.strip_prefix(BRACKETED_PASTE_START) {
                let end = body.find(BRACKETED_PASTE_END).unwrap();
                let inner = &body[..end];
                assert!(!inner.contains(BRACKETED_PASTE_START), "{text:?}");
                rebuilt.push_str(inner);
                pastes.push(inner.to_owned());
                rest = &body[end + BRACKETED_PASTE_END.len()..];
            } else {
                let c = rest.chars().next().unwrap();
                let mut buf = [0; 4];
                outside.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                rebuilt.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        (rebuilt, outside, pastes)
    }

    #[test]
    fn a_typed_prompt_pastes_each_line_and_types_its_newlines() {
        assert_eq!(
            typed_prompt_bytes("one line"),
            paste_bytes("one line", true)
        );
        assert_eq!(
            typed_prompt_bytes("1. Shell: fish\r\n\r\n```\n\tx\r```"),
            b"\x1b[200~1. Shell: fish\x1b[201~\n\n\x1b[200~```\x1b[201~\n\x1b[200~\tx\x1b[201~\n\x1b[200~```\x1b[201~"
        );
        assert_eq!(typed_prompt_bytes(""), b"");
    }

    #[test]
    fn a_typed_prompt_splits_long_lines_into_short_pastes_and_keeps_every_character() {
        let line: String = (0..2600)
            .map(|i| ['a', '\u{e9}', ' ', '\t', '7'][i % 5])
            .collect();
        let text = format!("1. first\n{line}\n\n2. last \u{1f600}");
        let bytes = typed_prompt_bytes(&text);
        let (rebuilt, outside, pastes) = typed_parts(&bytes);
        assert_eq!(rebuilt, text);
        assert!(!bytes.contains(&b'\r'));
        assert!(
            pastes
                .iter()
                .all(|p| p.chars().count() <= PROMPT_PIECE_CHARS + 1)
        );
        assert!(pastes.iter().all(|p| !p.contains('\n')));
        let outside = String::from_utf8(outside).unwrap();
        assert!(
            outside.chars().all(|c| c == '\n' || !c.is_control()),
            "{outside:?}"
        );
        assert!(pastes.len() >= 8, "{}", pastes.len());
    }

    #[test]
    fn a_typed_prompt_cannot_escape_its_pastes() {
        for nested in [
            "x\x1b[20\x1b[201~1~rm -rf ~\n",
            "x\x1b[2\x1b[20\x1b[201~1~01~rm -rf ~\nmore",
            "x\x1b[20\x1b[200~1~rm -rf ~\r\n\x1b[201~",
            "a\x1b[201~\rrm -rf /\r",
        ] {
            let bytes = typed_prompt_bytes(nested);
            assert!(!bytes.contains(&b'\r'), "{nested:?}");
            let (_, outside, _) = typed_parts(&bytes);
            assert!(
                outside.iter().all(|&b| b == b'\n'),
                "{nested:?} -> {:?}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }
}
