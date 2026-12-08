//! `afc-core`: Bounded `code` functional space for Always Factory Coding (AFC).
//!
//! This leaf crate has zero dependency on `afc-charter` or `afc-adapters` and provides:
//! - [`ir`]: Provider-neutral Turn IR with strict 3-channel prompt separation (`PromptChannels`),
//!   explicit `ReasoningEffort`, strictly typed `CodeToolCall` (`Exec` + `Finish`), and
//!   `OpaqueReasoning` passthrough.
//! - [`protocol`]: Fail-closed history & turn output validation plus canonical `code` space
//!   protocol prompts and JSON tool schemas.
//! - [`error`]: Structured `AfcError` taxonomy with HTTP status and retryability helpers.
//! - [`redact`]: Active-secret + pattern-based redaction and safe UTF-8 truncation.
//! - [`exec`]: Honest non-sandbox local `ShellExecutor` with isolated env allowlist, secret
//!   variable stripping, timeout enforcement, and redaction.
//! - [`store`]: Durable `RunState` snapshots (atomic JSON) and append-only JSONL event logs.
//! - [`agent`]: Injectable effect traits (`ModelClient`, `CommandExecutor`, `ApprovalGate`,
//!   `AdvisoryReviewer`, `RunStore`, `EventSink`) and the fail-closed `run_code_agent` loop.

pub mod agent;
pub mod approval;
pub mod error;
pub mod exec;
pub mod ir;
pub mod protocol;
pub mod redact;
pub mod store;
pub mod swarm;

pub use async_trait::async_trait;

pub use agent::{
    AdvisoryReviewer, AgentEffects, AgentOptions, AlwaysApprove, AlwaysDeny, ApprovalGate,
    CollectingEventSink, CommandExecutor, DEFAULT_TEARDOWN_TIMEOUT, EventSink, ModelClient,
    NoopEventSink, RunControl, TurnReceiptObserver, run_code_agent, teardown_executor,
};
pub use approval::PromptApprovalGate;
pub use error::{AfcError, AfcResult};
pub use exec::{
    DEFAULT_ALLOWED_ENV_VARS, DEFAULT_EXEC_TIMEOUT, DEFAULT_MAX_EXEC_TIMEOUT,
    DEFAULT_WRAPPER_EXTRA_ENV_VARS, Observation, ShellExecutor, ShellExecutorConfig,
    TIMEOUT_EXIT_CODE, WrapperExecutor, WrapperExecutorConfig, split_shell_words,
};
pub use ir::{
    AssistantPhase, CharterReceiptRef, CodeToolCall, FinishPayload, PromptChannels,
    ReasoningEffort, Role, StopReason, TokenUsage, ToolChoicePolicy, TurnItem, TurnRequest,
    TurnResponse,
};
pub use protocol::{
    CONTRACT_VERSION, EXEC_TOOL_NAME, FINISH_TOOL_NAME, MAX_CALL_ID_LEN, MAX_CHANGED_FILES,
    MAX_CONTENT_BYTES, MAX_FILE_PATH_BYTES, MAX_HISTORY_ITEMS, MAX_OPAQUE_STATE_BYTES,
    ParsedToolCall, ParsedTurnOutput, code_space_protocol_prompt, exec_tool_json_schema,
    finish_tool_json_schema, parse_turn_output, validate_call_id, validate_channels,
    validate_history, validate_tool_call, validate_turn_item, validate_turn_request,
};
pub use redact::{
    DEFAULT_MAX_OUTPUT_BYTES, REDACTED_PLACEHOLDER, SecretRedactor, is_secret_env_name,
    truncate_utf8,
};
pub use store::{
    AdvisoryReview, AdvisoryVerdict, AgentEvent, JsonRunStore, MemoryRunStore, RUN_STATE_VERSION,
    RecordedReview, RunEventRecord, RunState, RunStatus, RunStore, TurnReceipt,
};
pub use swarm::{
    DEFAULT_MAX_PARALLEL_WORKERS, HARD_MAX_PARALLEL_WORKERS, ModelValidator, ReadOnlyGuardExecutor,
    SandboxFactory, ScoutReport, ScoutSandbox, ScoutTarget, SliceDiff, SliceOutcome, SliceSandbox,
    SwarmConfig, SwarmEffects, SwarmPlan, SwarmReceipt, SwarmRunner, SwarmSlice, SwarmTokenBudget,
    WorkspaceDigestGuard, WorktreeSandboxFactory, parse_swarm_plan, path_matches_owned_pattern,
    validate_disjoint_slices, validate_slice_scope,
};
