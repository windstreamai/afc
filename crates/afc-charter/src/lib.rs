//! Deployable Charter SDK for `afc` (Always Factory Coding).
//!
//! `afc-charter` is a zero-coupling leaf crate usable on both clients and servers:
//! - [`CharterSpec`] & [`CharterReceipt`]: declarative charter contract, deterministic
//!   canonical rendering, lowercase hex SHA-256 provenance receipts, and fail-closed
//!   model allowlist enforcement.
//! - [`CharterProvider`] & [`SyncCharterProvider`]: pluggable sync/async charter
//!   resolution with explicit [`CharterAuthorityMode`] separation between
//!   `ClientBundled` behavior and `ServerResolved` session/organization policy.
//! - [`PromptComposer`] & [`ComposedChannels`]: 3-channel prompt composition keeping
//!   `charter`, `protocol`, and `project_context` strictly separate so charters are
//!   never duplicated or demoted across client/server boundaries.
//! - [`load_project_instructions`]: root-to-`cwd` exact ancestor `AGENTS.md` loader
//!   with a strict 64 KiB cap and zero sibling directory/worktree scanning.
//! - [`CommandReviewer`] & [`CommandReview`]: strictly advisory command review seam
//!   that can inform approval gates without ever granting execution authority.

pub mod composer;
pub mod error;
pub mod instructions;
pub mod provider;
pub mod receipt;
pub mod review;
pub mod spec;

pub use composer::{ChannelKind, ComposedChannels, PromptComposer};
pub use error::CharterError;
pub use instructions::{
    MAX_PROJECT_INSTRUCTIONS_BYTES, ProjectInstructionFile, ProjectInstructions,
    load_project_instructions, load_project_instructions_rendered,
    load_project_instructions_with_limit,
};
pub use provider::{
    BoxFuture, CharterAuthorityMode, CharterContext, CharterProvider, FileCharterProvider,
    ResolvedCharter, StaticCharterProvider, SyncCharterProvider,
};
pub use receipt::{CharterReceipt, sha256_hex};
pub use review::{CommandReview, CommandReviewRequest, CommandReviewer, ReviewVerdict};
pub use spec::{CANONICAL_CHARTER_HEADER, CharterSpec};
