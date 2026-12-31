use super::endings::{DEFAULT_WAIT_MINUTES, controller, effective_owner};
use super::starts::running_agent;
use super::{Hub, HubError};
use crate::agent::SessionKind;
use crate::queue::ItemState;
use crate::state::{AutoHandoff, EndMode, SessionRecord, SessionState, Successor};
use crate::telemetry::event::ItemStatus;
use crate::telemetry::now_ms;
use crate::telemetry::reduce::{Detail, WorkSource, WorkStatus};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

const NAME_CHARS: usize = 90;
const DUE_FRESH: std::time::Duration = std::time::Duration::from_secs(5);
const WARNING_HEAD: &str = "From the flywheel hub: Context at ";

#[derive(Debug, Default)]
pub(crate) struct AutoHandoffs {
    quiet: HashSet<String>,
    checked: Option<std::time::Instant>,
    warned: HashSet<String>,
    tried: HashSet<String>,
    due: HashSet<String>,
    due_at: Option<std::time::Instant>,
    marks: HashMap<String, Mark>,
    since: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Under,
    Over(i64),
}

impl AutoHandoffs {
    fn check_due(&mut self, now: std::time::Instant) -> bool {
        if self
            .checked
            .is_some_and(|last| now.duration_since(last).as_secs() < 4)
        {
            return false;
        }
        self.checked = Some(now);
        true
    }

    fn retain(&mut self, live: &HashSet<String>) {
        self.warned.retain(|id| live.contains(id));
        self.tried.retain(|id| live.contains(id));
        self.marks.retain(|id, _| live.contains(id));
    }

    fn is_due(&self, id: &str, now: std::time::Instant) -> bool {
        self.due_at
            .is_some_and(|at| now.duration_since(at) < DUE_FRESH)
            && self.due.contains(id)
    }

    fn under(&mut self, id: &str) {
        self.marks.insert(id.to_owned(), Mark::Under);
        self.warned.remove(id);
    }

    fn crossed(&mut self, id: &str, detail: &Detail, reading: i64, since: i64) -> i64 {
        let seen = match self.marks.get(id) {
            Some(Mark::Over(seen)) => return *seen,
            mark => match turn_before(detail, reading) {
                Some(start) if mark == Some(&Mark::Under) || start >= since => start - 1,
                _ => now_ms(),
            },
        };
        self.marks.insert(id.to_owned(), Mark::Over(seen));
        seen
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Threshold {
    Soft,
    Hard,
}

impl Threshold {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Hard => "hard",
        }
    }
}

pub(crate) fn effective_limit(cap: Option<u64>, pct: u32, window: u64) -> u64 {
    let share = window.saturating_mul(u64::from(pct)) / 100;
    cap.map_or(share, |cap| cap.min(share))
}

pub(crate) fn kilo(tokens: u64) -> String {
    format!("{}k", (tokens + 500) / 1000)
}

pub(crate) fn successor_name(name: &str, taken: &[&str]) -> String {
    let (stem, n) = match name.rsplit_once('-') {
        Some((stem, n)) if !stem.is_empty() && n.parse::<u32>().is_ok() => {
            (stem, n.parse::<u32>().unwrap_or(1))
        }
        _ => (name, 1),
    };
    let stem: String = stem.chars().take(NAME_CHARS).collect();
    let stem = stem.trim_end();
    (n.saturating_add(1)..)
        .map(|k| format!("{stem}-{k}"))
        .find(|candidate| !taken.contains(&candidate.as_str()))
        .unwrap_or_else(|| format!("{stem}-{}", n.saturating_add(1)))
}

pub(crate) fn first_line(predecessor: &str) -> String {
    format!("From the flywheel hub: you continue {predecessor}'s work in a fresh context.")
}

fn worked_since(detail: &Detail, seen: i64) -> bool {
    detail
        .work
        .iter()
        .filter(|w| w.source == WorkSource::Turn)
        .any(|w| w.status == WorkStatus::Active || w.finished.is_some_and(|at| at > seen))
}

fn turn_before(detail: &Detail, at: i64) -> Option<i64> {
    detail
        .work
        .iter()
        .filter(|w| w.source == WorkSource::Turn && w.started <= at)
        .map(|w| w.started)
        .max()
}

fn own_plan(detail: &Detail) -> Option<&crate::telemetry::reduce::Plan> {
    detail
        .plans
        .iter()
        .find(|p| p.owner.is_none() && !p.items.is_empty())
}

fn step_done_in_last_turn(detail: &Detail) -> bool {
    let Some(plan) = detail.plans.iter().find(|p| p.owner.is_none()) else {
        return true;
    };
    if plan.items.is_empty()
        || plan
            .items
            .iter()
            .all(|i| matches!(i.status, ItemStatus::Done | ItemStatus::Cancelled))
    {
        return true;
    }
    let Some(turn_start) = detail
        .work
        .iter()
        .filter(|w| w.source == WorkSource::Turn)
        .map(|w| w.started)
        .max()
    else {
        return false;
    };
    plan.items
        .iter()
        .any(|i| i.status == ItemStatus::Done && i.finished.is_some_and(|at| at >= turn_start))
}

fn plan_open(detail: &Detail) -> Option<bool> {
    own_plan(detail).map(|plan| plan.items.iter().any(|i| i.status.is_open()))
}

fn lead_owns_at_rest(detail: &Detail, warned: bool) -> bool {
    plan_open(detail).map_or(!warned, |open| !open)
}

fn lead_owns(detail: &Detail, threshold: Threshold, warned: bool) -> bool {
    let status = detail.snapshot.status.as_str();
    match threshold {
        Threshold::Hard => status == "done" && lead_owns_at_rest(detail, warned),
        Threshold::Soft => match status {
            "working" | "done" => true,
            "failed" => false,
            _ => plan_open(detail) != Some(true),
        },
    }
}

impl Hub {
    fn auto_handoffs(&self) -> std::sync::MutexGuard<'_, AutoHandoffs> {
        self.auto_handoffs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn auto_handoff_switched(&self, auto: bool) {
        let mut state = self.auto_handoffs();
        state.since = if auto {
            state.since.or_else(|| Some(now_ms()))
        } else {
            None
        };
    }

    pub(super) fn quiet_successor(&self, id: &str) -> bool {
        self.auto_handoffs().quiet.contains(id)
    }

    fn check_successors(&self) {
        if !self.auto_handoffs().check_due(std::time::Instant::now()) {
            return;
        }
        let successors: Vec<_> = self
            .store()
            .sessions()
            .iter()
            .filter(|s| {
                s.continuity.automatic
                    && running_agent(s)
                    && s.ending.is_none()
                    && s.stale.is_none()
            })
            .cloned()
            .collect();
        let mut refinements = None;
        let quiet = successors
            .into_iter()
            .filter(|s| self.outstanding_at_rest(s, &mut refinements))
            .map(|s| s.id)
            .collect();
        let mut state = self.auto_handoffs();
        if state.quiet != quiet {
            state.quiet = quiet;
            drop(state);
            self.emit(super::HubEvent::Sessions);
        }
    }

    fn outstanding_at_rest(
        &self,
        record: &SessionRecord,
        refinements: &mut Option<crate::status::Refinements>,
    ) -> bool {
        use crate::state::Disposition;
        let id = &record.id;
        let context = &record.continuity;
        if context.operator_pause.is_some()
            || matches!(
                context.disposition,
                Some(Disposition::Complete | Disposition::Paused | Disposition::Blocked)
            )
            || !record.handoffs.is_empty()
            || !record.start_requests.is_empty()
            || !record.end_requests.is_empty()
            || record.remote_children.iter().any(|c| !c.ended)
            || self.successor_of(id).is_some()
        {
            return false;
        }
        let Some(snapshot) = self.telemetry().snapshot(id) else {
            return false;
        };
        if snapshot.status != "done"
            || !(context.disposition == Some(Disposition::Outstanding)
                || context.persistent.is_some()
                || snapshot
                    .plan
                    .map_or(context.inherited_open, |p| p.current.is_some()))
            || self
                .watches(Some(id))
                .iter()
                .any(|w| w.time.is_some() || w.filter.children.is_none())
            || self
                .store()
                .queue(id)
                .is_some_and(|q| q.paused || q.stalled.is_some())
        {
            return false;
        }
        let refinements = refinements.get_or_insert_with(|| self.refinements(None));
        let status =
            self.board()
                .status(id, crate::status::Audience::Anyone, refinements.remove(id));
        !self.has_pending_message(record) && self.at_rest_with_status(record, true, status).is_ok()
    }

    pub(crate) fn auto_handoff_tick(self: &Arc<Self>) {
        self.check_successors();
        let config = self.tunables().handoff;
        if !config.auto {
            let mut state = self.auto_handoffs();
            state.since = None;
            state.due.clear();
            return;
        }
        let since = *self.auto_handoffs().since.get_or_insert_with(now_ms);
        let spared = match self.specs.open_spec_sessions() {
            Ok(spared) => spared,
            Err(e) => {
                self.auto_handoffs().due.clear();
                eprintln!("fw hub: auto handoff: skipped, open specs unreadable: {e}");
                return;
            }
        };
        let (live, candidates): (HashSet<String>, Vec<SessionRecord>) = {
            let store = self.store();
            let sessions = store.sessions();
            let live = sessions
                .iter()
                .filter(|s| running_agent(s))
                .map(|s| s.id.clone())
                .collect();
            let candidates = sessions
                .iter()
                .filter(|s| {
                    running_agent(s)
                        && s.ending.is_none()
                        && s.stale.is_none()
                        && !spared.contains(&s.id)
                })
                .filter(|s| {
                    !sessions.iter().any(|c| {
                        c.continues.as_deref() == Some(s.id.as_str())
                            && c.state == SessionState::Running
                    })
                })
                .cloned()
                .collect();
            (live, candidates)
        };
        self.auto_handoffs().retain(&live);
        let mut due = HashSet::new();
        for record in candidates {
            let Some(context) = self
                .telemetry()
                .snapshot(&record.id)
                .and_then(|snap| snap.context)
                .filter(|c| c.window > 0)
            else {
                continue;
            };
            let window = match record.kind {
                SessionKind::Codex => self.codex_compacts_at(context.window),
                SessionKind::Claude | SessionKind::Gemini | SessionKind::Shell => context.window,
            };
            let soft = effective_limit(config.soft_tokens, config.soft_pct, window);
            let hard = effective_limit(config.hard_tokens, config.hard_pct, window);
            if context.used < soft {
                self.auto_handoffs().under(&record.id);
                continue;
            }
            let Some(detail) = self.telemetry().detail(None, &record.id) else {
                continue;
            };
            let seen = self
                .auto_handoffs()
                .crossed(&record.id, &detail, context.at, since);
            let (threshold, limit) = if context.used >= hard {
                (Threshold::Hard, hard)
            } else {
                (Threshold::Soft, soft)
            };
            let led = self.lead_alive(&record);
            let warned = self.auto_handoffs().warned.contains(&record.id);
            if !worked_since(&detail, seen) || (led && lead_owns(&detail, threshold, warned)) {
                continue;
            }
            let auto = AutoHandoff {
                pct: context.pct.round().clamp(0.0, 100.0) as u32,
                used: context.used,
                limit,
                threshold: threshold.as_str().to_owned(),
            };
            if !led || (threshold == Threshold::Hard && !lead_owns_at_rest(&detail, true)) {
                self.warn_context(&record, &auto);
            }
            if self.auto_handoffs().tried.contains(&record.id) {
                continue;
            }
            if !self.at_boundary(&record, threshold, &detail) {
                if threshold == Threshold::Hard {
                    due.insert(record.id);
                }
                continue;
            }
            self.auto_handoffs().tried.insert(record.id.clone());
            if let Err(e) = self.begin_auto_handoff(&record, auto.clone()) {
                if self.superseded(&record.id) {
                    self.auto_handoffs().tried.remove(&record.id);
                } else {
                    self.auto_handoff_failed(&record, &auto, &e.to_string());
                }
            }
        }
        let mut state = self.auto_handoffs();
        state.due = due;
        state.due_at = Some(std::time::Instant::now());
    }

    pub(crate) fn handoff_goes_first(&self, record: &SessionRecord) -> bool {
        self.auto_handoffs()
            .is_due(&record.id, std::time::Instant::now())
            && self
                .telemetry()
                .detail(None, &record.id)
                .is_some_and(|detail| self.at_boundary(record, Threshold::Hard, &detail))
    }

    fn lead_alive(&self, record: &SessionRecord) -> bool {
        let store = self.store();
        let sessions = store.sessions();
        let Some(lead) = effective_owner(record, sessions) else {
            return false;
        };
        sessions.iter().find(|s| s.id == lead).is_some_and(|s| {
            running_agent(s)
                || s.ending
                    .as_ref()
                    .is_some_and(|e| e.replace.is_some() || e.successor.is_some())
        })
    }

    fn superseded(&self, id: &str) -> bool {
        let ended = match self.store().session(id) {
            Ok(record) => {
                record.ending.is_some()
                    || record.ended.is_some()
                    || record.state != SessionState::Running
            }
            Err(_) => true,
        };
        ended || self.successor_of(id).is_some()
    }

    fn warn_context(&self, record: &SessionRecord, auto: &AutoHandoff) {
        if !self.auto_handoffs().warned.insert(record.id.clone()) {
            return;
        }
        self.tell(
            &record.id,
            &format!(
                "{WARNING_HEAD}{} tokens ({}%, past the {} threshold of {}): \
                 save_state now if your state changed; the hub hands you off at your next \
                 boundary.",
                kilo(auto.used),
                auto.pct,
                auto.threshold,
                kilo(auto.limit)
            ),
        );
    }

    fn has_pending_message(&self, record: &SessionRecord) -> bool {
        self.store().queue(&record.id).is_some_and(|q| {
            q.items
                .iter()
                .any(|i| matches!(i.state, ItemState::Pending | ItemState::Sending { .. }))
        })
    }

    fn waits_for_queue(&self, record: &SessionRecord, threshold: Threshold) -> bool {
        match threshold {
            Threshold::Soft => self.has_pending_message(record),
            Threshold::Hard => {
                let queue = self.store().queue(&record.id).cloned();
                queue.is_some_and(|q| {
                    q.items.iter().any(|i| match i.state {
                        ItemState::Sending { .. } => true,
                        ItemState::Pending => {
                            q.paused
                                || (i.from.is_none() && i.text.starts_with(WARNING_HEAD))
                                || self.queue_runtime().is_editing(&i.id)
                        }
                        _ => false,
                    })
                })
            }
        }
    }

    fn at_boundary(&self, record: &SessionRecord, threshold: Threshold, detail: &Detail) -> bool {
        if detail.snapshot.ask.is_some()
            || self.waits_for_queue(record, threshold)
            || self
                .at_rest_with_status(record, true, self.own_status(&record.id))
                .is_err()
        {
            return false;
        }
        match threshold {
            Threshold::Hard => true,
            Threshold::Soft => step_done_in_last_turn(detail),
        }
    }

    fn begin_auto_handoff(
        self: &Arc<Self>,
        record: &SessionRecord,
        auto: AutoHandoff,
    ) -> Result<(), HubError> {
        let name = {
            let store = self.store();
            let taken: Vec<&str> = store.sessions().iter().map(|s| s.name.as_str()).collect();
            successor_name(&record.name, &taken)
        };
        let name = crate::state::validate_name(&name)?;
        let successor = Successor {
            name,
            kind: None,
            model: None,
            prompt: first_line(&record.name),
            folder: None,
            worktree: None,
            auto: Some(auto),
        };
        let mut pending = super::endings::successor_start(record, &successor);
        self.resolve_in_worktree(&mut pending)?;
        self.start_request(record, &pending)?;
        let owner = self.session_owner(&record.id)?;
        let opener = {
            let store = self.store();
            record
                .opened_by
                .clone()
                .map(|lead| controller(lead, store.sessions()))
        };
        let close = (owner.is_some() && opener == owner).then(|| crate::close::CloseChoices {
            session: Some(crate::close::SessionChoice::Remove),
            ..Default::default()
        });
        let close = self.close_choices(record, close)?;
        self.begin_end(
            record,
            record,
            EndMode::AtRest,
            None,
            DEFAULT_WAIT_MINUTES,
            Some(successor),
            close,
            None,
        )?;
        eprintln!(
            "fw hub: session {}: context high: the hub hands it off",
            record.id
        );
        Ok(())
    }

    pub(super) fn auto_handoff_started(
        &self,
        record: &SessionRecord,
        successor: &str,
        auto: &AutoHandoff,
        prompt_chars: usize,
    ) {
        self.log_hub_event(
            "handoff.auto",
            Some(&record.id),
            serde_json::json!({
                "predecessor": record.id,
                "predecessor_name": record.name,
                "successor": successor,
                "successor_name": self.session_name(successor),
                "context_pct": auto.pct,
                "used_tokens": auto.used,
                "threshold": auto.threshold,
                "threshold_tokens": auto.limit,
                "prompt_chars": prompt_chars,
            }),
        );
    }

    pub(super) fn auto_handoff_failed(
        &self,
        record: &SessionRecord,
        auto: &AutoHandoff,
        why: &str,
    ) {
        eprintln!(
            "fw hub: session {}: automatic handoff failed, it keeps running: {why}",
            record.id
        );
        self.log_hub_event(
            "handoff.auto_failed",
            Some(&record.id),
            serde_json::json!({
                "predecessor": record.id,
                "context_pct": auto.pct,
                "used_tokens": auto.used,
                "threshold": auto.threshold,
                "threshold_tokens": auto.limit,
                "error": why,
            }),
        );
    }
}

pub(crate) fn new_state() -> Mutex<AutoHandoffs> {
    Mutex::new(AutoHandoffs {
        since: Some(now_ms()),
        ..AutoHandoffs::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_fleet_is_checked_once_per_four_seconds() {
        let mut state = AutoHandoffs::default();
        let start = std::time::Instant::now();
        let checks = (0..64)
            .filter(|tick| state.check_due(start + std::time::Duration::from_millis(tick * 250)))
            .count();
        assert_eq!(checks, 4);
    }

    #[test]
    fn a_due_handoff_holds_the_queue_only_while_the_check_keeps_running() {
        let start = std::time::Instant::now();
        let state = AutoHandoffs {
            due: HashSet::from(["s".to_owned()]),
            due_at: Some(start),
            ..AutoHandoffs::default()
        };
        assert!(state.is_due("s", start + DUE_FRESH / 2));
        assert!(!state.is_due("other", start));
        assert!(!state.is_due("s", start + DUE_FRESH));
    }

    #[test]
    fn a_successor_name_counts_up_its_dash_number() {
        assert_eq!(
            successor_name("velocity-enhancements-2", &[]),
            "velocity-enhancements-3"
        );
        assert_eq!(successor_name("lead", &[]), "lead-2");
        assert_eq!(successor_name("lead", &["lead-2"]), "lead-3");
        assert_eq!(successor_name("-7", &[]), "-7-2");
    }

    #[test]
    fn marks_of_sessions_no_longer_running_are_dropped() {
        let mut state = AutoHandoffs::default();
        for id in ["gone", "live"] {
            state.warned.insert(id.into());
            state.tried.insert(id.into());
            state.marks.insert(id.into(), Mark::Over(1));
        }
        state.retain(&HashSet::from(["live".to_owned()]));
        assert_eq!(state.warned, HashSet::from(["live".to_owned()]));
        assert_eq!(state.tried, HashSet::from(["live".to_owned()]));
        assert_eq!(
            state.marks,
            HashMap::from([("live".to_owned(), Mark::Over(1))])
        );
    }

    #[test]
    fn dropping_under_soft_clears_the_warning() {
        let mut state = AutoHandoffs::default();
        state.warned.insert("s".into());
        state.marks.insert("s".into(), Mark::Over(1));
        state.under("s");
        assert!(state.warned.is_empty());
        assert_eq!(state.marks.get("s"), Some(&Mark::Under));
    }

    #[test]
    fn the_lower_of_the_token_and_percent_limits_fires() {
        assert_eq!(effective_limit(Some(200_000), 50, 1_000_000), 200_000);
        assert_eq!(effective_limit(Some(350_000), 75, 1_000_000), 350_000);
        assert_eq!(effective_limit(Some(200_000), 50, 258_400), 129_200);
        assert_eq!(effective_limit(Some(350_000), 75, 258_400), 193_800);
        assert_eq!(kilo(129_200), "129k");
        assert_eq!(kilo(209_600), "210k");
    }

    #[test]
    fn with_no_token_cap_the_percent_of_the_window_fires() {
        let d = crate::config::Handoff::default();
        assert_eq!((d.soft_pct, d.hard_pct), (85, 95));
        assert_eq!((d.soft_tokens, d.hard_tokens), (None, None));
        assert_eq!(effective_limit(None, d.soft_pct, 1_000_000), 850_000);
        assert_eq!(effective_limit(None, d.hard_pct, 1_000_000), 950_000);
        assert_eq!(effective_limit(None, d.soft_pct, 400_000), 340_000);
        assert_eq!(effective_limit(None, d.hard_pct, 400_000), 380_000);
    }
}
