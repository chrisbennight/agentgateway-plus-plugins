//! Bounded waiting.

use std::future::Future;
use std::time::Duration;

use tokio::time::{Instant, sleep, timeout as within};

/// Calls `check` every `interval` until it returns `Some`, and returns that value.
///
/// Returns `None` once `timeout` has passed. A check still running at the deadline is cancelled,
/// and a success that arrives after the deadline does not count, so the wait never runs past
/// `timeout`. `check` always runs at least once.
///
/// Cancelling a check drops its future, so checks must not block the thread they run on; use
/// `tokio::process` or other async operations inside them.
pub async fn poll_until<T, F, Fut>(timeout: Duration, interval: Duration, mut check: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match within(remaining, check()).await {
            Ok(Some(value)) if Instant::now() <= deadline => return Some(value),
            // The check succeeded too late, or did not finish in time.
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        sleep(interval.min(remaining)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn returns_the_first_success() {
        let mut calls = 0;
        let result = poll_until(SHORT, Duration::from_millis(10), || {
            calls += 1;
            let value = (calls == 3).then_some(calls);
            async move { value }
        })
        .await;
        assert_eq!(result, Some(3));
    }

    #[tokio::test]
    async fn gives_up_on_a_check_that_never_finishes() {
        let started = Instant::now();
        let result = poll_until(SHORT, Duration::from_millis(10), || {
            std::future::pending::<Option<()>>()
        })
        .await;
        assert_eq!(result, None);
        assert!(
            started.elapsed() < SHORT * 3,
            "waited {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn ignores_a_success_after_the_deadline() {
        let result = poll_until(SHORT, Duration::from_millis(10), || async {
            // Ignores cancellation for long enough to finish after the deadline.
            std::thread::sleep(SHORT * 2);
            Some(())
        })
        .await;
        assert_eq!(result, None);
    }
}
