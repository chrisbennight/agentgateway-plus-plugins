//! Whether the service is ready to take checks, served at `GET /ready`: once its schema is
//! applied.

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub struct Health {
    schema_applied: AtomicBool,
}

impl Health {
    pub fn mark_schema_applied(&self) {
        self.schema_applied.store(true, Ordering::SeqCst);
    }

    /// `Ok` when ready, otherwise why not.
    pub fn status(&self) -> Result<(), String> {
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
    fn ready_only_after_the_schema_is_applied() {
        let health = Health::default();
        assert!(health.status().is_err());
        health.mark_schema_applied();
        assert_eq!(health.status(), Ok(()));
    }
}
