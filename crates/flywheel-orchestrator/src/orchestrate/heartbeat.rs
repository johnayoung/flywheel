use crate::claims::{ClaimStore, ClaimStoreError, TaskClaim};
use flywheel_core::invoker_client::Clock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct ClaimHeartbeat {
    claims: Arc<dyn ClaimStore>,
    claim: Arc<Mutex<TaskClaim>>,
    lease_seconds: f64,
    now: Clock,
    lost: Arc<AtomicBool>,
    finished: Arc<(Mutex<bool>, Condvar)>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
    interval: Duration,
}

impl std::fmt::Debug for ClaimHeartbeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimHeartbeat")
            .field(
                "task_id",
                &self.claim.lock().map(|c| c.task_id.clone()).ok(),
            )
            .field("lost", &self.lost.load(Ordering::SeqCst))
            .field("interval", &self.interval)
            .finish()
    }
}

impl ClaimHeartbeat {
    pub fn start(
        claims: Arc<dyn ClaimStore>,
        claim: TaskClaim,
        lease_seconds: f64,
        interval: f64,
        now: Clock,
    ) -> std::io::Result<Self> {
        let interval = Duration::from_secs_f64(interval.max(0.001));
        let claim = Arc::new(Mutex::new(claim));
        let lost = Arc::new(AtomicBool::new(false));
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread = {
            let claims = Arc::clone(&claims);
            let now = Arc::clone(&now);
            let claim = Arc::clone(&claim);
            let lost = Arc::clone(&lost);
            let finished = Arc::clone(&finished);
            let name = format!(
                "flywheel-lease-{}",
                claim.lock().map(|c| c.task_id.clone()).unwrap_or_default()
            );
            thread::Builder::new().name(name).spawn(move || {
                loop {
                    match stop_rx.recv_timeout(interval) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    let Ok(mut current) = claim.lock() else {
                        break;
                    };
                    match claims.renew_claim(&current, now(), lease_seconds) {
                        Ok(renewed) => *current = renewed,
                        Err(ClaimStoreError::ClaimLost(_)) => {
                            lost.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(_) => continue,
                    }
                }
                let (done, cv) = &*finished;
                if let Ok(mut guard) = done.lock() {
                    *guard = true;
                }
                cv.notify_all();
            })?
        };
        Ok(Self {
            claims,
            claim,
            lease_seconds,
            now,
            lost,
            finished,
            stop: Some(stop_tx),
            thread: Some(thread),
            interval,
        })
    }

    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    pub fn confirm(&self) -> Result<bool, ClaimStoreError> {
        if self.lost() {
            return Ok(false);
        }
        let mut current = self.claim.lock().map_err(|_| ClaimStoreError::Poisoned)?;
        match self
            .claims
            .renew_claim(&current, (self.now)(), self.lease_seconds)
        {
            Ok(renewed) => {
                *current = renewed;
                Ok(true)
            }
            Err(ClaimStoreError::ClaimLost(_)) => {
                self.lost.store(true, Ordering::SeqCst);
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    pub fn latest(&self) -> TaskClaim {
        self.claim
            .lock()
            .map(|c| c.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub fn stop(mut self) -> TaskClaim {
        self.signal_stop();
        let (done, cv) = &*self.finished;
        if let Ok(guard) = done.lock() {
            let _ = cv.wait_timeout_while(guard, self.interval + Duration::from_secs(1), |d| !*d);
        }
        if let Some(thread) = self.thread.take()
            && thread.is_finished()
        {
            let _ = thread.join();
        }
        self.latest()
    }

    fn signal_stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Drop for ClaimHeartbeat {
    fn drop(&mut self) {
        self.signal_stop();
    }
}
