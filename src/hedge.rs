//! Racing copies of a request whose upstream sometimes never answers.

use std::future::Future;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::{Instant, sleep_until};

use crate::error::ProxyError;

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// a fresh copy starts when none has answered for this long
    pub hedge_after: Duration,
    pub budget: Duration,
    pub max_attempts: u32,
    /// a failed copy is replaced after this pause
    pub retry_pause: Duration,
}

/// The first answer among copies of `call` started `hedge_after` apart; the rest are dropped, which cancels them.
/// A refusal (a 4xx other than 429) is returned at once; other failures are retried within the budget.
pub async fn hedged<T, F, Fut>(policy: Policy, mut call: F) -> Result<T, ProxyError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ProxyError>>,
{
    let deadline = Instant::now() + policy.budget;
    let mut next_start = Instant::now();
    let mut running = FuturesUnordered::new();
    let mut attempts = 0;
    let mut last_error = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if now >= next_start && attempts < policy.max_attempts {
            attempts += 1;
            running.push(call());
            next_start = now + policy.hedge_after;
            if attempts > 1 {
                tracing::warn!("hedged call: attempt {attempts} ({} in flight)", running.len());
            }
        }
        if running.is_empty() && attempts >= policy.max_attempts {
            break;
        }
        let wake = if attempts >= policy.max_attempts { deadline } else { next_start.min(deadline) };
        tokio::select! {
            Some(result) = running.next(), if !running.is_empty() => match result {
                Ok(answer) => return Ok(answer),
                Err(error) if !error.retryable() => return Err(error),
                Err(error) => {
                    next_start = next_start.min(Instant::now() + policy.retry_pause);
                    last_error = Some(error);
                }
            },
            () = sleep_until(wake) => {}
        }
    }
    Err(last_error.unwrap_or_else(|| ProxyError::transport(format!("no answer in {:?} over {attempts} attempts", policy.budget))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    const POLICY: Policy =
        Policy { hedge_after: Duration::from_secs(20), budget: Duration::from_secs(55), max_attempts: 5, retry_pause: Duration::from_secs(1) };

    /// Counts calls, and copies dropped before they finished.
    #[derive(Default, Clone)]
    struct FakeUpstream {
        calls: Arc<AtomicU32>,
        cancelled: Arc<AtomicU32>,
    }

    struct OnDrop(Arc<AtomicU32>, bool);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            if !self.1 {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    enum Behaviour {
        Hang,
        Fail(ProxyError),
        Answer,
    }

    impl FakeUpstream {
        fn call(&self, behaviours: &[fn() -> Behaviour]) -> impl Future<Output = Result<&'static str, ProxyError>> + use<> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) as usize;
            let behaviour = behaviours[n.min(behaviours.len() - 1)]();
            let cancelled = self.cancelled.clone();
            async move {
                let mut guard = OnDrop(cancelled, false);
                let result = match behaviour {
                    Behaviour::Hang => std::future::pending().await,
                    Behaviour::Fail(e) => Err(e),
                    Behaviour::Answer => Ok("answer"),
                };
                guard.1 = true;
                result
            }
        }

        fn counts(&self) -> (u32, u32) {
            (self.calls.load(Ordering::SeqCst), self.cancelled.load(Ordering::SeqCst))
        }
    }

    async fn run(behaviours: &'static [fn() -> Behaviour]) -> (Result<&'static str, ProxyError>, (u32, u32)) {
        let fake = FakeUpstream::default();
        let result = hedged(POLICY, || fake.call(behaviours)).await;
        (result, fake.counts())
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_call_is_raced_and_the_loser_cancelled() {
        let (result, counts) = run(&[|| Behaviour::Hang, || Behaviour::Answer]).await;
        assert_eq!(result.unwrap(), "answer");
        assert_eq!(counts, (2, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_answer_is_not_duplicated() {
        let (result, counts) = run(&[|| Behaviour::Answer]).await;
        assert_eq!(result.unwrap(), "answer");
        assert_eq!(counts, (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_call_is_retried_after_a_pause_not_a_hedge_interval() {
        let started = Instant::now();
        let (result, counts) = run(&[|| Behaviour::Fail(ProxyError::new(500, "boom")), || Behaviour::Answer]).await;
        assert_eq!(result.unwrap(), "answer");
        assert_eq!(counts.0, 2);
        assert_eq!(started.elapsed(), POLICY.retry_pause);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_not_retried() {
        let (result, counts) = run(&[|| Behaviour::Fail(ProxyError::new(400, "prompt is too long")), || Behaviour::Answer]).await;
        assert_eq!(result.unwrap_err().status, Some(400));
        assert_eq!(counts.0, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn hedging_is_bounded_by_the_budget() {
        // 20 s apart within 55 s: copies at 0, 20 and 40 s
        let started = Instant::now();
        let (result, counts) = run(&[|| Behaviour::Hang]).await;
        assert!(result.unwrap_err().status.is_none());
        assert_eq!(counts, (3, 3));
        assert_eq!(started.elapsed(), POLICY.budget);
    }

    #[tokio::test(start_paused = true)]
    async fn hedging_stops_at_the_attempt_cap() {
        let fake = FakeUpstream::default();
        let policy = Policy { hedge_after: Duration::from_secs(1), ..POLICY };
        let result = hedged(policy, || fake.call(&[|| Behaviour::Hang])).await;
        assert!(result.is_err());
        assert_eq!(fake.counts(), (POLICY.max_attempts, POLICY.max_attempts));
    }
}
