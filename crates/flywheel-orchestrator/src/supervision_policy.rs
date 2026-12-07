use std::collections::VecDeque;
use std::fmt;
use std::time::Instant;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RespawnDecision {
    Respawn,
    Exhausted,
}

impl RespawnDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            RespawnDecision::Respawn => "respawn",
            RespawnDecision::Exhausted => "exhausted",
        }
    }
}

impl fmt::Display for RespawnDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SupervisionBudgetError {
    #[error("max_respawns must be >= 0, got {0}")]
    NegativeRespawns(i64),
    #[error("window_seconds must be > 0, got {0}")]
    NonPositiveWindow(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SupervisionBudget {
    max_respawns: u32,
    window_seconds: f64,
}

impl SupervisionBudget {
    pub fn new(max_respawns: i64, window_seconds: f64) -> Result<Self, SupervisionBudgetError> {
        if max_respawns < 0 {
            return Err(SupervisionBudgetError::NegativeRespawns(max_respawns));
        }
        if window_seconds.is_nan() || window_seconds <= 0.0 {
            return Err(SupervisionBudgetError::NonPositiveWindow(window_seconds));
        }
        let max_respawns = u32::try_from(max_respawns).unwrap_or(u32::MAX);
        Ok(Self {
            max_respawns,
            window_seconds,
        })
    }

    pub const fn max_respawns(&self) -> u32 {
        self.max_respawns
    }

    pub const fn window_seconds(&self) -> f64 {
        self.window_seconds
    }

    pub const fn disabled(&self) -> bool {
        self.max_respawns == 0
    }
}

pub type Clock = Box<dyn FnMut() -> f64 + Send>;

pub struct SupervisionPolicy {
    budget: SupervisionBudget,
    clock: Clock,
    deaths: VecDeque<f64>,
}

impl fmt::Debug for SupervisionPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupervisionPolicy")
            .field("budget", &self.budget)
            .field("deaths", &self.deaths)
            .finish_non_exhaustive()
    }
}

impl SupervisionPolicy {
    pub fn new(budget: SupervisionBudget) -> Self {
        let anchor = Instant::now();
        Self::with_clock(budget, Box::new(move || anchor.elapsed().as_secs_f64()))
    }

    pub fn with_clock(budget: SupervisionBudget, clock: Clock) -> Self {
        Self {
            budget,
            clock,
            deaths: VecDeque::new(),
        }
    }

    pub const fn budget(&self) -> &SupervisionBudget {
        &self.budget
    }

    pub fn deaths_in_window(&self) -> usize {
        self.deaths.len()
    }

    pub fn record_death(&mut self) -> RespawnDecision {
        let now = (self.clock)();
        let cutoff = now - self.budget.window_seconds;
        while self.deaths.front().is_some_and(|t| *t <= cutoff) {
            self.deaths.pop_front();
        }
        self.deaths.push_back(now);
        if self.deaths.len() <= self.budget.max_respawns as usize {
            RespawnDecision::Respawn
        } else {
            RespawnDecision::Exhausted
        }
    }

    pub fn reset(&mut self) {
        self.deaths.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn fake_clock() -> (Arc<Mutex<f64>>, Clock) {
        let now = Arc::new(Mutex::new(0.0));
        let handle = Arc::clone(&now);
        (now, Box::new(move || *handle.lock().unwrap()))
    }

    fn budget(max_respawns: i64, window_seconds: f64) -> SupervisionBudget {
        SupervisionBudget::new(max_respawns, window_seconds).unwrap()
    }

    #[test]
    fn window_decays_replenishes_budget() {
        let (now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(3, 10.0), clock);
        for t in [0.0, 1.0, 2.0] {
            *now.lock().unwrap() = t;
            assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        }
        assert_eq!(policy.deaths_in_window(), 3);
        *now.lock().unwrap() = 100.0;
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        assert_eq!(policy.deaths_in_window(), 1);
    }

    #[test]
    fn window_decay_only_prunes_deaths_past_the_edge() {
        let (now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(5, 10.0), clock);
        policy.record_death();
        *now.lock().unwrap() = 6.0;
        policy.record_death();
        assert_eq!(policy.deaths_in_window(), 2);
        *now.lock().unwrap() = 11.0;
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        assert_eq!(policy.deaths_in_window(), 2);
    }

    #[test]
    fn budget_zero_no_respawn() {
        let b = budget(0, 10.0);
        assert!(b.disabled());
        let (_now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(b, clock);
        assert_eq!(policy.record_death(), RespawnDecision::Exhausted);
        assert_eq!(policy.record_death(), RespawnDecision::Exhausted);
    }

    #[test]
    fn nth_death_respawns_and_n_plus_one_exhausts() {
        let (now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(3, 100.0), clock);
        for i in 0..3 {
            *now.lock().unwrap() = i as f64;
            assert_eq!(
                policy.record_death(),
                RespawnDecision::Respawn,
                "death {}",
                i + 1
            );
        }
        *now.lock().unwrap() = 3.0;
        assert_eq!(policy.record_death(), RespawnDecision::Exhausted);
        *now.lock().unwrap() = 4.0;
        assert_eq!(policy.record_death(), RespawnDecision::Exhausted);
    }

    #[test]
    fn single_death_within_window_respawns() {
        let (_now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(1, 10.0), clock);
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        assert!(!policy.budget().disabled());
    }

    #[test]
    fn death_exactly_on_window_edge_has_decayed() {
        let (now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(1, 10.0), clock);
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        *now.lock().unwrap() = 10.0;
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        assert_eq!(policy.deaths_in_window(), 1);
    }

    #[test]
    fn death_just_inside_window_edge_still_counts() {
        let (now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(1, 10.0), clock);
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        *now.lock().unwrap() = 9.999;
        assert_eq!(policy.record_death(), RespawnDecision::Exhausted);
        assert_eq!(policy.deaths_in_window(), 2);
    }

    #[test]
    fn reset_clears_death_history() {
        let (_now, clock) = fake_clock();
        let mut policy = SupervisionPolicy::with_clock(budget(1, 10.0), clock);
        policy.record_death();
        policy.record_death();
        assert_eq!(policy.deaths_in_window(), 2);
        policy.reset();
        assert_eq!(policy.deaths_in_window(), 0);
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
    }

    #[test]
    fn default_clock_is_monotonic() {
        let mut policy = SupervisionPolicy::new(budget(1, 10.0));
        assert_eq!(policy.record_death(), RespawnDecision::Respawn);
        assert_eq!(policy.deaths_in_window(), 1);
        assert!(format!("{policy:?}").contains("SupervisionPolicy"));
    }

    #[test]
    fn budget_validation() {
        assert_eq!(
            SupervisionBudget::new(-1, 10.0),
            Err(SupervisionBudgetError::NegativeRespawns(-1))
        );
        for bad in [0.0, -5.0, f64::NAN] {
            let err = SupervisionBudget::new(1, bad).unwrap_err();
            assert!(
                matches!(err, SupervisionBudgetError::NonPositiveWindow(_)),
                "{bad}"
            );
        }
        assert_eq!(
            SupervisionBudget::new(-1, 10.0).unwrap_err().to_string(),
            "max_respawns must be >= 0, got -1"
        );
        assert_eq!(
            SupervisionBudget::new(1, 0.0).unwrap_err().to_string(),
            "window_seconds must be > 0, got 0"
        );
        let b = budget(2, 1.5);
        assert_eq!(b.max_respawns(), 2);
        assert_eq!(b.window_seconds(), 1.5);
    }

    #[test]
    fn decision_wire_spelling() {
        assert_eq!(RespawnDecision::Respawn.as_str(), "respawn");
        assert_eq!(RespawnDecision::Exhausted.to_string(), "exhausted");
        assert_eq!(
            serde_json::to_string(&RespawnDecision::Exhausted).unwrap(),
            "\"exhausted\""
        );
    }
}
