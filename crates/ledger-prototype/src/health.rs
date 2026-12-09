//! Whether the service is ready to take checks, served at `GET /ready`.
//!
//! The service is ready once its schema is applied, and stops being ready for good if it could
//! not record that a caller was refused after an allow record had already been written: the audit
//! log would then end with an allow the caller never received, which needs a person to look.

use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub struct Health {
    schema_applied: AtomicBool,
    failure: Mutex<Option<String>>,
}

impl Health {
    pub fn mark_schema_applied(&self) {
        self.schema_applied.store(true, Ordering::SeqCst);
    }

    /// Marks the service as not ready, keeping the first reason given.
    pub fn mark_failed(&self, reason: String) {
        tracing::error!(%reason, "the service is no longer ready");
        // A panic while holding this lock cannot leave the value half written.
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        failure.get_or_insert(reason);
    }

    /// `Ok` when ready, otherwise why not.
    pub fn status(&self) -> Result<(), String> {
        if let Some(reason) = &*self.failure.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(reason.clone());
        }
        if self.schema_applied.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("the schema is not applied yet".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_only_after_the_schema_and_never_again_after_a_failure() {
        let health = Health::default();
        assert!(health.status().is_err());
        health.mark_schema_applied();
        assert_eq!(health.status(), Ok(()));
        health.mark_failed("first".to_owned());
        health.mark_failed("second".to_owned());
        assert_eq!(health.status(), Err("first".to_owned()));
    }
}
