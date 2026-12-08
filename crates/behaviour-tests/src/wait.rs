//! Bounded waiting.

use std::future::Future;
use std::time::Duration;

use tokio::time::{Instant, sleep};

/// Calls `check` every `interval` until it returns `Some`, and returns that value.
///
/// Returns `None` if `timeout` passes first. `check` always runs at least once.
pub async fn poll_until<T, F, Fut>(timeout: Duration, interval: Duration, mut check: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check().await {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(interval).await;
    }
}
