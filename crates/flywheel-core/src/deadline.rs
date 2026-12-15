use std::fmt;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub struct DeadlineExceeded {
    pub ceiling: Duration,
    pub elapsed: Duration,
}

impl DeadlineExceeded {
    pub fn ceiling_seconds(&self) -> f64 {
        self.ceiling.as_secs_f64()
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.elapsed.as_secs_f64()
    }
}

impl fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "deadline of {}s exceeded after {:.6}s",
            self.ceiling_seconds(),
            self.elapsed_seconds()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    started: Instant,
    ceiling: Option<Duration>,
}

impl Deadline {
    pub fn new(ceiling: Duration) -> Self {
        Deadline {
            started: Instant::now(),
            ceiling: Some(ceiling),
        }
    }

    pub fn unbounded() -> Self {
        Deadline {
            started: Instant::now(),
            ceiling: None,
        }
    }

    pub fn from_ceiling(ceiling: Option<Duration>) -> Self {
        Deadline {
            started: Instant::now(),
            ceiling,
        }
    }

    pub fn ceiling(&self) -> Option<Duration> {
        self.ceiling
    }

    pub fn is_bounded(&self) -> bool {
        self.ceiling.is_some()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.ceiling.map(|c| c.saturating_sub(self.elapsed()))
    }

    pub fn is_exceeded(&self) -> bool {
        self.ceiling.is_some_and(|c| self.elapsed() >= c)
    }

    fn exceeded(&self, ceiling: Duration) -> DeadlineExceeded {
        DeadlineExceeded {
            ceiling,
            elapsed: self.elapsed(),
        }
    }

    pub async fn bound<F: Future>(&self, future: F) -> Result<F::Output, DeadlineExceeded> {
        let Some(ceiling) = self.ceiling else {
            return Ok(future.await);
        };
        let remaining = ceiling.saturating_sub(self.elapsed());
        if remaining.is_zero() {
            return Err(self.exceeded(ceiling));
        }
        match tokio::time::timeout(remaining, future).await {
            Ok(output) => Ok(output),
            Err(_) => Err(self.exceeded(ceiling)),
        }
    }
}

pub async fn run_with_deadline<F: Future>(
    future: F,
    ceiling: Duration,
) -> Result<F::Output, DeadlineExceeded> {
    Deadline::new(ceiling).bound(future).await
}

pub async fn stream_with_deadline<T, S, K>(
    ceiling: Duration,
    mut next: S,
    mut sink: K,
) -> Result<(), DeadlineExceeded>
where
    S: AsyncFnMut() -> Option<T>,
    K: FnMut(T),
{
    let deadline = Deadline::new(ceiling);
    while let Some(item) = deadline.bound(next()).await? {
        sink(item);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use tokio::time::sleep;

    const CEILING: Duration = Duration::from_millis(50);
    const EPSILON: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn future_sleeping_past_ceiling_is_cut_off() {
        let started = Instant::now();
        let err = run_with_deadline(sleep(Duration::from_secs(3600)), CEILING)
            .await
            .unwrap_err();
        assert!(started.elapsed() < CEILING + EPSILON);
        assert_eq!(err.ceiling, CEILING);
        assert!(err.elapsed >= CEILING);
        assert!(
            err.to_string()
                .starts_with("deadline of 0.05s exceeded after ")
        );
    }

    #[tokio::test]
    async fn future_completing_before_ceiling_returns_its_value() {
        let value = run_with_deadline(async { "done" }, CEILING).await.unwrap();
        assert_eq!(value, "done");
    }

    #[tokio::test]
    async fn inner_error_propagates_unchanged_not_as_deadline() {
        let inner: Result<(), &str> = run_with_deadline(async { Err("boom") }, CEILING)
            .await
            .expect("completed within the ceiling");
        assert_eq!(inner, Err("boom"));
    }

    #[tokio::test]
    async fn forever_yielding_stream_is_cut_off_by_wall_clock() {
        let started = Instant::now();
        let mut i: u64 = 0;
        let mut seen = 0usize;
        let err = stream_with_deadline(
            CEILING,
            async || {
                i += 1;
                sleep(Duration::from_millis(1)).await;
                Some(i)
            },
            |_item| seen += 1,
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < CEILING + EPSILON);
        assert!(seen > 0, "items really streamed before the deadline fired");
        assert_eq!(err.ceiling, CEILING);
    }

    #[tokio::test]
    async fn wedged_next_is_cut_off() {
        let (tx, mut rx) = mpsc::channel::<u8>(4);
        tx.send(0).await.unwrap();
        let started = Instant::now();
        let mut collected = Vec::new();
        let err = stream_with_deadline(CEILING, async || rx.recv().await, |v| collected.push(v))
            .await
            .unwrap_err();
        assert!(started.elapsed() < CEILING + EPSILON);
        assert_eq!(collected, vec![0]);
        assert_eq!(err.ceiling, CEILING);
        drop(tx);
    }

    #[tokio::test]
    async fn finite_stream_within_ceiling_yields_all_items() {
        let (tx, mut rx) = mpsc::channel::<u8>(4);
        for v in 0..3 {
            tx.send(v).await.unwrap();
        }
        drop(tx);
        let mut collected = Vec::new();
        stream_with_deadline(CEILING, async || rx.recv().await, |v| collected.push(v))
            .await
            .unwrap();
        assert_eq!(collected, vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn bound_rejects_without_polling_once_exceeded() {
        let deadline = Deadline::new(CEILING);
        assert!(!deadline.is_exceeded());
        let remaining = deadline.remaining().unwrap();
        assert!(remaining <= CEILING && !remaining.is_zero());
        sleep(CEILING * 2).await;
        assert!(deadline.is_exceeded());
        assert_eq!(deadline.remaining(), Some(Duration::ZERO));
        let mut polled = false;
        let err = deadline
            .bound(async {
                polled = true;
            })
            .await
            .unwrap_err();
        assert!(!polled);
        assert_eq!(err.ceiling, CEILING);
        assert!(err.elapsed >= CEILING * 2);
    }

    #[tokio::test]
    async fn unbounded_deadline_never_fires() {
        let deadline = Deadline::unbounded();
        assert!(!deadline.is_bounded());
        assert_eq!(deadline.remaining(), None);
        sleep(CEILING * 2).await;
        assert!(!deadline.is_exceeded());
        let value = deadline
            .bound(async {
                sleep(CEILING * 2).await;
                7
            })
            .await
            .unwrap();
        assert_eq!(value, 7);
        assert_eq!(Deadline::from_ceiling(None).ceiling(), None);
        assert_eq!(
            Deadline::from_ceiling(Some(CEILING)).ceiling(),
            Some(CEILING)
        );
    }
}
