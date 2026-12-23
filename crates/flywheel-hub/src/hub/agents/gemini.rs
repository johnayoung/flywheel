use super::super::telemetry::name_session;
use super::{Hub, Wiring, options_of};
use crate::agent::{self, SessionKind, gemini as cli};
use crate::conversations::{self, Conversation};
use crate::daemon::wait_until;
use crate::git;
use crate::hub::HubError;
use crate::hub::loops::UNTRUSTED;
use crate::perms::{same_request, synth};
use crate::pty::PtySession;
use crate::queue::input_line::{gemini_text, unsent_on_screen};
use crate::report::Report;
use crate::state::{SessionRecord, StateError};
use crate::telemetry::gemini::{self, Step, Track};
use crate::telemetry::{Draft, What, claude, now_ms};
use crate::util::Canonical;
use crate::vt::TextSource;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, Instant};

const LOOK_EVERY: Duration = Duration::from_millis(200);
const KEY_GAP: Duration = Duration::from_millis(300);
const ECHO_WAIT: Duration = Duration::from_secs(5);
const DIALOG_WAIT: Duration = Duration::from_secs(1);
const TOOLS_COMMAND: &str = "/mcp";
const ERASE_BEFORE_CURSOR: &[u8] = &[0x7f; TOOLS_COMMAND.len()];
const ERASE_AT_START: &[u8] = b"\x01\x1b[3~\x1b[3~\x1b[3~\x1b[3~\x05";
const SCREEN_WAIT: Duration = Duration::from_secs(10);
const TRUSTED_FILE: &str = "gemini/trusted";

impl Hub {
    fn gemini_home(&self) -> Option<&Path> {
        self.options.gemini_home.as_deref()
    }

    fn gemini_dir(&self, record: &SessionRecord) -> cli::RuntimeDir {
        record
            .agent_session_id
            .as_deref()
            .and_then(|c| cli::RuntimeDir::of_conversation(self.state_dir(), c))
            .unwrap_or_else(|| cli::RuntimeDir::new(self.state_dir(), &record.id))
    }

    pub(super) fn wire_gemini(
        &self,
        record: &SessionRecord,
        wiring: &Wiring<'_>,
        argv: &mut Vec<String>,
        env: &mut Vec<(String, String)>,
    ) -> Result<bool, HubError> {
        env.push((cli::NO_AUTO_UPDATE_ENV.to_owned(), "true".to_owned()));
        if std::env::var_os(cli::COMPACT_ENV).is_none_or(|own| own.is_empty()) {
            env.push((cli::COMPACT_ENV.to_owned(), cli::COMPACT_LIMIT.to_owned()));
        }
        let resume = record.agent_session_id.as_deref().filter(|_| wiring.resume);
        let track = match resume {
            Some(conversation) => {
                let transcript = self
                    .gemini_home()
                    .and_then(|home| cli::transcript(home, conversation));
                Track::resuming(transcript.as_deref())
            }
            None => Track::default(),
        };
        self.with_track(&record.id, |known| *known = track);
        let options = options_of(record);
        let theirs = cli::user_settings(self.gemini_home());
        let cwd = record.cwd.to_string_lossy();
        let trusted = self.gemini_trusted().contains(&record.cwd)
            || theirs
                .as_ref()
                .zip(wiring.review_checkout)
                .is_some_and(|(theirs, checkout)| cli::trusts_checkout(theirs, checkout));
        let dir = self.gemini_dir(record);
        let written = dir.write(&cli::Wiring {
            report: wiring.report,
            hub_url: wiring.hub_url,
            session: &record.id,
            secret: wiring.secret,
            lead: wiring.lead,
            mode: options.permission_mode.as_deref(),
            cwd: Some(&record.cwd),
            trust: trusted.then_some(&*cwd),
            theirs: theirs.as_ref(),
        });
        let unheld = match &written {
            Err(e) => Some(format!("the hub could not write its hooks: {e}")),
            Ok(()) if wiring.report.is_none_or(<[String]>::is_empty) => {
                Some("this hub runs no hooks".to_owned())
            }
            Ok(()) => None,
        };
        if options.permission_mode.as_deref() == Some(cli::READ_ONLY_MODE)
            && let Some(why) = unheld
        {
            return Err(StateError::Invalid(format!(
                "Gemini cannot be held read-only here ({why}), so it was not started"
            ))
            .into());
        }
        self.note_limits(
            &record.id,
            written.as_ref().err().map(|e| {
                format!(
                    "the hub could not write agy's hooks and tools ({e}): it starts without them, \
                     and its status comes from the screen only"
                )
            }),
        );
        match written {
            Ok(()) => argv.extend(cli::launch_args(&dir, wiring.artifacts, resume)),
            Err(e) => {
                eprintln!(
                    "fw hub: session {}: starting agy without the hub's hooks and tools: {e}",
                    record.id
                );
                argv.push("--no-server".to_owned());
                if let Some(conversation) = resume {
                    argv.extend(["--conversation".to_owned(), conversation.to_owned()]);
                }
            }
        }
        argv.extend(options.args(record.kind));
        Ok(wiring.resume)
    }

    pub(super) fn gemini_transcript_exists(&self, conversation: &str) -> bool {
        self.gemini_home()
            .and_then(|home| cli::transcript(home, conversation))
            .is_some()
    }

    pub(super) fn gemini_conversations(&self, folder: &Path, limit: usize) -> Vec<Conversation> {
        self.gemini_home()
            .map(|home| conversations::gemini::list(home, folder, limit))
            .unwrap_or_default()
    }

    fn gemini_trusted(&self) -> Vec<PathBuf> {
        std::fs::read_to_string(self.state_dir().join(TRUSTED_FILE))
            .map(|text| text.lines().map(PathBuf::from).collect())
            .unwrap_or_default()
    }

    pub(super) fn gemini_review_checkout(&self, record: &SessionRecord) -> Option<PathBuf> {
        let held = options_of(record).permission_mode.as_deref() == Some(cli::READ_ONLY_MODE);
        let worktree = record
            .worktree
            .as_ref()
            .filter(|w| held && record.reviewing.is_some() && w.path == record.cwd)?;
        let adopted = self
            .store()
            .changes()
            .iter()
            .any(|change| change.worktree.path == worktree.path);
        if adopted {
            return None;
        }
        git::main_checkout_of(worktree)
    }

    pub(super) fn trust_in_gemini(&self, folder: &Path, dir: &Path) -> Result<(), String> {
        let Some(theirs) = cli::user_settings(self.gemini_home()) else {
            return Ok(());
        };
        if !cli::trusts(&theirs, folder) {
            return Err(format!(
                "{UNTRUSTED}: agy has not trusted {} (accept its trust dialog once in a session \
                 there, then start the loop)",
                folder.display()
            ));
        }
        let mut trusted = self.gemini_trusted();
        if folder == dir || trusted.iter().any(|t| t == dir) {
            return Ok(());
        }
        trusted.retain(|t| t.is_dir());
        trusted.push(dir.to_path_buf());
        let text: String = trusted
            .iter()
            .map(|t| format!("{}\n", t.display()))
            .collect();
        let path = self.state_dir().join(TRUSTED_FILE);
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| crate::auth::write_private(&path, text.as_bytes()))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn with_track<T>(&self, session: &str, act: impl FnOnce(&mut Track) -> T) -> T {
        let mut tracks = self
            .capture
            .gemini
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        act(tracks.entry(session.to_owned()).or_default())
    }

    pub(super) fn translate_gemini(&self, report: &Report) -> Vec<Report> {
        let payload = report.payload.clone().unwrap_or(Value::Null);
        let session = &report.session;
        let steps = if report.event == claude::STATUS_LINE_EVENT {
            let payload = gemini::without_account(payload);
            self.telemetry
                .record(session, gemini::status_line(&payload, now_ms()));
            let cut = gemini::is_idle(&payload) && self.gemini_interrupted(session);
            let several = self.with_track(session, |track| track.asks_one_of_several(&payload));
            let dialog = several.then(|| self.gemini_dialog(session)).flatten();
            let asks = |tool: &str, input: &Value| {
                dialog.as_ref().is_some_and(|(shown, cwd)| {
                    let call = json!({ "tool_name": tool, "tool_input": input });
                    synth::from_hook(SessionKind::Gemini, &call, cwd)
                        .is_some_and(|request| same_request(shown, &request))
                })
            };
            let screen = gemini::Screen { cut, asks: &asks };
            self.with_track(session, |track| track.status(&payload, screen))
        } else {
            let (steps, resumed) = self.with_track(session, |track| {
                (track.hook(&report.event, &payload), track.take_resume())
            });
            if resumed || steps.iter().any(|s| s.event == "UserPromptSubmit") {
                self.note_gemini_model(session, &payload, resumed);
            }
            steps
        };
        self.gemini_reports(report, steps)
    }

    fn gemini_dialog(&self, session: &str) -> Option<(synth::Request, PathBuf)> {
        let cwd = self.store().session(session).ok()?.cwd.clone();
        let cwd = cwd.canonical().unwrap_or(cwd);
        let pty = Arc::downgrade(&self.live_session(session)?);
        let mut shown = None;
        wait_until(DIALOG_WAIT, || {
            shown =
                rows_of(&pty).and_then(|rows| synth::from_screen(SessionKind::Gemini, &rows, &cwd));
            shown.is_some()
        });
        shown.map(|shown| (shown, cwd))
    }

    fn gemini_interrupted(&self, session: &str) -> bool {
        self.live_session(session)
            .is_some_and(|pty| cli::interrupted(&pty.screen_text(TextSource::Visible).lines))
    }

    pub(super) fn gemini_lost_end(&self, record: &SessionRecord) -> Vec<Report> {
        let cut = self.gemini_interrupted(&record.id);
        let steps = self.with_track(&record.id, |track| track.lost_end(Instant::now(), cut));
        let blank = Report {
            session: record.id.clone(),
            secret: String::new(),
            source: record.kind.as_str().to_owned(),
            event: String::new(),
            detail: None,
            payload: None,
        };
        self.gemini_reports(&blank, steps)
    }

    fn gemini_reports(&self, report: &Report, steps: Vec<Step>) -> Vec<Report> {
        let session = &report.session;
        let (tasks, steps): (Vec<_>, Vec<_>) = steps
            .into_iter()
            .partition(|s| matches!(s.event, gemini::BACKGROUND | gemini::BACKGROUND_END));
        self.telemetry.record(
            session,
            tasks.iter().filter_map(gemini::background).collect(),
        );
        steps
            .into_iter()
            .map(|step| {
                let mut payload = step.payload;
                if step.event == "Stop" {
                    payload["last_assistant_message"] = json!(
                        payload["session_id"]
                            .as_str()
                            .and_then(|id| cli::transcript(self.gemini_home()?, id))
                            .and_then(|path| conversations::gemini::last_reply(&path))
                    );
                }
                Report {
                    event: step.event.to_owned(),
                    detail: None,
                    payload: Some(payload),
                    ..report.clone()
                }
            })
            .collect()
    }

    pub(super) fn record_gemini_report(&self, session: &str, event: &str, payload: &Value) {
        let drafts = gemini::drafts(event, payload, now_ms());
        self.record_hook(session, SessionKind::Gemini, event, payload, drafts);
    }

    fn note_gemini_model(&self, session: &str, payload: &Value, resumed: bool) {
        let Some(root) = payload["rootConversationId"].as_str() else {
            return;
        };
        let mut drafts = vec![Draft::new(
            now_ms(),
            What::SessionStarted {
                harness: SessionKind::Gemini.as_str().to_owned(),
                conversation: Some(root.to_owned()),
                model: payload["modelName"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map(str::to_owned),
                label: None,
                dir: None,
                links: None,
                source: resumed.then(|| "resume".to_owned()),
            },
        )];
        let record = self.store().session(session).ok().cloned();
        if let Some(record) = record {
            name_session(&mut drafts, SessionKind::Gemini, &record);
            if agent::is_conversation_id(root)
                && let Err(e) = self.gemini_dir(&record).note_conversation(root)
            {
                eprintln!("fw hub: session {session}: conversation {root} not noted: {e}");
            }
        }
        self.telemetry.record(session, drafts);
    }

    pub(super) fn gemini_usage(&self, record: &SessionRecord) {
        let Some(view) = self
            .commands
            .usage(record, chrono::Local::now().date_naive())
        else {
            return;
        };
        let tokens = &view.total.tokens;
        self.telemetry.record(
            &record.id,
            vec![Draft::new(
                now_ms(),
                What::Usage {
                    input: tokens.input,
                    output: tokens.output,
                    cache_read: tokens.cache_read,
                    cache_write: 0,
                    cost_usd: view.total.priced.then_some(view.total.cost_usd),
                },
            )],
        );
    }

    pub(in crate::hub) fn gemini_compacted(&self, report: &Report) -> bool {
        let payload = report.payload.as_ref().unwrap_or(&Value::Null);
        let Some(root) = payload["rootConversationId"].as_str() else {
            return false;
        };
        if report.event != "PreInvocation"
            || payload["conversationId"].as_str() != Some(root)
            || !self.agent_authenticated(&report.session, &report.secret)
        {
            return false;
        }
        self.gemini_home()
            .and_then(|home| cli::transcript(home, root))
            .is_some_and(|path| self.with_track(&report.session, |track| track.compacted(&path)))
    }

    pub(in crate::hub) fn forget_gemini(&self, id: &str) {
        self.capture
            .gemini
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        let used: HashSet<String> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.kind == SessionKind::Gemini && s.id != id)
            .flat_map(|s| [Some(s.id.clone()), s.agent_session_id.clone()])
            .flatten()
            .collect();
        for dir in cli::RuntimeDir::unused(self.state_dir(), id, &|name| used.contains(name)) {
            if let Err(e) = dir.remove() {
                eprintln!("fw hub: session {id}: its agy runtime dir is left: {e}");
            }
        }
    }

    pub(crate) fn connecting_tools(&self, id: &str) -> bool {
        self.capture
            .connecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    fn tools_connected(&self, id: &str) {
        self.capture
            .connecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.queue_changed();
    }

    pub(super) fn connect_gemini_tools(self: &Arc<Self>, id: &str, session: &Arc<PtySession>) {
        if self.agent_url().is_none() {
            return;
        }
        self.capture
            .connecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned());
        let hub = Arc::downgrade(self);
        let pty = Arc::downgrade(session);
        let name = id.to_owned();
        let spawned = std::thread::Builder::new()
            .name("hub-agy-tools".into())
            .spawn(move || {
                connect(&hub, &pty, &name);
                if let Some(hub) = hub.upgrade() {
                    hub.tools_connected(&name);
                }
            });
        if spawned.is_err() {
            self.tools_connected(id);
        }
    }

    fn gemini_took_a_prompt(&self, id: &str) -> bool {
        self.with_track(id, |track| track.root().is_some())
    }
}

fn rows_of(pty: &Weak<PtySession>) -> Option<Vec<String>> {
    let pty = pty.upgrade().filter(|p| p.exit_info().is_none())?;
    Some(pty.screen_text(TextSource::Visible).lines)
}

fn wait_for(
    pty: &Weak<PtySession>,
    limit: Duration,
    ready: impl Fn(&[String]) -> bool,
) -> Option<bool> {
    let mut seen = Some(false);
    wait_until(limit, || {
        seen = rows_of(pty).map(|rows| ready(&rows));
        seen != Some(false)
    });
    seen
}

fn connect(hub: &Weak<Hub>, pty: &Weak<PtySession>, id: &str) -> Option<()> {
    let empty = |rows: &[String]| unsent_on_screen(SessionKind::Gemini, rows) == Some(0);
    let mut calm = 0;
    while calm < 3 {
        std::thread::sleep(LOOK_EVERY);
        if hub.upgrade()?.gemini_took_a_prompt(id) {
            return Some(());
        }
        calm = if empty(&rows_of(pty)?) { calm + 1 } else { 0 };
    }
    let press = |keys: &[u8]| {
        pty.upgrade().map(|p| {
            p.write(keys.to_vec());
        })
    };
    let says = |rows: &[String]| gemini_text(rows).is_some_and(|text| text == TOOLS_COMMAND);
    press(TOOLS_COMMAND.as_bytes())?;
    wait_for(pty, ECHO_WAIT, |rows| {
        gemini_text(rows).is_some_and(|text| text.contains(TOOLS_COMMAND))
    })?;
    std::thread::sleep(KEY_GAP);
    let line = gemini_text(&rows_of(pty)?).unwrap_or_default();
    if line != TOOLS_COMMAND {
        if line.ends_with(TOOLS_COMMAND) {
            press(ERASE_BEFORE_CURSOR)?;
        } else if line.starts_with(TOOLS_COMMAND) {
            press(ERASE_AT_START)?;
        }
        eprintln!("fw hub: session {id}: someone is typing: agy connects the hub's tools later");
        return Some(());
    }
    press(b"\r")?;
    if !wait_for(pty, SCREEN_WAIT, cli::tools_screen)? {
        eprintln!("fw hub: session {id}: agy's /mcp screen did not open");
        if says(&rows_of(pty)?) {
            press(b"\x15")?;
        }
        return Some(());
    }
    wait_for(pty, cli::tools_wait(), |rows| {
        cli::tools_connected(rows) || !cli::tools_screen(rows)
    })?;
    let rows = rows_of(pty)?;
    if !cli::tools_screen(&rows) {
        return Some(());
    }
    if !cli::tools_connected(&rows) {
        eprintln!("fw hub: session {id}: agy did not connect the hub's tools");
    }
    press(b"\x1b")?;
    wait_for(pty, SCREEN_WAIT, |rows| {
        !cli::tools_screen(rows) && empty(rows)
    })?;
    Some(())
}
