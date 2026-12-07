use super::{GraderRun, GraderSpec};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct GradeRequest<'a> {
    pub dir: &'a Path,
    pub graders: &'a [GraderSpec],
    pub timeout: Duration,
    pub tail_bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    Cancelled,
    Failed(String),
}

pub trait GraderRunner: Send + Sync + 'static {
    fn name(&self) -> String;

    fn run(
        &self,
        request: &GradeRequest<'_>,
        cancel: &Cancel,
    ) -> Result<Vec<GraderRun>, RunnerError>;
}

#[derive(Debug, Default)]
pub struct GradingControl {
    state: Mutex<ControlState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct ControlState {
    paused: bool,
    stopped: bool,
    active: Vec<Cancel>,
}

impl GradingControl {
    fn lock(&self) -> std::sync::MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn pause(&self) {
        let mut state = self.lock();
        state.paused = true;
        for cancel in &state.active {
            cancel.cancel();
        }
    }

    pub fn resume(&self) {
        self.lock().paused = false;
        self.changed.notify_all();
    }

    pub fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        for cancel in &state.active {
            cancel.cancel();
        }
        drop(state);
        self.changed.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    pub(crate) fn begin(&self, wait: Duration) -> Option<Cancel> {
        let mut state = self.lock();
        let deadline = std::time::Instant::now() + wait;
        while state.paused && !state.stopped {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if state.stopped || state.paused {
            return None;
        }
        let cancel = Cancel::new();
        state.active.push(cancel.clone());
        Some(cancel)
    }

    pub(crate) fn end(&self, cancel: &Cancel) {
        self.lock().active.retain(|c| !c.same(cancel));
    }
}
