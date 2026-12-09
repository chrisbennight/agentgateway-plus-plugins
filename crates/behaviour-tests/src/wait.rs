//! Bounded waiting, and a gate that holds a fake server's answers until the test opens it.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout as within};

/// A gate that a fake server's answers can wait at until the test opens it. Clones share one
/// gate, and once open it stays open.
#[derive(Clone, Debug)]
pub struct Gate(Arc<watch::Sender<bool>>);

impl Default for Gate {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }
}

impl Gate {
    /// Opens the gate, releasing everything waiting at it now or later.
    pub fn open(&self) {
        self.0.send_replace(true);
    }

    /// Waits until the gate is open.
    pub async fn passed(&self) {
        // Waiting fails only when the sender is dropped, and `self` holds it, so the result
        // carries nothing to handle.
        let _ = self.0.subscribe().wait_for(|open| *open).await;
    }
}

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
    async fn a_gate_holds_until_opened_and_then_stays_open() {
        let gate = Gate::default();
        let waiting = tokio::spawn({
            let gate = gate.clone();
            async move { gate.passed().await }
        });
        sleep(Duration::from_millis(50)).await;
        assert!(
            !waiting.is_finished(),
            "the gate let a waiter through before it was opened"
        );
        gate.open();
        within(SHORT, waiting)
            .await
            .expect("opening the gate releases a waiter")
            .expect("the waiter does not panic");
        within(SHORT, gate.passed())
            .await
            .expect("an open gate lets a later waiter straight through");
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
