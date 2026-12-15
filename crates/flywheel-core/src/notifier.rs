use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Debug, Default)]
struct RunState {
    watermark: Mutex<u64>,
    cond: Condvar,
}

impl RunState {
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.watermark
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Debug, Default)]
pub struct RunNotifier {
    runs: Mutex<HashMap<String, Arc<RunState>>>,
}

impl RunNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self, run_id: &str) -> Arc<RunState> {
        let mut runs = self
            .runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = runs.get(run_id) {
            return Arc::clone(state);
        }
        let state = Arc::new(RunState::default());
        runs.insert(run_id.to_owned(), Arc::clone(&state));
        state
    }

    pub fn notify(&self, run_id: &str, sequence: u64) {
        let state = self.state(run_id);
        let mut watermark = state.lock();
        if sequence > *watermark {
            *watermark = sequence;
        }
        state.cond.notify_all();
    }

    pub fn wait(&self, run_id: &str, after: u64, timeout: Duration) -> u64 {
        let state = self.state(run_id);
        let watermark = state.lock();
        if *watermark > after {
            return *watermark;
        }
        let (watermark, _timed_out) = state
            .cond
            .wait_timeout(watermark, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *watermark
    }

    pub fn wake(&self, run_id: &str) {
        let state = self.state(run_id);
        let _guard = state.lock();
        state.cond.notify_all();
    }

    pub fn forget(&self, run_id: &str) {
        let mut runs = self
            .runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.remove(run_id);
    }

    pub fn watermark(&self, run_id: &str) -> u64 {
        let runs = self
            .runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.get(run_id).map_or(0, |state| *state.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn wait_returns_immediately_when_watermark_already_ahead() {
        let notifier = RunNotifier::new();
        notifier.notify("r1", 3);
        let start = Instant::now();
        assert_eq!(notifier.wait("r1", 1, Duration::from_secs(60)), 3);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn wait_times_out_and_returns_current_watermark() {
        let notifier = RunNotifier::new();
        let start = Instant::now();
        assert_eq!(notifier.wait("r1", 0, Duration::from_millis(50)), 0);
        assert!(start.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn notify_wakes_a_blocked_waiter() {
        let notifier = Arc::new(RunNotifier::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let waiter = {
            let notifier = Arc::clone(&notifier);
            thread::spawn(move || {
                entered_tx.send(()).unwrap();
                notifier.wait("r1", 0, Duration::from_secs(60))
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        notifier.notify("r1", 7);
        assert_eq!(waiter.join().unwrap(), 7);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn wake_unblocks_without_advancing_watermark() {
        let notifier = Arc::new(RunNotifier::new());
        notifier.notify("r1", 2);
        let waiter = {
            let notifier = Arc::clone(&notifier);
            thread::spawn(move || notifier.wait("r1", 2, Duration::from_secs(60)))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !waiter.is_finished() {
            assert!(Instant::now() < deadline, "wake never unblocked the waiter");
            notifier.wake("r1");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(waiter.join().unwrap(), 2);
    }

    #[test]
    fn watermark_is_monotonic() {
        let notifier = RunNotifier::new();
        notifier.notify("r1", 5);
        notifier.notify("r1", 2);
        assert_eq!(notifier.wait("r1", 0, Duration::from_millis(10)), 5);
        assert_eq!(notifier.watermark("r1"), 5);
    }

    #[test]
    fn watermarks_are_isolated_per_run() {
        let notifier = RunNotifier::new();
        notifier.notify("r1", 5);
        assert_eq!(notifier.wait("r2", 0, Duration::from_millis(10)), 0);
        assert_eq!(notifier.watermark("r2"), 0);
    }

    #[test]
    fn forget_resets_run_state() {
        let notifier = RunNotifier::new();
        notifier.notify("r1", 5);
        notifier.forget("r1");
        assert_eq!(notifier.wait("r1", 0, Duration::from_millis(10)), 0);
    }
}
