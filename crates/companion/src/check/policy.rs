//! Whether a caller may use a model: the policy stage.
//!
//! The Cedar policy service is not connected yet. Until it is, the only policy is
//! [`AllowSignedIn`], which the settings must name explicitly because it allows more than a real
//! policy would. The Cedar stage will implement [`PolicyStage`] by asking the policy service over
//! AuthZEN on every gateway check and every server attempt.

use crate::Error;
use crate::check::identity::Caller;
use crate::check::pipeline::{PolicyStage, Target, Verdict};

/// Every signed-in caller may use every model that has a server group.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllowSignedIn;

impl PolicyStage for AllowSignedIn {
    async fn authorize(&self, _caller: &Caller, _target: &Target<'_>) -> Result<Verdict, Error> {
        Ok(Verdict::Allow)
    }
}
