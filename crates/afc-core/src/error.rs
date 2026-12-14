//! Typed error taxonomy for Always Factory Coding (`afc-core`).

use thiserror::Error;

use crate::ir::{ReasoningEffort, StopReason, TurnResponse};

/// Convenience result alias for `afc-core` operations.
pub type AfcResult<T> = Result<T, AfcError>;

/// Structured, fail-closed error taxonomy shared across core, adapters, and handlers.
#[derive(Debug, Error)]
pub enum AfcError {
    /// A received response rejected by an adapter, retaining neutral receipt metadata
    /// so the runner accounts for usage before returning the underlying failure.
    /// `response.items` must be empty: rejected actions are never executable.
    #[error("{source}")]
    RejectedResponse {
        response: Box<TurnResponse>,
        #[source]
        source: Box<AfcError>,
    },
    /// Protocol or schema invariant violation (e.g., invalid tool call, duplicate `call_id`,
    /// text-only turn, `finish` combined with other tool calls, or invalid history).
    #[error("invalid protocol: {0}")]
    InvalidProtocol(String),

    /// Backend or model returned a different model identifier than requested.
    #[error("model mismatch: requested '{requested}', returned '{returned}'")]
    ModelMismatch { requested: String, returned: String },

    /// Adapter or backend cannot honor or confirm the explicitly requested `ReasoningEffort`.
    #[error("unsupported reasoning effort '{effort}' for adapter '{adapter}': {reason}")]
    UnsupportedReasoningEffort {
        effort: ReasoningEffort,
        adapter: String,
        reason: String,
    },

    /// Model response did not reach a completed terminal state.
    #[error("incomplete model response ({stop_reason:?}): {message}")]
    IncompleteResponse {
        stop_reason: StopReason,
        message: String,
    },

    /// Request, context, or metered budget ceiling was exceeded.
    #[error("{}", format_budget_exceeded(*.actual_bytes, *.max_bytes, message))]
    BudgetExceeded {
        actual_bytes: usize,
        max_bytes: usize,
        message: String,
    },

    /// Authentication failed or credentials were rejected.
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// Request denied by charter or model allowlist policy.
    #[error("charter denied: {0}")]
    CharterDenied(String),

    /// Network, HTTP, or upstream model transport failure with explicit retryability.
    #[error("transport error (retryable={retryable}): {message}")]
    Transport { retryable: bool, message: String },

    /// Command execution failure.
    #[error("execution error: {0}")]
    Execution(String),

    /// Read-only scout or review worker mutated the workspace.
    #[error("read-only violation ({} path(s)): {message}", modified_paths.len())]
    ReadOnlyViolation {
        modified_paths: Vec<String>,
        message: String,
    },

    /// Parallel slice worker modified one or more paths outside its assigned `owned_paths`.
    #[error("slice scope violation in '{slice_id}' ({} path(s)): {message}", out_of_scope_paths.len())]
    SliceScopeViolation {
        slice_id: String,
        out_of_scope_paths: Vec<String>,
        message: String,
    },

    /// Underlying filesystem or OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Operation cancelled by caller or operator.
    #[error("cancelled: {0}")]
    Cancelled(String),
}

impl AfcError {
    /// Returns a stable machine-readable error code for structured JSON responses.
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::RejectedResponse { source, .. } => source.error_code(),
            Self::InvalidProtocol(_) => "invalid_protocol",
            Self::ModelMismatch { .. } => "model_mismatch",
            Self::UnsupportedReasoningEffort { .. } => "unsupported_reasoning_effort",
            Self::IncompleteResponse { .. } => "incomplete_response",
            Self::BudgetExceeded { .. } => "budget_exceeded",
            Self::Unauthorized(_) => "unauthorized",
            Self::CharterDenied(_) => "charter_denied",
            Self::Transport {
                retryable: true, ..
            } => "transport_retryable",
            Self::Transport {
                retryable: false, ..
            } => "transport_error",
            Self::Execution(_) => "execution_error",
            Self::ReadOnlyViolation { .. } => "read_only_violation",
            Self::SliceScopeViolation { .. } => "slice_scope_violation",
            Self::Io(_) => "io_error",
            Self::Cancelled(_) => "cancelled",
        }
    }

    /// Maps the error to an HTTP status code suitable for gateway/handler boundaries.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::RejectedResponse { source, .. } => source.http_status(),
            Self::InvalidProtocol(_) | Self::UnsupportedReasoningEffort { .. } => 400,
            Self::Unauthorized(_) => 401,
            Self::CharterDenied(_) => 403,
            Self::ReadOnlyViolation { .. } | Self::SliceScopeViolation { .. } => 409,
            Self::BudgetExceeded { .. } => 413,
            Self::Cancelled(_) => 499,
            Self::ModelMismatch { .. }
            | Self::IncompleteResponse { .. }
            | Self::Transport {
                retryable: false, ..
            } => 502,
            Self::Transport {
                retryable: true, ..
            } => 503,
            Self::Execution(_) | Self::Io(_) => 500,
        }
    }

    /// Returns `true` only when the error explicitly indicates a retryable transport condition.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Transport {
                retryable: true,
                ..
            }
        )
    }
}

fn format_budget_exceeded(actual_bytes: usize, max_bytes: usize, message: &str) -> String {
    if actual_bytes == 0 && max_bytes == 0 {
        format!("budget exceeded: {message}")
    } else {
        format!("budget exceeded ({actual_bytes} > {max_bytes} bytes): {message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_exceeded_omits_zero_byte_placeholder_for_non_byte_ceilings() {
        let credit_err = AfcError::BudgetExceeded {
            actual_bytes: 0,
            max_bytes: 0,
            message: "insufficient credits".to_string(),
        };
        assert_eq!(
            credit_err.to_string(),
            "budget exceeded: insufficient credits"
        );

        let byte_err = AfcError::BudgetExceeded {
            actual_bytes: 2048,
            max_bytes: 1024,
            message: "request envelope too large".to_string(),
        };
        assert_eq!(
            byte_err.to_string(),
            "budget exceeded (2048 > 1024 bytes): request envelope too large"
        );
    }
}
