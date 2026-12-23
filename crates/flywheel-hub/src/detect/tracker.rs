use super::{ScreenState, Verdict};
use crate::agent::SessionKind;
use crate::status::{AgentStatus, StatusSource};
use std::time::{Duration, Instant};

pub const SETTLE_AFTER: Duration = Duration::from_secs(3);
pub const QUIET_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct Look<'a> {
    pub status: AgentStatus,
    pub reported: bool,
    pub spell: u64,
    pub verdict: &'a Verdict,
    pub file: &'a str,
    pub now: Instant,
    pub last_output: Option<Instant>,
    pub hooked: bool,
    pub dialog_due: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub status: AgentStatus,
    pub detail: Option<String>,
    pub source: StatusSource,
}

#[derive(Debug)]
pub struct ScreenTracker {
    hooks_cover_turns: bool,
    always_covered: bool,
    spell: Option<u64>,
    marker_seen: bool,
    dialog_seen: bool,
    carry_marker: bool,
    pending: Option<(AgentStatus, Instant)>,
    watch_quiet: bool,
    stalled: Option<Option<Instant>>,
}

impl ScreenTracker {
    pub fn new(kind: SessionKind) -> Self {
        Self {
            hooks_cover_turns: kind.traits().hooks_cover_turns,
            always_covered: kind.traits().hooks_cover_turns,
            spell: None,
            marker_seen: false,
            dialog_seen: false,
            carry_marker: false,
            pending: None,
            watch_quiet: false,
            stalled: None,
        }
    }

    fn may_work(&mut self, look: &Look<'_>) -> bool {
        match self.stalled {
            Some(at) if look.last_output <= at => false,
            _ => {
                self.stalled = None;
                true
            }
        }
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some() || self.watch_quiet
    }

    pub fn observe(&mut self, look: Look<'_>) -> Option<Decision> {
        if self.spell != Some(look.spell) {
            self.spell = Some(look.spell);
            self.marker_seen = std::mem::take(&mut self.carry_marker);
            self.dialog_seen = false;
            self.pending = None;
        }
        self.watch_quiet = false;
        self.hooks_cover_turns = self.always_covered || look.hooked;
        let state = look.verdict.state;
        if state == Some(ScreenState::Hold) {
            self.pending = None;
            return None;
        }
        let now = |status| Some(manifest(look, status));
        use AgentStatus::{Blocked, Done, Idle, Unknown, Working};
        use ScreenState as S;
        match (look.status, look.reported) {
            (Unknown, _) => match state {
                Some(S::Blocked) => now(Blocked),
                Some(S::Idle) => now(Idle),
                Some(S::Working) if !self.hooks_cover_turns && self.may_work(&look) => now(Working),
                _ => None,
            },
            (Working | Blocked, false) => match state {
                Some(S::Blocked) if look.status == Working => now(Blocked),
                Some(S::Working) if look.status == Blocked => {
                    if self.may_work(&look) {
                        now(Working)
                    } else {
                        None
                    }
                }
                Some(S::Blocked) => {
                    self.pending = None;
                    None
                }
                Some(S::Working) => {
                    self.pending = None;
                    let quiet = look
                        .last_output
                        .is_none_or(|at| look.now.saturating_duration_since(at) >= QUIET_AFTER);
                    if quiet {
                        self.stalled = Some(look.last_output);
                        return Some(Decision {
                            status: Unknown,
                            detail: None,
                            source: StatusSource::Heuristic {
                                reason: format!(
                                    "the busy line is drawn but nothing was output for {} s",
                                    QUIET_AFTER.as_secs()
                                ),
                            },
                        });
                    }
                    self.watch_quiet = true;
                    None
                }
                Some(S::Idle) => self.settle(look, Idle, || manifest(look, Idle)),
                Some(S::Hold) => None,
                None => self.settle(look, Unknown, || Decision {
                    status: Unknown,
                    detail: None,
                    source: StatusSource::Heuristic {
                        reason: format!(
                            "no rule matched the screen for {} s",
                            SETTLE_AFTER.as_secs()
                        ),
                    },
                }),
            },
            (Idle, false) => match state {
                Some(S::Blocked) => now(Blocked),
                Some(S::Working) if !self.hooks_cover_turns && self.may_work(&look) => now(Working),
                _ => None,
            },
            (Working | Blocked, true) => match state {
                Some(S::Working) => {
                    if look.status == Blocked && self.dialog_seen {
                        self.dialog_seen = false;
                        self.carry_marker = true;
                        return now(Working);
                    }
                    self.marker_seen = true;
                    self.pending = None;
                    None
                }
                Some(S::Blocked) => {
                    self.marker_seen = true;
                    if look.status == Blocked {
                        self.dialog_seen = true;
                        self.pending = None;
                        return None;
                    }
                    if look.dialog_due {
                        return now(Blocked);
                    }
                    self.settle(look, Blocked, || manifest(look, Blocked))
                }
                Some(S::Idle) | None if self.marker_seen => {
                    let decision = match state {
                        Some(_) => manifest(look, Idle),
                        None => Decision {
                            status: Idle,
                            detail: None,
                            source: StatusSource::Heuristic {
                                reason: format!(
                                    "the running turn and its dialogs left the screen {} s ago with no report (interrupted)",
                                    SETTLE_AFTER.as_secs()
                                ),
                            },
                        },
                    };
                    self.settle(look, Idle, || decision)
                }
                _ => None,
            },
            (Done | Idle, true) | (Done, false) if !self.hooks_cover_turns => match state {
                Some(S::Working) if self.may_work(&look) => now(Working),
                Some(S::Blocked) => now(Blocked),
                _ => None,
            },
            (Done | Idle, _) => {
                if state == Some(S::Blocked) {
                    return self.settle(look, Blocked, || manifest(look, Blocked));
                }
                self.pending = None;
                None
            }
        }
    }

    fn settle(
        &mut self,
        look: Look<'_>,
        target: AgentStatus,
        decision: impl FnOnce() -> Decision,
    ) -> Option<Decision> {
        match self.pending {
            Some((pending, since)) if pending == target => {
                if look.now.saturating_duration_since(since) < SETTLE_AFTER {
                    return None;
                }
                self.pending = None;
                self.marker_seen = false;
                Some(decision())
            }
            _ => {
                self.pending = Some((target, look.now));
                None
            }
        }
    }
}

fn manifest(look: Look<'_>, status: AgentStatus) -> Decision {
    Decision {
        status,
        detail: (status == AgentStatus::Blocked)
            .then(|| look.verdict.detail.clone())
            .flatten(),
        source: StatusSource::Manifest {
            file: look.file.to_owned(),
            rule: look.verdict.rule.clone().unwrap_or_default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(state: Option<ScreenState>) -> Verdict {
        Verdict {
            state,
            rule: state.map(|s| format!("r_{}", s.as_str())),
            detail: (state == Some(ScreenState::Blocked)).then(|| "may I?".to_owned()),
            evidence: Vec::new(),
        }
    }

    struct Run {
        tracker: ScreenTracker,
        t0: Instant,
        status: AgentStatus,
        reported: bool,
        spell: u64,
        hooked: bool,
        dialog_due: bool,
    }

    impl Run {
        fn new(kind: SessionKind) -> Self {
            Self {
                tracker: ScreenTracker::new(kind),
                t0: Instant::now(),
                status: AgentStatus::Unknown,
                reported: false,
                spell: 0,
                hooked: false,
                dialog_due: false,
            }
        }

        fn report(&mut self, status: AgentStatus) {
            self.status = status;
            self.reported = true;
            self.spell += 1;
        }

        fn look(&mut self, ms: u64, state: Option<ScreenState>) -> Option<AgentStatus> {
            self.look_quiet(ms, state, ms)
        }

        fn look_quiet(
            &mut self,
            ms: u64,
            state: Option<ScreenState>,
            output_ms: u64,
        ) -> Option<AgentStatus> {
            let verdict = verdict(state);
            let decision = self.tracker.observe(Look {
                status: self.status,
                reported: self.reported,
                spell: self.spell,
                verdict: &verdict,
                file: "x.toml",
                now: self.t0 + Duration::from_millis(ms),
                last_output: Some(self.t0 + Duration::from_millis(output_ms)),
                hooked: self.hooked,
                dialog_due: self.dialog_due,
            })?;
            self.status = decision.status;
            self.reported = false;
            self.spell += 1;
            Some(decision.status)
        }
    }

    const W: Option<ScreenState> = Some(ScreenState::Working);
    const B: Option<ScreenState> = Some(ScreenState::Blocked);
    const I: Option<ScreenState> = Some(ScreenState::Idle);
    const H: Option<ScreenState> = Some(ScreenState::Hold);
    const SETTLE: u64 = SETTLE_AFTER.as_millis() as u64;

    #[test]
    fn before_any_report_a_dialog_blocks_and_a_prompt_is_idle() {
        let mut claude = Run::new(SessionKind::Claude);
        assert_eq!(claude.look(0, None), None);
        assert_eq!(claude.look(10, W), None);
        assert_eq!(claude.look(20, B), Some(AgentStatus::Blocked));
        assert_eq!(claude.look(30, I), None);
        assert_eq!(claude.look(30 + SETTLE, I), Some(AgentStatus::Idle));
        let mut codex = Run::new(SessionKind::Codex);
        assert_eq!(codex.look(0, I), Some(AgentStatus::Idle));
    }

    #[test]
    fn codex_screen_drives_working_and_blocked_and_notify_ends_turns() {
        let mut run = Run::new(SessionKind::Codex);
        assert_eq!(run.look(0, I), Some(AgentStatus::Idle));
        assert_eq!(run.look(100, W), Some(AgentStatus::Working));
        assert_eq!(run.look(200, B), Some(AgentStatus::Blocked));
        assert_eq!(run.look(300, W), Some(AgentStatus::Working));
        run.report(AgentStatus::Done);
        assert_eq!(run.look(400, I), None);
        assert_eq!(run.look(400 + 2 * SETTLE, I), None);
        assert_eq!(run.look(10_000, B), Some(AgentStatus::Blocked));
        assert_eq!(run.look(10_100, I), None);
        assert_eq!(run.look(10_100 + SETTLE - 1, I), None);
        assert_eq!(run.look(10_100 + SETTLE, I), Some(AgentStatus::Idle));
    }

    #[test]
    fn a_hooked_codex_turn_ends_with_its_hook_and_blocks_when_the_dialog_shows() {
        let mut run = Run::new(SessionKind::Codex);
        run.hooked = true;
        run.report(AgentStatus::Working);
        assert_eq!(run.look(0, W), None);
        run.report(AgentStatus::Done);
        assert_eq!(run.look(100, W), None);
        assert_eq!(run.look(100 + 2 * SETTLE, W), None);
        run.report(AgentStatus::Working);
        run.dialog_due = true;
        assert_eq!(run.look(20_000, W), None);
        assert_eq!(run.look(20_100, B), Some(AgentStatus::Blocked));
        run.dialog_due = false;
        assert_eq!(run.look(20_200, W), Some(AgentStatus::Working));
        run.report(AgentStatus::Working);
        assert_eq!(run.look(21_000, B), None);
        assert_eq!(run.look(21_000 + SETTLE, B), Some(AgentStatus::Blocked));
    }

    #[test]
    fn a_screen_driven_turn_that_stalls_or_turns_unrecognizable_is_unknown() {
        let mut run = Run::new(SessionKind::Codex);
        run.look(0, W);
        assert_eq!(run.status, AgentStatus::Working);
        assert_eq!(run.look_quiet(4_000, W, 0), None);
        assert!(run.tracker.pending());
        assert_eq!(
            run.look_quiet(QUIET_AFTER.as_millis() as u64, W, 0),
            Some(AgentStatus::Unknown)
        );
        for ms in (5_250..20_000).step_by(250) {
            assert_eq!(run.look_quiet(ms, W, 0), None, "at {ms} ms");
        }
        assert_eq!(
            run.look_quiet(20_000, W, 19_900),
            Some(AgentStatus::Working)
        );
        let mut run = Run::new(SessionKind::Codex);
        run.look(0, W);
        run.look_quiet(QUIET_AFTER.as_millis() as u64, W, 0);
        assert_eq!(run.status, AgentStatus::Unknown);
        assert_eq!(run.look_quiet(6_000, B, 0), Some(AgentStatus::Blocked));
        assert_eq!(run.look_quiet(6_500, W, 0), None);
        assert_eq!(run.look_quiet(7_000, W, 6_900), Some(AgentStatus::Working));
        let mut run = Run::new(SessionKind::Codex);
        run.look(0, W);
        assert_eq!(run.look(100, None), None);
        assert_eq!(run.look(200, I), None);
        assert_eq!(run.look(300, None), None);
        assert_eq!(run.look(300 + SETTLE, None), Some(AgentStatus::Unknown));
        assert_ne!(run.status, AgentStatus::Blocked);
    }

    #[test]
    fn a_reported_turn_settles_only_after_its_marker_showed() {
        let mut run = Run::new(SessionKind::Claude);
        run.report(AgentStatus::Working);
        assert_eq!(run.look(0, I), None);
        assert_eq!(run.look(10 * SETTLE, I), None);
        run.report(AgentStatus::Working);
        assert_eq!(run.look(0, W), None);
        assert_eq!(run.look(100, I), None);
        assert_eq!(run.look(100 + SETTLE, H), None);
        assert_eq!(run.look(200 + SETTLE, I), None);
        assert_eq!(run.look(200 + 2 * SETTLE, I), Some(AgentStatus::Idle));
        run.report(AgentStatus::Working);
        run.look(0, W);
        run.look(100, None);
        assert_eq!(run.look(100 + SETTLE, None), Some(AgentStatus::Idle));
    }

    #[test]
    fn a_dialog_opened_after_a_hooked_turn_blocks_once_it_stays() {
        for kind in [SessionKind::Codex, SessionKind::Gemini, SessionKind::Claude] {
            let mut run = Run::new(kind);
            run.hooked = true;
            run.report(AgentStatus::Done);
            assert_eq!(run.look(0, B), None);
            assert!(run.tracker.pending());
            assert_eq!(run.look(100, I), None);
            assert!(!run.tracker.pending());
            assert_eq!(run.look(200 + SETTLE, B), None);
            assert_eq!(
                run.look(200 + 2 * SETTLE, B),
                Some(AgentStatus::Blocked),
                "{kind:?}"
            );
            assert_eq!(run.look(300 + 2 * SETTLE, I), None);
            assert_eq!(run.look(300 + 3 * SETTLE, I), Some(AgentStatus::Idle));
        }
    }

    #[test]
    fn escape_from_a_reported_dialog_settles_at_the_prompt() {
        let mut run = Run::new(SessionKind::Claude);
        run.report(AgentStatus::Blocked);
        assert_eq!(run.look(0, B), None);
        assert_eq!(run.look(100, I), None);
        assert_eq!(run.look(100 + SETTLE, I), Some(AgentStatus::Idle));
    }

    #[test]
    fn a_reported_dialog_approved_is_working_and_an_unreported_one_blocks() {
        let mut run = Run::new(SessionKind::Claude);
        run.report(AgentStatus::Blocked);
        assert_eq!(run.look(0, B), None);
        assert_eq!(run.look(100, W), Some(AgentStatus::Working));
        assert_eq!(run.look(200, I), None);
        assert_eq!(run.look(200 + SETTLE, I), Some(AgentStatus::Idle));
        run.report(AgentStatus::Blocked);
        assert_eq!(run.look(0, W), None);
        run.report(AgentStatus::Working);
        assert_eq!(run.look(0, B), None);
        assert_eq!(run.look(SETTLE, B), Some(AgentStatus::Blocked));
        run.report(AgentStatus::Done);
        assert_eq!(run.look(0, B), None);
        assert_eq!(run.look(0, W), None);
    }
}
