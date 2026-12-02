use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by `afc-charter` operations.
#[derive(Debug, Error)]
pub enum CharterError {
    /// A charter specification or review failed structural validation.
    #[error("charter validation error: {0}")]
    Validation(String),

    /// A requested model is not permitted by the active charter's allowlist.
    #[error(
        "model `{model}` is not permitted by charter `{charter_id}` revision `{charter_revision}`"
    )]
    ModelNotPermitted {
        model: String,
        charter_id: String,
        charter_revision: String,
    },

    /// A charter receipt did not match the canonical rendered charter.
    #[error("charter receipt mismatch: expected `{expected}`, got `{actual}`")]
    ReceiptMismatch { expected: String, actual: String },

    /// Charter content was duplicated or smuggled into a non-charter prompt channel.
    #[error("charter duplication detected in `{channel}` channel: {detail}")]
    DuplicateCharter {
        channel: &'static str,
        detail: String,
    },

    /// The required code-space protocol channel was empty or whitespace-only.
    #[error("protocol channel must not be empty")]
    EmptyProtocol,

    /// An explicit extra project instructions file could not be found.
    #[error("project instructions file not found: {}", path.display())]
    InstructionsNotFound { path: PathBuf },

    /// Loaded project instructions exceeded the configured total byte cap.
    #[error("project instructions exceed maximum size ({total_bytes} bytes > {max_bytes} bytes)")]
    InstructionsSizeExceeded { total_bytes: u64, max_bytes: u64 },

    /// A charter provider failed to resolve a charter for the given context.
    #[error("charter provider error: {0}")]
    Provider(String),

    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
