use super::master::Master;
use super::{
    BROADCAST_DEPTH, DRAIN_AFTER_EXIT, Emulator, ExitInfo, InputQueue, InputsSeen, Lent,
    PtySession, Recent, RecentExport, Shared, new_epoch, pty_size,
};

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::Ordering;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;
use tokio::sync::broadcast;

const EXIT_POLL: Duration = Duration::from_millis(250);

pub(crate) use crate::daemon::process_alive;

fn wait_leader_exit(pidfd: Option<RawFd>, pid: Option<u32>) {
    if let Some(fd) = pidfd {
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd for the call; the session owning the
            // pidfd outlives this thread's use of it.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, 1000) };
            if rc > 0 {
                return;
            }
            if rc < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
    }
    if let Some(pid) = pid {
        while process_alive(pid) {
            thread::sleep(EXIT_POLL);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PtyMeta {
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default)]
    pub lent: Option<(u16, u16)>,
    pub output_bytes: u64,
    #[serde(default)]
    pub epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent: Option<RecentExport>,
    pub exit: Option<ExitInfo>,
}

#[derive(Debug, Clone)]
pub(crate) struct PtyExport {
    pub meta: PtyMeta,
    pub snapshot: Vec<u8>,
    pub held_input: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct Adopt {
    pub master: Option<OwnedFd>,
    pub pidfd: Option<OwnedFd>,
    pub export: PtyExport,
    pub scrollback_lines: usize,
}

impl PtySession {
    pub(crate) fn handoff_export(&self) -> PtyExport {
        let held_input = {
            let mut pause = self.queue.pause_state();
            pause.sealed = true;
            pause.held.clone()
        };
        let inputs = self
            .inputs_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .export();
        let mut shared = self.lock();
        PtyExport {
            meta: PtyMeta {
                pid: self.pid,
                cols: shared.size.cols,
                rows: shared.size.rows,
                lent: shared.lent.map(|lent| (lent.size.cols, lent.size.rows)),
                output_bytes: shared.output_bytes,
                epoch: Some(shared.epoch),
                inputs,
                recent: Some(shared.recent.export()),
                exit: shared.exit.clone(),
            },
            snapshot: shared.screen.snapshot(usize::MAX),
            held_input,
        }
    }

    pub(crate) fn handoff_forget_held(&self) {
        let mut pause = self.queue.pause_state();
        let len = pause.held.len();
        pause.held.clear();
        self.queue.queued.fetch_sub(len, Ordering::AcqRel);
    }

    pub(crate) fn master_fd(&self) -> Option<RawFd> {
        self.master
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Master::raw_fd)
    }

    pub(crate) fn pidfd(&self) -> Option<RawFd> {
        self.pidfd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(AsRawFd::as_raw_fd)
    }

    pub(crate) fn adopt(
        adopt: Adopt,
        on_exit: impl FnOnce(ExitInfo) + Send + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let Adopt {
            master,
            pidfd,
            export,
            scrollback_lines,
        } = adopt;
        let size = pty_size(export.meta.cols, export.meta.rows);
        let lent = export.meta.lent.map(|(cols, rows)| Lent {
            size: pty_size(cols, rows),
            due: true,
        });
        let mut screen = Emulator::new(size.cols, size.rows, scrollback_lines);
        screen.process(&export.snapshot);
        let _ = screen.take_replies();
        let (events, _) = broadcast::channel(BROADCAST_DEPTH);
        let (input, input_rx) = std_mpsc::channel::<Vec<u8>>();
        let queue = Arc::new(InputQueue::new()?);
        {
            let mut state = queue.pause_state();
            state.requested = true;
            state.held = export.held_input;
            queue.queued.store(state.held.len(), Ordering::Release);
        }
        queue.pausing.store(true, Ordering::Release);
        let exited = export.meta.exit.clone();
        let Some(master) = master else {
            if exited.is_none() {
                return Err(std::io::Error::other(
                    "a running session arrived without its terminal",
                ));
            }
            {
                let mut state = queue.pause_state();
                state.requested = false;
                state.held.clear();
                state.reader_done = true;
                state.writer_done = true;
            }
            queue.queued.store(0, Ordering::Release);
            queue.pausing.store(false, Ordering::Release);
            queue.closing.store(true, Ordering::Release);
            drop(input_rx);
            return Ok(Arc::new(Self {
                shared: Mutex::new(Shared {
                    screen,
                    exit: exited,
                    reaped: true,
                    output_bytes: export.meta.output_bytes,
                    size,
                    lent: None,
                    epoch: export.meta.epoch.unwrap_or_else(new_epoch),
                    recent: Recent::restore(export.meta.recent.clone(), export.meta.output_bytes),
                }),
                exited: Condvar::new(),
                events,
                input,
                queue,
                master: Mutex::new(None),
                pid: export.meta.pid,
                pidfd: Mutex::new(None),
                inputs_seen: Mutex::new(InputsSeen::restore(export.meta.inputs.clone())),
            }));
        };
        let fd = master.as_raw_fd();
        let reader = File::from(master.try_clone()?);
        let writer = File::from(master.try_clone()?);
        let session = Arc::new(Self {
            shared: Mutex::new(Shared {
                screen,
                exit: exited.clone(),
                reaped: exited.is_some(),
                output_bytes: export.meta.output_bytes,
                size,
                lent,
                epoch: export.meta.epoch.unwrap_or_else(new_epoch),
                recent: Recent::restore(export.meta.recent.clone(), export.meta.output_bytes),
            }),
            exited: Condvar::new(),
            events,
            input,
            queue,
            master: Mutex::new(Some(Master::Adopted(master))),
            pid: export.meta.pid,
            pidfd: Mutex::new(pidfd),
            inputs_seen: Mutex::new(InputsSeen::restore(export.meta.inputs.clone())),
        });
        let drained_rx = session.start_io(fd, Box::new(reader), Box::new(writer), input_rx)?;
        if exited.is_some() {
            return Ok(session);
        }
        let waiter = Arc::clone(&session);
        thread::Builder::new()
            .name("hub-pty-watch".into())
            .spawn(move || {
                wait_leader_exit(waiter.pidfd(), waiter.pid);
                waiter.lock().reaped = true;
                while waiter.is_paused() && !waiter.is_released() {
                    thread::sleep(EXIT_POLL);
                }
                let _ = drained_rx.recv_timeout(DRAIN_AFTER_EXIT);
                let info = ExitInfo {
                    code: None,
                    signal: None,
                };
                waiter.record_exit(info.clone());
                waiter.close_io();
                on_exit(info);
            })?;
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{SessionEvent, SpawnSpec, WriteOutcome};
    use std::time::Instant;

    fn shell() -> Arc<PtySession> {
        PtySession::spawn(
            SpawnSpec {
                argv: vec!["/bin/sh".into()],
                cwd: std::env::temp_dir(),
                env: vec![("PS1".into(), "$ ".into())],
                env_remove: Vec::new(),
                cols: 80,
                rows: 24,
                scrollback_lines: 1000,
            },
            |_| {},
        )
        .unwrap()
    }

    fn screen_has(session: &PtySession, needle: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let text = session
                .screen_text(crate::vt::TextSource::Visible)
                .lines
                .join("\n");
            if text.contains(needle) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn an_ended_session_without_its_pty_hands_over_its_screen() {
        let original = PtySession::spawn(
            SpawnSpec {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo gone-away; exit 4".into(),
                ],
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                env_remove: Vec::new(),
                cols: 80,
                rows: 24,
                scrollback_lines: 1000,
            },
            |_| {},
        )
        .unwrap();
        assert!(original.wait_exit(Duration::from_secs(10)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while original.has_pty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!original.has_pty());
        assert!(original.pause(Duration::from_secs(1)));
        assert_eq!(original.master_fd(), None);
        assert_eq!(original.pidfd(), None);
        let export = original.handoff_export();
        let adopted = PtySession::adopt(
            Adopt {
                master: None,
                pidfd: None,
                export: export.clone(),
                scrollback_lines: 1000,
            },
            |_| panic!("an ended session never exits again"),
        )
        .unwrap();
        assert_eq!(original.attach().replay, adopted.attach().replay);
        assert_eq!(adopted.exit_info().unwrap().code, Some(4));
        assert!(!adopted.has_pty());
        assert!(adopted.pause(Duration::from_secs(1)));
        adopted.resume();
        assert_eq!(adopted.write(b"x".to_vec()), WriteOutcome::Closed);
        let mut running = export;
        running.meta.exit = None;
        assert!(
            PtySession::adopt(
                Adopt {
                    master: None,
                    pidfd: None,
                    export: running,
                    scrollback_lines: 1000,
                },
                |_| {},
            )
            .is_err()
        );
    }

    #[test]
    fn rows_lent_to_read_a_dialog_come_back_though_the_session_was_paused() {
        let session = shell();
        assert!(session.lend_rows(240));
        assert_eq!(session.size(), (80, 240));
        assert!(!session.lend_rows(240), "it has them already");
        assert!(session.pause(Duration::from_secs(5)));
        session.give_rows_back().unwrap();
        assert_eq!(session.size(), (80, 240), "a paused terminal keeps still");
        let export = session.handoff_export();
        let adopted = PtySession::adopt(
            Adopt {
                master: Some(dup(session.master_fd().unwrap())),
                pidfd: session.pidfd().map(dup),
                export,
                scrollback_lines: 1000,
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(adopted.size(), (80, 240));
        adopted.resume();
        assert_eq!(adopted.size(), (80, 24), "the new hub gives them back");
        assert!(adopted.pause(Duration::from_secs(5)));
        session.resume();
        assert_eq!(session.size(), (80, 24), "so does the old one");

        assert!(session.lend_rows(240));
        session.resize(100, 50).unwrap();
        session.give_rows_back().unwrap();
        assert_eq!(session.size(), (100, 50), "a client's own size stays");
        session.kill(Duration::ZERO);
        session.release();
    }

    #[test]
    fn a_paused_session_holds_input_in_order_and_resumes() {
        let session = shell();
        assert!(screen_has(&session, "$"));
        assert!(session.pause(Duration::from_secs(5)));
        assert!(session.is_paused());
        assert_eq!(session.write(b"echo one-".to_vec()), WriteOutcome::Queued);
        assert_eq!(session.write(b"two\r".to_vec()), WriteOutcome::Queued);
        thread::sleep(Duration::from_millis(300));
        assert!(!screen_has_now(&session, "one-two"));
        assert_eq!(session.handoff_export().held_input, b"echo one-two\r");
        assert_eq!(session.write(b"lost".to_vec()), WriteOutcome::HandingOff);
        assert_eq!(session.queued_input(), b"echo one-two\r".len());
        session.resume();
        assert!(screen_has(&session, "one-two"));
        assert_eq!(session.queued_input(), 0);
        session.kill(Duration::ZERO);
        session.release();
    }

    #[test]
    fn a_rollback_after_the_new_hub_resumed_never_types_held_input_twice() {
        let session = shell();
        assert!(screen_has(&session, "$"));
        assert!(session.pause(Duration::from_secs(5)));
        assert_eq!(
            session.write(b"echo twice-$((1+1))\r".to_vec()),
            WriteOutcome::Queued
        );
        assert!(!session.handoff_export().held_input.is_empty());
        session.handoff_forget_held();
        assert_eq!(session.queued_input(), 0);
        session.resume();
        assert_eq!(
            session.write(b"echo after\r".to_vec()),
            WriteOutcome::Queued
        );
        assert!(screen_has(&session, "after"));
        assert!(!screen_has_now(&session, "twice-2"));
        session.kill(Duration::ZERO);
        session.release();
    }

    fn screen_has_now(session: &PtySession, needle: &str) -> bool {
        session
            .screen_text(crate::vt::TextSource::Visible)
            .lines
            .join("\n")
            .contains(needle)
    }

    fn dup(fd: RawFd) -> OwnedFd {
        // SAFETY: the session owning `fd` outlives this borrow.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .unwrap()
    }

    #[test]
    fn an_adopted_session_shows_the_same_screen_and_takes_input() {
        let original = shell();
        assert!(screen_has(&original, "$"));
        let early = original.attach().seq;
        assert_eq!(
            original.write_input(
                Some(("pane", 1)),
                Some(b"for i in $(seq 1 200); do echo row-$i; done\r".to_vec())
            ),
            Some(WriteOutcome::Queued)
        );
        assert!(screen_has(&original, "row-200"));
        assert!(original.pause(Duration::from_secs(5)));
        assert_eq!(
            original.write(b"echo typed-".to_vec()),
            WriteOutcome::Queued
        );
        let export = original.handoff_export();
        assert_eq!(
            original.write_input(Some(("pane", 2)), Some(b"echo again-".to_vec())),
            Some(WriteOutcome::HandingOff)
        );
        let master = dup(original.master_fd().unwrap());
        let pidfd = original.pidfd().map(dup);
        let (exit_tx, exit_rx) = std_mpsc::channel();
        let adopted = PtySession::adopt(
            Adopt {
                master: Some(master),
                pidfd,
                export: export.clone(),
                scrollback_lines: 1000,
            },
            move |info| {
                let _ = exit_tx.send(info);
            },
        )
        .unwrap();
        assert!(adopted.is_paused());
        let mut before = original.attach();
        let mut after = adopted.attach();
        assert_eq!(before.replay, after.replay, "same snapshot");
        assert_eq!((after.cols, after.rows), (80, 24));
        assert_eq!((after.epoch, after.seq), (before.epoch, before.seq));
        let mut view = crate::pty::View::default();
        assert!(matches!(
            adopted.reattach(before.seq, before.epoch, usize::MAX, &mut view),
            crate::pty::Reattach::Delta { .. }
        ));
        let crate::pty::Reattach::Delta { items, .. } =
            adopted.reattach(early, before.epoch, usize::MAX, &mut view)
        else {
            panic!("the resume ring did not survive the handoff");
        };
        let missed: Vec<u8> = items
            .iter()
            .filter_map(|item| match item {
                crate::pty::RecentItem::Output(bytes) => Some(bytes.to_vec()),
                crate::pty::RecentItem::Resize { .. } => None,
            })
            .flatten()
            .collect();
        assert!(String::from_utf8_lossy(&missed).contains("row-200"));
        assert!(adopted.scrollback_lines() > 150);
        adopted.resume();
        assert_eq!(
            adopted.write_input(Some(("pane", 1)), Some(b"echo twice\r".to_vec())),
            None
        );
        assert_eq!(
            adopted.write_input(Some(("pane", 2)), Some(Vec::new())),
            Some(WriteOutcome::Queued)
        );
        assert_eq!(adopted.write(b"42\r".to_vec()), WriteOutcome::Queued);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = String::new();
        while !seen.contains("typed-42") && Instant::now() < deadline {
            match after.events.try_recv() {
                Ok(SessionEvent::Output(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                _ => thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(seen.contains("typed-42"), "{seen:?}");
        assert!(matches!(
            before.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(adopted.write(b"exit\r".to_vec()), WriteOutcome::Queued);
        let info = exit_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            info,
            ExitInfo {
                code: None,
                signal: None
            }
        );
        assert!(adopted.wait_exit(Duration::from_secs(1)));
        original.release();
        adopted.release();
    }

    #[test]
    fn process_liveness_sees_exits() {
        assert!(process_alive(std::process::id()));
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_alive(pid));
    }
}
