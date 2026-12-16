//! Durable run state snapshots and append-only JSONL event log storage.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

use crate::error::{AfcError, AfcResult};
use crate::exec::Observation;
use crate::ir::{
    CharterReceiptRef, FinishPayload, PromptChannels, ReasoningEffort, StopReason, TokenUsage,
    TurnItem,
};
use crate::redact::SecretRedactor;

/// Current schema version of [`RunState`].
pub const RUN_STATE_VERSION: u32 = 1;

/// Terminal or active status of a bounded `code` space run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Denied,
    LimitReached,
    Failed,
    Cancelled,
}

/// Coordinator decision about the parent workspace, independent of worker verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeApplication {
    #[default]
    NotAttempted,
    NoChanges,
    Applied,
    ScopeRejected,
    Failed,
}

/// Git evidence for a detached run. A cleanup failure never undoes an applied patch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeOutcome {
    pub application: WorktreeApplication,
    /// None means no diff was obtained. An empty list means Git found no changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
}

/// Receipt recorded for each model turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnReceipt {
    pub step: u32,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_receipt: Option<CharterReceiptRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub stop_reason: StopReason,
}

/// Advisory classification emitted by an [`crate::agent::AdvisoryReviewer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdvisoryVerdict {
    Allow,
    Caution,
    Block,
}

/// Advisory command review record.
///
/// Advisory reviews provide operator context and audit provenance only;
/// they **cannot** grant execution authority or bypass [`crate::agent::ApprovalGate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisoryReview {
    pub verdict: AdvisoryVerdict,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_revision: Option<String>,
    /// Always `true` in `afc-core`; enforced by the loop regardless of reviewer output.
    pub advisory: bool,
}

impl AdvisoryReview {
    /// Constructs a new advisory review record with `advisory: true`.
    pub fn new(verdict: AdvisoryVerdict, reason: impl Into<String>) -> Self {
        Self {
            verdict,
            reason: reason.into(),
            reviewer: None,
            charter_id: None,
            charter_revision: None,
            advisory: true,
        }
    }
}

/// Command review persisted inside [`RunState::reviews`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedReview {
    pub step: u32,
    pub call_id: String,
    pub command: String,
    pub review: AdvisoryReview,
}

/// Structured lifecycle events emitted by [`crate::agent::run_code_agent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    RunStarted {
        run_id: String,
        model: String,
        cwd: String,
    },
    QueryStarted {
        step: u32,
    },
    TurnReceived {
        step: u32,
        model: String,
        assistant_text: String,
        tool_call_count: usize,
    },
    CommandProposed {
        step: u32,
        call_id: String,
        command: String,
    },
    CommandReviewed {
        step: u32,
        call_id: String,
        command: String,
        review: AdvisoryReview,
    },
    ApprovalDecision {
        step: u32,
        call_id: String,
        command: String,
        approved: bool,
    },
    CommandObserved {
        step: u32,
        call_id: String,
        observation: Observation,
    },
    FinishProposed {
        step: u32,
        call_id: String,
        payload: FinishPayload,
    },
    RunFinished {
        run_id: String,
        status: RunStatus,
        steps: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<WorktreeOutcome>,
    },
}

/// Durable snapshot of a bounded `code` space run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunState {
    pub version: u32,
    pub id: String,
    pub cwd: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Locally composed / client-bundled charter provenance for the run, cleanly
    /// distinct from per-turn server-confirmed [`TurnReceipt::charter_receipt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charter_receipt: Option<CharterReceiptRef>,
    pub status: RunStatus,
    pub steps: u32,
    pub channels: PromptChannels,
    pub items: Vec<TurnItem>,
    pub receipts: Vec<TurnReceipt>,
    pub reviews: Vec<RecordedReview>,
    /// Worker proposal, including reported paths and verification. Check status before accepting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<FinishPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeOutcome>,
    /// Stable, machine-readable classification when the run does not reach [`RunStatus::Completed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Optional gateway-issued Ed25519 run settlement receipt attached when a leased run closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_receipt: Option<serde_json::Value>,
}

/// Sequenced event entry persisted to the append-only JSONL event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEventRecord {
    pub seq: u64,
    pub run_id: String,
    pub event: AgentEvent,
}

/// Durable persistence hook for snapshots and append-only event logs.
#[async_trait]
pub trait RunStore: Send + Sync {
    /// Save the initial snapshot. Persistent stores should reserve the run ID atomically
    /// so retrying cleanup cannot overwrite the result or reapply a patch.
    async fn begin_worktree_run(&self, state: &RunState) -> AfcResult<()> {
        self.save_snapshot(state).await
    }

    /// Atomically persists the latest [`RunState`] snapshot.
    async fn save_snapshot(&self, state: &RunState) -> AfcResult<()>;

    /// Appends a single [`RunEventRecord`] to the run's event stream.
    async fn append_event(&self, record: &RunEventRecord) -> AfcResult<()>;
}

/// Filesystem-backed durable store writing:
/// - `<dir>/<run_id>.json`: atomically replaced JSON snapshot, and
/// - `<dir>/<run_id>.events.jsonl`: append-only newline-delimited JSON event log.
///
/// All serialized output passes through [`SecretRedactor`] before touching disk.
#[derive(Debug, Clone)]
pub struct JsonRunStore {
    root_dir: PathBuf,
    redactor: SecretRedactor,
}

impl JsonRunStore {
    /// Creates a store rooted at `root_dir` using default pattern redaction.
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            redactor: SecretRedactor::new(),
        }
    }

    /// Creates a store with a custom [`SecretRedactor`] for active-secret scrubbing.
    pub fn with_redactor(root_dir: impl Into<PathBuf>, redactor: SecretRedactor) -> Self {
        Self {
            root_dir: root_dir.into(),
            redactor,
        }
    }

    /// Returns the snapshot path `<dir>/<run_id>.json`.
    pub fn snapshot_path(&self, run_id: &str) -> PathBuf {
        self.root_dir.join(format!("{run_id}.json"))
    }

    /// Returns the append-only JSONL event log path `<dir>/<run_id>.events.jsonl`.
    pub fn events_path(&self, run_id: &str) -> PathBuf {
        self.root_dir.join(format!("{run_id}.events.jsonl"))
    }

    /// Loads a persisted [`RunState`] snapshot by run ID.
    pub async fn load_snapshot(&self, run_id: &str) -> AfcResult<RunState> {
        Self::load_snapshot_from_path(&self.snapshot_path(run_id)).await
    }

    /// Loads a persisted [`RunState`] snapshot from an explicit file path.
    pub async fn load_snapshot_from_path(path: &Path) -> AfcResult<RunState> {
        let bytes = fs::read(path).await?;
        serde_json::from_slice(&bytes).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to parse run snapshot {:?}: {err}", path))
        })
    }

    /// Loads all persisted [`RunEventRecord`] entries for `run_id`.
    pub async fn load_events(&self, run_id: &str) -> AfcResult<Vec<RunEventRecord>> {
        let path = self.events_path(run_id);
        let text = fs::read_to_string(&path).await?;
        let mut records = Vec::new();
        for (line_idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let record: RunEventRecord = serde_json::from_str(line).map_err(|err| {
                AfcError::InvalidProtocol(format!(
                    "failed to parse event log {:?} line {}: {err}",
                    path,
                    line_idx + 1
                ))
            })?;
            records.push(record);
        }
        Ok(records)
    }

    fn validate_run_id(run_id: &str) -> AfcResult<()> {
        if run_id.is_empty()
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(AfcError::InvalidProtocol(format!(
                "invalid run_id '{run_id}' for filesystem storage"
            )));
        }
        Ok(())
    }
}

impl RunState {
    /// Serializes this [`RunState`] to a redacted [`serde_json::Value`], preserving public signed
    /// fields (such as `session_id`) inside cryptographic `run_receipt` payloads while scrubbing
    /// all active secrets and credential token prefixes across every string leaf.
    pub fn to_redacted_json_value(
        &self,
        redactor: &SecretRedactor,
    ) -> AfcResult<serde_json::Value> {
        let mut value = serde_json::to_value(self).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize run snapshot: {err}"))
        })?;
        let mut signed_receipt = value
            .as_object_mut()
            .and_then(|obj| obj.remove("run_receipt"));
        redactor.redact_json_value(&mut value);
        if let Some(ref mut receipt_val) = signed_receipt {
            redactor.redact_json_strings_only(receipt_val);
            if let Some(obj) = value.as_object_mut() {
                obj.insert("run_receipt".to_string(), signed_receipt.unwrap());
            }
        }
        Ok(value)
    }
}

impl JsonRunStore {
    async fn write_snapshot(&self, state: &RunState, create_only: bool) -> AfcResult<()> {
        Self::validate_run_id(&state.id)?;
        fs::create_dir_all(&self.root_dir).await?;

        let value = state.to_redacted_json_value(&self.redactor)?;
        let redacted = serde_json::to_string_pretty(&value).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to format redacted run snapshot: {err}"))
        })?;

        let target = self.snapshot_path(&state.id);
        let tmp = self
            .root_dir
            .join(format!(".{}.{}.tmp", state.id, uuid::Uuid::new_v4()));
        fs::write(&tmp, redacted.as_bytes()).await?;
        if create_only {
            // Publish the complete file only if the run ID has never been used.
            let result = fs::hard_link(&tmp, &target).await;
            let _ = fs::remove_file(&tmp).await;
            if let Err(err) = result {
                if err.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(duplicate_worktree_run(&state.id));
                }
                return Err(err.into());
            }
        } else {
            fs::rename(&tmp, &target).await?;
        }
        Ok(())
    }
}

fn duplicate_worktree_run(id: &str) -> AfcError {
    AfcError::InvalidProtocol(format!(
        "worktree run '{id}' already exists. Inspect its snapshot before retrying cleanup"
    ))
}

#[async_trait]
impl RunStore for JsonRunStore {
    async fn begin_worktree_run(&self, state: &RunState) -> AfcResult<()> {
        self.write_snapshot(state, true).await
    }

    async fn save_snapshot(&self, state: &RunState) -> AfcResult<()> {
        self.write_snapshot(state, false).await
    }

    async fn append_event(&self, record: &RunEventRecord) -> AfcResult<()> {
        Self::validate_run_id(&record.run_id)?;
        fs::create_dir_all(&self.root_dir).await?;

        let mut value = serde_json::to_value(record).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize event record: {err}"))
        })?;
        self.redactor.redact_json_value(&mut value);
        let mut line = serde_json::to_string(&value).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to format redacted event record: {err}"))
        })?;
        line.push('\n');

        let path = self.events_path(&record.run_id);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;
        file.write_all(line.as_bytes()).await?;
        file.flush().await?;
        Ok(())
    }
}

/// In-memory [`RunStore`] useful for unit tests and ephemeral runs.
#[derive(Debug, Default)]
pub struct MemoryRunStore {
    snapshots: Mutex<Vec<RunState>>,
    events: Mutex<Vec<RunEventRecord>>,
}

impl MemoryRunStore {
    /// Creates an empty in-memory store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the most recent saved [`RunState`] snapshot, if any.
    pub fn latest_snapshot(&self) -> Option<RunState> {
        self.snapshots.lock().unwrap().last().cloned()
    }

    /// Returns all saved snapshots in save order.
    pub fn snapshots(&self) -> Vec<RunState> {
        self.snapshots.lock().unwrap().clone()
    }

    /// Returns all appended event records in order.
    pub fn events(&self) -> Vec<RunEventRecord> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl RunStore for MemoryRunStore {
    async fn begin_worktree_run(&self, state: &RunState) -> AfcResult<()> {
        let mut snapshots = self.snapshots.lock().unwrap();
        if snapshots.iter().any(|saved| saved.id == state.id) {
            return Err(duplicate_worktree_run(&state.id));
        }
        snapshots.push(state.clone());
        Ok(())
    }

    async fn save_snapshot(&self, state: &RunState) -> AfcResult<()> {
        self.snapshots.lock().unwrap().push(state.clone());
        Ok(())
    }

    async fn append_event(&self, record: &RunEventRecord) -> AfcResult<()> {
        self.events.lock().unwrap().push(record.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn json_run_store_preserves_signed_run_receipt_fields_while_scrubbing_tokens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let leaked_token = ["ws_run_", "eyJ2IjoxfQ.synthetic_sig_123456"].concat();
        let store = JsonRunStore::with_redactor(dir.path(), SecretRedactor::new());

        let receipt = json!({
            "receipt_version": "1.0",
            "run_id": "airun_test_01",
            "session_id": "sess_public_correlation_01",
            "line_items": {
                "model": { "turns": 2, "total": { "units": "15000", "usd": "$0.0125" } },
                "execution": { "leases": 1, "total": { "units": "33000", "usd": "$0.0275" } }
            },
            "receipt_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "signature": {
                "alg": "Ed25519",
                "kid": "receipt-test-2026-12",
                "sig": "dGVzdC1lZDI1NTE5LXNpZ25hdHVyZS1iYXNlNjQtcGF5bG9hZA=="
            },
            "debug_note": format!("leaked={leaked_token}")
        });

        let state = RunState {
            version: RUN_STATE_VERSION,
            id: "run_store_receipt_test".to_string(),
            cwd: ".".to_string(),
            model: "openai/gpt-6.1-sol".to_string(),
            reasoning_effort: None,
            charter_receipt: None,
            status: RunStatus::Completed,
            steps: 2,
            channels: PromptChannels::without_charter("protocol", None),
            items: Vec::new(),
            receipts: Vec::new(),
            reviews: Vec::new(),
            finish: None,
            worktree: None,
            error_code: None,
            error: None,
            run_receipt: Some(receipt),
        };

        store.save_snapshot(&state).await.expect("save snapshot");
        let loaded = store
            .load_snapshot("run_store_receipt_test")
            .await
            .expect("load snapshot");

        let saved_receipt = loaded.run_receipt.expect("run_receipt preserved");
        assert_eq!(
            saved_receipt["session_id"], "sess_public_correlation_01",
            "public signed session_id field inside run_receipt must not be clobbered"
        );
        assert_eq!(
            saved_receipt["signature"]["sig"],
            "dGVzdC1lZDI1NTE5LXNpZ25hdHVyZS1iYXNlNjQtcGF5bG9hZA=="
        );
        assert_eq!(saved_receipt["debug_note"], "leaked=ws_run_[REDACTED]");
    }
}
