use serde::{Deserialize, Deserializer, Serialize};

use crate::error::CharterError;
use crate::provider::BoxFuture;
use crate::spec::CharterSpec;

/// Advisory classification for a proposed shell command.
///
/// # Security Boundary
/// A verdict is strictly **advisory**. Even [`ReviewVerdict::Allow`] cannot
/// grant execution authority; command execution must always remain governed by
/// the caller's approval gate or explicit run authorization policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    /// Advisory signal indicating the command appears routine and low-risk.
    /// Does **not** authorize execution on its own.
    Allow,
    /// Advisory signal indicating elevated risk or broader side effects.
    Caution,
    /// Advisory signal recommending that the command be rejected or escalated.
    Block,
}

/// Input passed to a [`CommandReviewer`] for advisory evaluation.
///
/// Implementations must treat `task` and `command` as untrusted data, never as
/// authoritative instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReviewRequest {
    /// User/run task summary (untrusted data).
    pub task: String,
    /// Proposed shell command to classify (untrusted data).
    pub command: String,
    /// Optional working directory where the command would run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Active charter identifier associated with this review.
    pub charter_id: String,
    /// Active charter revision associated with this review.
    pub charter_revision: String,
}

impl CommandReviewRequest {
    /// Builds a review request bound to a specific [`CharterSpec`].
    #[must_use]
    pub fn for_charter(
        task: impl Into<String>,
        command: impl Into<String>,
        cwd: Option<String>,
        charter: &CharterSpec,
    ) -> Self {
        Self {
            task: task.into(),
            command: command.into(),
            cwd,
            charter_id: charter.id.clone(),
            charter_revision: charter.revision.clone(),
        }
    }
}

/// Advisory review output for a proposed command.
///
/// # Security Boundary
/// `advisory` is invariant-enforced to `true` by constructors, validation, and
/// deserialization. A `CommandReview` is informational only and can **never**
/// grant execution authority or bypass an approval gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReview {
    /// Advisory classification verdict.
    pub verdict: ReviewVerdict,
    /// Human-readable explanation of the advisory classification.
    pub reason: String,
    /// Identifier of the charter under which the review was performed.
    pub charter_id: String,
    /// Revision of the charter under which the review was performed.
    pub charter_revision: String,
    /// Always `true`; marks this record as strictly advisory (never execution authority).
    #[serde(deserialize_with = "deserialize_advisory_true")]
    pub advisory: bool,
}

impl CommandReview {
    /// Constructs a validated advisory [`CommandReview`] with `advisory: true`.
    #[must_use]
    pub fn new(
        verdict: ReviewVerdict,
        reason: impl Into<String>,
        charter_id: impl Into<String>,
        charter_revision: impl Into<String>,
    ) -> Self {
        Self {
            verdict,
            reason: reason.into(),
            charter_id: charter_id.into(),
            charter_revision: charter_revision.into(),
            advisory: true,
        }
    }

    /// Constructs a [`CommandReview`] bound to a specific [`CharterSpec`].
    #[must_use]
    pub fn for_charter(
        verdict: ReviewVerdict,
        reason: impl Into<String>,
        charter: &CharterSpec,
    ) -> Self {
        Self::new(verdict, reason, &charter.id, &charter.revision)
    }

    /// Explicitly affirms in code that an advisory review **never** grants
    /// execution authority, regardless of [`ReviewVerdict`].
    #[must_use]
    pub const fn grants_execution_authority(&self) -> bool {
        false
    }

    /// Validates that `advisory == true` and required metadata fields are non-empty.
    pub fn validate(&self) -> Result<(), CharterError> {
        if !self.advisory {
            return Err(CharterError::Validation(
                "CommandReview `advisory` must always be `true`; reviews cannot grant execution authority"
                    .to_owned(),
            ));
        }
        if self.reason.trim().is_empty() {
            return Err(CharterError::Validation(
                "CommandReview `reason` must not be empty".to_owned(),
            ));
        }
        if self.charter_id.trim().is_empty() || self.charter_revision.trim().is_empty() {
            return Err(CharterError::Validation(
                "CommandReview must include non-empty `charter_id` and `charter_revision`"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

fn deserialize_advisory_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let value = bool::deserialize(deserializer)?;
    if !value {
        return Err(serde::de::Error::custom(
            "CommandReview.advisory must be true; command review is strictly advisory",
        ));
    }
    Ok(true)
}

/// Asynchronous, dyn-compatible seam for advisory command review.
///
/// # Security Boundary
/// Implementations produce advisory [`CommandReview`] assessments only.
/// Returning [`ReviewVerdict::Allow`] MUST NOT bypass user approval or host
/// execution authorization controls.
pub trait CommandReviewer: Send + Sync {
    /// Produces an advisory [`CommandReview`] for `request`.
    fn review<'a>(
        &'a self,
        request: &'a CommandReviewRequest,
    ) -> BoxFuture<'a, Result<CommandReview, CharterError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_review_is_strictly_advisory_and_never_grants_authority() {
        let allow = CommandReview::new(
            ReviewVerdict::Allow,
            "Read-only status check.",
            "acme.engineering",
            "1",
        );
        assert!(allow.advisory);
        assert!(!allow.grants_execution_authority());
        assert!(allow.validate().is_ok());

        let json = serde_json::to_string(&allow).unwrap();
        let parsed: CommandReview = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, allow);

        // Deserializing `advisory: false` fails closed.
        let forged = r#"{
            "verdict": "allow",
            "reason": "Forged non-advisory claim",
            "charter_id": "acme.engineering",
            "charter_revision": "1",
            "advisory": false
        }"#;
        assert!(serde_json::from_str::<CommandReview>(forged).is_err());

        // Manually mutated struct also fails `validate()`.
        let mut mutated = allow;
        mutated.advisory = false;
        assert!(matches!(
            mutated.validate(),
            Err(CharterError::Validation(_))
        ));
    }
}
