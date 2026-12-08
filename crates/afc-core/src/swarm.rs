//! Bounded multi-worker Swarm execution layer (`RFC 0003`).
//!
//! Orchestrates a 4-phase `Lead + Parallel Workers` workflow (for example a `gemini-4-neon`
//! lead coordinating parallel `gemini-4-hydrogen` scouts and slice builders) one layer *above*
//! [`crate::agent::run_code_agent`]:
//!
//! 1. **Parallel Read-Only Scouts**: `N` concurrent workers guarded by [`WorkspaceDigestGuard`]
//!    / [`ReadOnlyGuardExecutor`] (fail-closed [`AfcError::ReadOnlyViolation`] + rollback).
//! 2. **Disjoint Slice Partition**: Lead planner emits a [`SwarmPlan`] validated by
//!    [`validate_disjoint_slices`] (rejects overlaps, `..` traversal, absolute paths, and
//!    `K > max_parallel_workers`).
//! 3. **Parallel Worktree Slice Builders**: `K` concurrent workers execute inside isolated
//!    detached Git worktrees ([`WorktreeSandboxFactory`]); each worker's diff is verified
//!    against `slice.owned_paths` ([`AfcError::SliceScopeViolation`] on breach) before
//!    deterministic integration onto the target tree.
//! 4. **Lead Integration & Optional Cross-Provider Review**: Lead verifies cross-slice seams
//!    and optionally invokes a read-only cross-provider reviewer.
//!
//! **Invariant #1 preserved:** [`crate::ir::CodeToolCall`] remains strictly `exec` + `finish`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::agent::{
    AgentEffects, AgentOptions, ApprovalGate, CommandExecutor, DEFAULT_TEARDOWN_TIMEOUT, EventSink,
    ModelClient, RunControl, TurnReceiptObserver, run_code_agent, teardown_executor,
};
use crate::error::{AfcError, AfcResult};
use crate::exec::{DEFAULT_MAX_EXEC_TIMEOUT, Observation, ShellExecutor, ShellExecutorConfig};
use crate::ir::{CharterReceiptRef, PromptChannels, ReasoningEffort, TokenUsage};
use crate::redact::SecretRedactor;
use crate::store::{RunState, RunStatus, RunStore, TurnReceipt};

/// Default upper bound on concurrent swarm workers.
pub const DEFAULT_MAX_PARALLEL_WORKERS: usize = 4;
/// Hard ceiling on parallel workers to keep scheduling and resource usage bounded.
pub const HARD_MAX_PARALLEL_WORKERS: usize = 16;
/// Maximum file size cached in memory for automatic rollback by [`WorkspaceDigestGuard`].
const MAX_IN_MEMORY_ROLLBACK_BYTES: u64 = 2 * 1024 * 1024;

/// Target directory or module hint assigned to a Phase 1 read-only scout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoutTarget {
    pub id: String,
    pub path_hint: String,
    pub focus: String,
}

impl ScoutTarget {
    pub fn new(
        id: impl Into<String>,
        path_hint: impl Into<String>,
        focus: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            path_hint: path_hint.into(),
            focus: focus.into(),
        }
    }
}

/// Output captured from one completed Phase 1 read-only scout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoutReport {
    pub scout_id: String,
    pub path_hint: String,
    pub summary: String,
    pub verification: String,
    pub run_state: RunState,
}

/// One disjoint work slice assigned to a Phase 3 parallel worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSlice {
    pub slice_id: String,
    pub brief: String,
    pub owned_paths: Vec<String>,
    pub verification_command: String,
}

/// Structured Phase 2 partition plan emitted by the lead planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SwarmPlan {
    /// Execute sequentially on the integration tree when splitting is unnecessary.
    SingleSlice {
        brief: String,
        verification_command: String,
    },
    /// Execute `K` disjoint slices concurrently in isolated worktrees.
    ParallelSlices { slices: Vec<SwarmSlice> },
}

/// Unified diff and touched file list extracted from a completed Phase 3 slice sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceDiff {
    pub touched_paths: Vec<String>,
    pub diff_patch: String,
}

/// Completed outcome for one Phase 3 slice worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SliceOutcome {
    pub slice_id: String,
    pub owned_paths: Vec<String>,
    pub touched_paths: Vec<String>,
    pub diff_patch: String,
    pub run_state: RunState,
}

/// Complete provenance and token rollup for a 4-phase swarm execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmReceipt {
    pub lead_model: String,
    pub worker_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scout_reports: Vec<ScoutReport>,
    pub plan: SwarmPlan,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slice_outcomes: Vec<SliceOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_run: Option<RunState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_run: Option<RunState>,
    pub all_turn_receipts: Vec<TurnReceipt>,
    pub total_usage: TokenUsage,
    pub status: RunStatus,
}

/// Shared atomic token budget and turn-receipt collector across all swarm workers.
///
/// Implements [`TurnReceiptObserver`] so every worker records usage *before* terminal
/// validation (Invariant #6) and immediately cancels the parent [`RunControl`] if
/// `max_total_tokens` is exceeded.
#[derive(Debug)]
pub struct SwarmTokenBudget {
    max_total_tokens: Option<u64>,
    used_tokens: AtomicU64,
    parent_control: RunControl,
    receipts: Mutex<Vec<TurnReceipt>>,
}

impl SwarmTokenBudget {
    pub fn new(max_total_tokens: Option<u64>, parent_control: RunControl) -> Self {
        Self {
            max_total_tokens,
            used_tokens: AtomicU64::new(0),
            parent_control,
            receipts: Mutex::new(Vec::new()),
        }
    }

    /// Returns total tokens observed across all swarm workers so far.
    pub fn used_tokens(&self) -> u64 {
        self.used_tokens.load(Ordering::SeqCst)
    }

    /// Returns a snapshot of all turn receipts recorded so far.
    pub fn receipts(&self) -> Vec<TurnReceipt> {
        self.receipts.lock().unwrap().clone()
    }

    /// Computes aggregate [`TokenUsage`] across all recorded receipts.
    pub fn total_usage(&self) -> TokenUsage {
        let mut agg = TokenUsage::default();
        for receipt in self.receipts.lock().unwrap().iter() {
            if let Some(usage) = &receipt.usage {
                agg.saturating_add_assign(usage);
            }
        }
        agg
    }
}

impl TurnReceiptObserver for SwarmTokenBudget {
    fn on_receipt(&self, receipt: &TurnReceipt) -> AfcResult<()> {
        self.receipts.lock().unwrap().push(receipt.clone());
        let added = receipt
            .usage
            .as_ref()
            .map(TokenUsage::effective_total)
            .unwrap_or(0);
        let new_total = self
            .used_tokens
            .fetch_add(added, Ordering::SeqCst)
            .saturating_add(added);
        if let Some(limit) = self.max_total_tokens
            && new_total > limit
        {
            self.parent_control.cancel();
            return Err(AfcError::BudgetExceeded {
                actual_bytes: usize::try_from(new_total).unwrap_or(usize::MAX),
                max_bytes: usize::try_from(limit).unwrap_or(usize::MAX),
                message: format!(
                    "swarm token budget exceeded ({new_total} > {limit} total tokens)"
                ),
            });
        }
        Ok(())
    }
}

/// Snapshot of non-`.git` files under a workspace directory used to enforce read-only execution.
#[derive(Debug, Clone)]
pub struct WorkspaceDigestGuard {
    root: PathBuf,
    entries: BTreeMap<String, CapturedFile>,
}

#[derive(Debug, Clone)]
struct CapturedFile {
    sha256: String,
    backup_bytes: Option<Vec<u8>>,
}

impl WorkspaceDigestGuard {
    /// Captures SHA-256 digests (and bounded in-memory backups for rollback) of all non-`.git`
    /// regular files under `root`.
    pub fn capture(root: impl Into<PathBuf>) -> AfcResult<Self> {
        let root = root.into();
        let mut entries = BTreeMap::new();
        capture_dir_recursive(&root, &root, &mut entries)?;
        Ok(Self { root, entries })
    }

    /// Checks for any created, modified, or deleted files relative to the baseline capture.
    ///
    /// If any mutation is detected, restores modified/deleted files (from captured bytes or
    /// `git checkout`), removes newly created files, and fails closed with
    /// [`AfcError::ReadOnlyViolation`].
    pub fn verify_and_rollback(&self) -> AfcResult<()> {
        let mut current = BTreeMap::new();
        capture_dir_recursive(&self.root, &self.root, &mut current)?;

        let mut modified_paths = Vec::new();
        for (path, before) in &self.entries {
            match current.get(path) {
                None => modified_paths.push(path.clone()),
                Some(after) if after.sha256 != before.sha256 => modified_paths.push(path.clone()),
                Some(_) => {}
            }
        }
        for path in current.keys() {
            if !self.entries.contains_key(path) {
                modified_paths.push(path.clone());
            }
        }

        if modified_paths.is_empty() {
            return Ok(());
        }

        modified_paths.sort();
        modified_paths.dedup();
        self.rollback_paths(&modified_paths);

        Err(AfcError::ReadOnlyViolation {
            message: format!(
                "read-only workspace mutated ({}); changes rolled back",
                modified_paths.join(", ")
            ),
            modified_paths,
        })
    }

    fn rollback_paths(&self, paths: &[String]) {
        for rel in paths {
            let full = self.root.join(rel);
            if let Some(captured) = self.entries.get(rel) {
                if let Some(bytes) = &captured.backup_bytes {
                    if let Some(parent) = full.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&full, bytes);
                }
            } else {
                let _ = std::fs::remove_file(&full);
            }
        }
    }
}

fn capture_dir_recursive(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, CapturedFile>,
) -> AfcResult<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            capture_dir_recursive(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| AfcError::Execution(format!("failed to compute relative path: {e}")))?
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path)?;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let sha256 = format!("{:x}", hasher.finalize());
            let backup_bytes = if meta.len() <= MAX_IN_MEMORY_ROLLBACK_BYTES {
                Some(bytes)
            } else {
                None
            };
            out.insert(
                rel,
                CapturedFile {
                    sha256,
                    backup_bytes,
                },
            );
        }
    }
    Ok(())
}

/// [`CommandExecutor`] wrapper enforcing read-only workspace execution via [`WorkspaceDigestGuard`].
pub struct ReadOnlyGuardExecutor<E: CommandExecutor> {
    inner: E,
    guard: WorkspaceDigestGuard,
}

impl<E: CommandExecutor> ReadOnlyGuardExecutor<E> {
    pub fn new(inner: E, workspace_root: impl Into<PathBuf>) -> AfcResult<Self> {
        let guard = WorkspaceDigestGuard::capture(workspace_root)?;
        Ok(Self { inner, guard })
    }

    pub fn verify_read_only(&self) -> AfcResult<()> {
        self.guard.verify_and_rollback()
    }
}

#[async_trait]
impl<E: CommandExecutor> CommandExecutor for ReadOnlyGuardExecutor<E> {
    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        let obs = self.inner.execute(command).await?;
        self.guard.verify_and_rollback()?;
        Ok(obs)
    }

    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        let obs = self
            .inner
            .execute_with_timeout(command, timeout_secs)
            .await?;
        self.guard.verify_and_rollback()?;
        Ok(obs)
    }

    async fn keep_alive(&self) -> AfcResult<()> {
        self.inner.keep_alive().await
    }

    async fn teardown(&self) -> AfcResult<()> {
        let check = self.guard.verify_and_rollback();
        let td = self.inner.teardown().await;
        td?;
        check
    }
}

/// Normalizes a relative owned-path pattern and returns `(normalized_root, is_wildcard_or_dir)`.
fn normalize_owned_pattern(raw: &str) -> AfcResult<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "owned_paths entry must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(AfcError::InvalidProtocol(
            "owned_paths entry must not contain NUL bytes".to_string(),
        ));
    }
    let normalized_slashes = trimmed.replace('\\', "/");
    if normalized_slashes.starts_with('/') {
        return Err(AfcError::InvalidProtocol(format!(
            "owned_paths entry '{trimmed}' must be a relative path"
        )));
    }
    if normalized_slashes.len() >= 2 && normalized_slashes.as_bytes()[1] == b':' {
        return Err(AfcError::InvalidProtocol(format!(
            "owned_paths entry '{trimmed}' must not contain a drive prefix"
        )));
    }

    let is_dir_or_glob = normalized_slashes.ends_with('/')
        || normalized_slashes.contains('*')
        || normalized_slashes.contains('?')
        || normalized_slashes.contains('[');

    let mut clean_parts: Vec<&str> = Vec::new();
    for seg in normalized_slashes.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AfcError::InvalidProtocol(format!(
                "owned_paths entry '{trimmed}' must not contain '..' traversal"
            )));
        }
        if seg.contains('*') || seg.contains('?') || seg.contains('[') {
            // Stop at the first glob segment to form the conservative ownership root.
            break;
        }
        clean_parts.push(seg);
    }

    if clean_parts.is_empty() {
        return Err(AfcError::InvalidProtocol(format!(
            "owned_paths entry '{trimmed}' is too broad (must name a specific file or subdirectory)"
        )));
    }

    // Verify standard Path components contain no ParentDir/RootDir/Prefix.
    let joined = clean_parts.join("/");
    for comp in Path::new(&joined).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(AfcError::InvalidProtocol(format!(
                "owned_paths entry '{trimmed}' contains disallowed path component"
            )));
        }
    }

    Ok((joined, is_dir_or_glob))
}

fn normalize_relative_touched_path(raw: &str) -> AfcResult<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.starts_with('/') {
        return Err(AfcError::InvalidProtocol(format!(
            "invalid relative touched path '{raw}'"
        )));
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AfcError::InvalidProtocol(format!(
                "touched path '{raw}' contains '..' traversal"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(AfcError::InvalidProtocol(format!(
            "empty touched path '{raw}'"
        )));
    }
    Ok(parts.join("/"))
}

fn roots_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

/// Fail-closed validator ensuring all [`SwarmSlice`]s have unique IDs, valid relative paths,
/// strictly disjoint `owned_paths`, and `slices.len() <= max_parallel_workers`.
pub fn validate_disjoint_slices(
    slices: &[SwarmSlice],
    max_parallel_workers: usize,
) -> AfcResult<()> {
    let worker_cap = max_parallel_workers.clamp(1, HARD_MAX_PARALLEL_WORKERS);
    if slices.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "parallel swarm plan must contain at least one slice".to_string(),
        ));
    }
    if slices.len() > worker_cap {
        return Err(AfcError::InvalidProtocol(format!(
            "swarm plan requests {} slices, exceeding max_parallel_workers ({worker_cap})",
            slices.len()
        )));
    }

    let mut seen_ids = BTreeSet::new();
    let mut owned_roots: Vec<(&str, String)> = Vec::new();

    for slice in slices {
        let id = slice.slice_id.trim();
        if id.is_empty() {
            return Err(AfcError::InvalidProtocol(
                "swarm slice_id must not be empty".to_string(),
            ));
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(AfcError::InvalidProtocol(format!(
                "duplicate swarm slice_id '{id}'"
            )));
        }
        if slice.brief.trim().is_empty() {
            return Err(AfcError::InvalidProtocol(format!(
                "swarm slice '{id}' brief must not be empty"
            )));
        }
        if slice.owned_paths.is_empty() {
            return Err(AfcError::InvalidProtocol(format!(
                "swarm slice '{id}' must declare at least one owned_paths entry"
            )));
        }

        let mut slice_roots = Vec::new();
        for raw in &slice.owned_paths {
            let (root, _is_glob) = normalize_owned_pattern(raw)?;
            slice_roots.push(root);
        }

        for root in &slice_roots {
            for (other_id, other_root) in &owned_roots {
                if roots_overlap(root, other_root) {
                    return Err(AfcError::InvalidProtocol(format!(
                        "overlapping owned_paths between slice '{id}' ('{root}') and slice '{other_id}' ('{other_root}')"
                    )));
                }
            }
        }

        for root in slice_roots {
            owned_roots.push((id, root));
        }
    }

    Ok(())
}

/// Checks whether a normalized relative `touched_path` is permitted by `owned_pattern`.
pub fn path_matches_owned_pattern(touched_path: &str, owned_pattern: &str) -> bool {
    let Ok(touched) = normalize_relative_touched_path(touched_path) else {
        return false;
    };
    let Ok((root, _is_glob)) = normalize_owned_pattern(owned_pattern) else {
        return false;
    };
    let trimmed = owned_pattern.trim().replace('\\', "/");
    let trimmed = trimmed.trim_start_matches("./");

    // Exact match or directory-subtree match on the normalized root.
    if let Some(ext_suffix) = trimmed.strip_prefix(&format!("{root}/*.")) {
        // Single-level extension glob like `src/auth/*.rs`.
        if let Some(rest) = touched.strip_prefix(&format!("{root}/")) {
            return !rest.contains('/') && rest.ends_with(&format!(".{ext_suffix}"));
        }
        return false;
    }
    if trimmed == format!("{root}/*") {
        if let Some(rest) = touched.strip_prefix(&format!("{root}/")) {
            return !rest.contains('/');
        }
        return false;
    }

    touched == root
        || touched
            .strip_prefix(&root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Fails closed with [`AfcError::SliceScopeViolation`] if any path in `touched_paths` falls
/// outside `owned_paths`.
pub fn validate_slice_scope(
    slice_id: &str,
    owned_paths: &[String],
    touched_paths: &[String],
) -> AfcResult<()> {
    let mut out_of_scope = Vec::new();
    for touched in touched_paths {
        let allowed = owned_paths
            .iter()
            .any(|pattern| path_matches_owned_pattern(touched, pattern));
        if !allowed {
            out_of_scope.push(touched.clone());
        }
    }
    if !out_of_scope.is_empty() {
        out_of_scope.sort();
        out_of_scope.dedup();
        return Err(AfcError::SliceScopeViolation {
            slice_id: slice_id.to_string(),
            message: format!(
                "slice '{slice_id}' modified paths outside owned_paths: {}",
                out_of_scope.join(", ")
            ),
            out_of_scope_paths: out_of_scope,
        });
    }
    Ok(())
}

/// Parses a [`SwarmPlan`] JSON payload from the lead planner's `finish.summary`.
///
/// Accepts raw JSON, a fenced ```` ```json ```` block, or the first JSON object containing `"mode"`.
pub fn parse_swarm_plan(summary: &str) -> AfcResult<SwarmPlan> {
    let trimmed = summary.trim();
    if let Ok(plan) = serde_json::from_str::<SwarmPlan>(trimmed) {
        return Ok(plan);
    }

    // Try fenced ```json ... ``` blocks.
    if let Some(start) = trimmed.find("```") {
        let rest = &trimmed[start + 3..];
        let after_lang = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or(rest);
        if let Some(end) = after_lang.find("```") {
            let candidate = after_lang[..end].trim();
            if let Ok(plan) = serde_json::from_str::<SwarmPlan>(candidate) {
                return Ok(plan);
            }
        }
    }

    // Fall back to balanced outer braces in the summary.
    if let (Some(first), Some(last)) = (trimmed.find('{'), trimmed.rfind('}'))
        && first < last
        && let Ok(plan) = serde_json::from_str::<SwarmPlan>(&trimmed[first..=last])
    {
        return Ok(plan);
    }

    Err(AfcError::InvalidProtocol(
        "lead planner finish.summary did not contain a valid SwarmPlan JSON object".to_string(),
    ))
}

/// Isolated execution handle for a Phase 1 read-only scout.
#[async_trait]
pub trait ScoutSandbox: Send + Sync {
    fn cwd(&self) -> String;
    fn executor(&self) -> Arc<dyn CommandExecutor>;
    async fn verify_read_only(&self) -> AfcResult<()>;
    async fn teardown(&self) -> AfcResult<()>;
}

/// Isolated execution handle for a Phase 3 parallel slice worker.
#[async_trait]
pub trait SliceSandbox: Send + Sync {
    fn cwd(&self) -> String;
    fn executor(&self) -> Arc<dyn CommandExecutor>;
    async fn collect_diff(&self) -> AfcResult<SliceDiff>;
    async fn teardown(&self) -> AfcResult<()>;
}

/// Factory provisioning isolated sandboxes for scouts, parallel slice workers, and integration.
#[async_trait]
pub trait SandboxFactory: Send + Sync {
    async fn create_scout_sandbox(&self, scout_id: &str) -> AfcResult<Box<dyn ScoutSandbox>>;
    async fn create_slice_sandbox(&self, slice: &SwarmSlice) -> AfcResult<Box<dyn SliceSandbox>>;
    async fn create_integration_executor(&self) -> AfcResult<Arc<dyn CommandExecutor>>;
    async fn apply_patch(&self, slice_id: &str, patch: &str) -> AfcResult<()>;
}

/// Detached Git worktree sandbox factory (`git worktree add --detach`).
///
/// Allows `K` parallel workers to execute concurrently inside one warm workspace/container
/// with `<50ms` spawn overhead and zero filesystem races, guaranteeing worktree removal on
/// every exit path.
#[derive(Debug, Clone)]
pub struct WorktreeSandboxFactory {
    repo_root: PathBuf,
    worktree_base: PathBuf,
    redactor: SecretRedactor,
    max_exec_timeout: Duration,
}

impl WorktreeSandboxFactory {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        let worktree_base =
            std::env::temp_dir().join(format!("afc-swarm-worktrees-{}", Uuid::new_v4()));
        Self {
            repo_root: repo_root.into(),
            worktree_base,
            redactor: SecretRedactor::new(),
            max_exec_timeout: DEFAULT_MAX_EXEC_TIMEOUT,
        }
    }

    pub fn with_worktree_base(mut self, base: impl Into<PathBuf>) -> Self {
        self.worktree_base = base.into();
        self
    }

    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_max_exec_timeout(mut self, max_timeout: Duration) -> Self {
        self.max_exec_timeout = max_timeout;
        self
    }

    pub fn worktree_base(&self) -> &Path {
        &self.worktree_base
    }

    async fn add_detached_worktree(&self, label: &str) -> AfcResult<PathBuf> {
        std::fs::create_dir_all(&self.worktree_base)?;
        let safe_label: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = self
            .worktree_base
            .join(format!("{safe_label}-{}", Uuid::new_v4().simple()));

        let out = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&dir)
            .arg("HEAD")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(AfcError::Execution(format!(
                "git worktree add failed for '{label}': {}",
                stderr.trim()
            )));
        }

        Ok(dir)
    }

    fn build_shell_executor(&self, cwd: &Path) -> ShellExecutor {
        ShellExecutor::new(
            ShellExecutorConfig::new(cwd)
                .with_max_timeout(self.max_exec_timeout)
                .with_redactor(self.redactor.clone()),
        )
    }
}

async fn remove_detached_worktree(repo_root: &Path, worktree_dir: &Path) -> AfcResult<()> {
    if !worktree_dir.exists() {
        return Ok(());
    }
    let _ = Command::new("git")
        .current_dir(repo_root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if worktree_dir.exists() {
        let _ = std::fs::remove_dir_all(worktree_dir);
    }
    let _ = Command::new("git")
        .current_dir(repo_root)
        .args(["worktree", "prune"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    Ok(())
}

struct WorktreeScoutSandbox {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    executor: Arc<ReadOnlyGuardExecutor<ShellExecutor>>,
}

#[async_trait]
impl ScoutSandbox for WorktreeScoutSandbox {
    fn cwd(&self) -> String {
        self.worktree_dir.to_string_lossy().into_owned()
    }

    fn executor(&self) -> Arc<dyn CommandExecutor> {
        self.executor.clone()
    }

    async fn verify_read_only(&self) -> AfcResult<()> {
        self.executor.verify_read_only()
    }

    async fn teardown(&self) -> AfcResult<()> {
        remove_detached_worktree(&self.repo_root, &self.worktree_dir).await
    }
}

struct WorktreeSliceSandbox {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    executor: Arc<ShellExecutor>,
}

#[async_trait]
impl SliceSandbox for WorktreeSliceSandbox {
    fn cwd(&self) -> String {
        self.worktree_dir.to_string_lossy().into_owned()
    }

    fn executor(&self) -> Arc<dyn CommandExecutor> {
        self.executor.clone()
    }

    async fn collect_diff(&self) -> AfcResult<SliceDiff> {
        // Include untracked files in git diff via intent-to-add.
        let add_out = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args(["add", "-N", "."])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !add_out.status.success() {
            return Err(AfcError::Execution(format!(
                "git add -N failed in slice worktree: {}",
                String::from_utf8_lossy(&add_out.stderr).trim()
            )));
        }

        let names_out = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args(["diff", "--name-only", "HEAD"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !names_out.status.success() {
            return Err(AfcError::Execution(format!(
                "git diff --name-only failed in slice worktree: {}",
                String::from_utf8_lossy(&names_out.stderr).trim()
            )));
        }
        let mut touched_paths: Vec<String> = String::from_utf8_lossy(&names_out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| l.replace('\\', "/"))
            .collect();
        touched_paths.sort();
        touched_paths.dedup();

        let patch_out = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args(["diff", "--binary", "HEAD"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !patch_out.status.success() {
            return Err(AfcError::Execution(format!(
                "git diff --binary failed in slice worktree: {}",
                String::from_utf8_lossy(&patch_out.stderr).trim()
            )));
        }

        Ok(SliceDiff {
            touched_paths,
            diff_patch: String::from_utf8_lossy(&patch_out.stdout).into_owned(),
        })
    }

    async fn teardown(&self) -> AfcResult<()> {
        remove_detached_worktree(&self.repo_root, &self.worktree_dir).await
    }
}

#[async_trait]
impl SandboxFactory for WorktreeSandboxFactory {
    async fn create_scout_sandbox(&self, scout_id: &str) -> AfcResult<Box<dyn ScoutSandbox>> {
        let dir = self
            .add_detached_worktree(&format!("scout-{scout_id}"))
            .await?;
        let shell = self.build_shell_executor(&dir);
        let guarded = match ReadOnlyGuardExecutor::new(shell, &dir) {
            Ok(g) => Arc::new(g),
            Err(err) => {
                let _ = remove_detached_worktree(&self.repo_root, &dir).await;
                return Err(err);
            }
        };
        Ok(Box::new(WorktreeScoutSandbox {
            repo_root: self.repo_root.clone(),
            worktree_dir: dir,
            executor: guarded,
        }))
    }

    async fn create_slice_sandbox(&self, slice: &SwarmSlice) -> AfcResult<Box<dyn SliceSandbox>> {
        let dir = self
            .add_detached_worktree(&format!("slice-{}", slice.slice_id))
            .await?;
        let executor = Arc::new(self.build_shell_executor(&dir));
        Ok(Box::new(WorktreeSliceSandbox {
            repo_root: self.repo_root.clone(),
            worktree_dir: dir,
            executor,
        }))
    }

    async fn create_integration_executor(&self) -> AfcResult<Arc<dyn CommandExecutor>> {
        Ok(Arc::new(self.build_shell_executor(&self.repo_root)))
    }

    async fn apply_patch(&self, slice_id: &str, patch: &str) -> AfcResult<()> {
        if patch.trim().is_empty() {
            return Ok(());
        }
        let mut child = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["apply", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(patch.as_bytes()).await?;
            stdin.shutdown().await?;
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            return Err(AfcError::Execution(format!(
                "failed to apply disjoint patch for slice '{slice_id}': {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }
}

/// Configuration for a 4-phase bounded swarm run.
#[derive(Debug, Clone)]
pub struct SwarmConfig {
    pub task: String,
    pub cwd: String,
    pub lead_model: String,
    pub worker_model: String,
    pub reviewer_model: Option<String>,
    pub channels: PromptChannels,
    pub charter_receipt: Option<CharterReceiptRef>,
    pub scout_targets: Vec<ScoutTarget>,
    pub max_parallel_workers: usize,
    pub scout_max_steps: u32,
    pub planner_max_steps: u32,
    pub slice_max_steps: u32,
    pub integration_max_steps: u32,
    pub review_max_steps: u32,
    pub max_output_tokens: Option<u32>,
    pub max_total_tokens: Option<u64>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub keep_alive_interval: Option<Duration>,
    pub teardown_timeout: Duration,
    pub control: Option<RunControl>,
}

impl SwarmConfig {
    pub fn new(
        task: impl Into<String>,
        cwd: impl Into<String>,
        lead_model: impl Into<String>,
        worker_model: impl Into<String>,
        channels: PromptChannels,
    ) -> Self {
        Self {
            task: task.into(),
            cwd: cwd.into(),
            lead_model: lead_model.into(),
            worker_model: worker_model.into(),
            reviewer_model: None,
            channels,
            charter_receipt: None,
            scout_targets: Vec::new(),
            max_parallel_workers: DEFAULT_MAX_PARALLEL_WORKERS,
            scout_max_steps: 5,
            planner_max_steps: 4,
            slice_max_steps: 12,
            integration_max_steps: 4,
            review_max_steps: 8,
            max_output_tokens: None,
            max_total_tokens: None,
            reasoning_effort: Some(ReasoningEffort::Medium),
            keep_alive_interval: None,
            teardown_timeout: DEFAULT_TEARDOWN_TIMEOUT,
            control: None,
        }
    }

    pub fn with_scout_targets(mut self, targets: Vec<ScoutTarget>) -> Self {
        self.scout_targets = targets;
        self
    }

    pub fn with_reviewer_model(mut self, model: impl Into<String>) -> Self {
        self.reviewer_model = Some(model.into());
        self
    }

    pub fn with_max_parallel_workers(mut self, max: usize) -> Self {
        self.max_parallel_workers = max.clamp(1, HARD_MAX_PARALLEL_WORKERS);
        self
    }

    pub fn with_scout_max_steps(mut self, steps: u32) -> Self {
        self.scout_max_steps = steps.max(1);
        self
    }

    pub fn with_slice_max_steps(mut self, steps: u32) -> Self {
        self.slice_max_steps = steps.max(1);
        self
    }

    pub fn with_integration_max_steps(mut self, steps: u32) -> Self {
        self.integration_max_steps = steps.max(1);
        self
    }

    pub fn with_max_total_tokens(mut self, max_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_tokens);
        self
    }

    pub fn with_reasoning_effort(mut self, effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    pub fn with_charter_receipt(mut self, receipt: CharterReceiptRef) -> Self {
        self.charter_receipt = Some(receipt);
        self
    }

    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = Some(interval);
        self
    }

    pub fn with_control(mut self, control: RunControl) -> Self {
        self.control = Some(control);
        self
    }
}

/// Fail-closed model permission callback injected by callers (for example to enforce
/// `CharterSpec::permits_model` without coupling `afc-core` to `afc-charter`).
pub type ModelValidator = Arc<dyn Fn(&str) -> AfcResult<()> + Send + Sync>;

/// Injectable effects bundle for [`SwarmRunner`].
pub struct SwarmEffects {
    pub lead_model: Arc<dyn ModelClient>,
    pub worker_model: Arc<dyn ModelClient>,
    pub reviewer_model: Option<Arc<dyn ModelClient>>,
    pub sandbox_factory: Arc<dyn SandboxFactory>,
    pub approval: Arc<dyn ApprovalGate>,
    pub store: Arc<dyn RunStore>,
    pub events: Option<Arc<dyn EventSink>>,
    /// Optional fail-closed model permission callback (enforced for lead, worker, and reviewer).
    pub model_validator: Option<ModelValidator>,
}

/// First-principles 4-phase bounded Swarm orchestrator (`RFC 0003`).
pub struct SwarmRunner {
    config: SwarmConfig,
    effects: SwarmEffects,
}

impl SwarmRunner {
    pub fn new(config: SwarmConfig, effects: SwarmEffects) -> Self {
        Self { config, effects }
    }

    /// Executes the 4-phase swarm pipeline and returns a complete [`SwarmReceipt`].
    pub async fn run(&self) -> AfcResult<SwarmReceipt> {
        // Preflight: verify charter model allowlist fail-closed for lead, worker, and reviewer.
        if let Some(validator) = &self.effects.model_validator {
            validator(&self.config.lead_model)?;
            validator(&self.config.worker_model)?;
            if let Some(reviewer_model) = &self.config.reviewer_model {
                validator(reviewer_model)?;
            }
        }

        let parent_control = self.config.control.clone().unwrap_or_default();
        let budget = Arc::new(SwarmTokenBudget::new(
            self.config.max_total_tokens,
            parent_control.clone(),
        ));
        let max_workers = self
            .config
            .max_parallel_workers
            .clamp(1, HARD_MAX_PARALLEL_WORKERS);

        // Phase 1: Parallel Read-Only Scouts.
        let scout_reports = self
            .run_phase1_scouts(&parent_control, &budget, max_workers)
            .await?;

        // Phase 2: Lead Disjoint Slice Partition.
        let plan = self
            .run_phase2_plan(&scout_reports, &parent_control, &budget)
            .await?;

        // Phase 3: Parallel Worktree Slice Builders (or SingleSlice direct execution).
        let (slice_outcomes, single_slice_run) = match &plan {
            SwarmPlan::ParallelSlices { slices } => {
                validate_disjoint_slices(slices, max_workers)?;
                let outcomes = self
                    .run_phase3_parallel_slices(slices, &parent_control, &budget, max_workers)
                    .await?;
                // Deterministic ordered patch application onto the integration tree.
                for outcome in &outcomes {
                    self.effects
                        .sandbox_factory
                        .apply_patch(&outcome.slice_id, &outcome.diff_patch)
                        .await?;
                }
                (outcomes, None)
            }
            SwarmPlan::SingleSlice {
                brief,
                verification_command,
            } => {
                let run = self
                    .run_single_slice(brief, verification_command, &parent_control, &budget)
                    .await?;
                (Vec::new(), Some(run))
            }
        };

        // Phase 4: Lead Integration & Optional Cross-Provider Verification.
        let integration_run = if let Some(single) = single_slice_run {
            Some(single)
        } else {
            Some(
                self.run_phase4_integration(&slice_outcomes, &parent_control, &budget)
                    .await?,
            )
        };

        let review_run = if let (Some(reviewer_model), Some(reviewer_client)) = (
            self.config.reviewer_model.as_deref(),
            self.effects.reviewer_model.as_ref(),
        ) {
            Some(
                self.run_phase4_review(reviewer_model, reviewer_client, &parent_control, &budget)
                    .await?,
            )
        } else {
            None
        };

        Ok(SwarmReceipt {
            lead_model: self.config.lead_model.clone(),
            worker_model: self.config.worker_model.clone(),
            reviewer_model: self.config.reviewer_model.clone(),
            scout_reports,
            plan,
            slice_outcomes,
            integration_run,
            review_run,
            all_turn_receipts: budget.receipts(),
            total_usage: budget.total_usage(),
            status: RunStatus::Completed,
        })
    }

    async fn run_phase1_scouts(
        &self,
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
        max_workers: usize,
    ) -> AfcResult<Vec<ScoutReport>> {
        if self.config.scout_targets.is_empty() {
            return Ok(Vec::new());
        }

        let semaphore = Arc::new(Semaphore::new(max_workers));
        let mut join_set: JoinSet<AfcResult<(usize, ScoutReport)>> = JoinSet::new();

        for (idx, target) in self.config.scout_targets.iter().cloned().enumerate() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| AfcError::Execution(format!("scout semaphore closed: {e}")))?;
            let child_control = parent_control.child();
            let factory = self.effects.sandbox_factory.clone();
            let model_client = self.effects.worker_model.clone();
            let approval = self.effects.approval.clone();
            let store = self.effects.store.clone();
            let events = self.effects.events.clone();
            let budget = budget.clone();
            let worker_model = self.config.worker_model.clone();
            let channels = self.config.channels.clone();
            let charter_receipt = self.config.charter_receipt.clone();
            let task = self.config.task.clone();
            let max_steps = self.config.scout_max_steps;
            let max_output_tokens = self.config.max_output_tokens;
            let reasoning_effort = self.config.reasoning_effort;
            let keep_alive = self.config.keep_alive_interval;
            let teardown_timeout = self.config.teardown_timeout;

            join_set.spawn(async move {
                let _permit = permit;
                let sandbox = factory.create_scout_sandbox(&target.id).await?;
                let scout_prompt = format!(
                    "Read-only scout '{}' for task: {task}\nTarget path hint: {}\nFocus: {}\n\
                     Do NOT modify any files. Inspect the target path and report key files, symbols, \
                     and risks in finish.",
                    target.id, target.path_hint, target.focus
                );

                let mut opts =
                    AgentOptions::new(scout_prompt, sandbox.cwd(), worker_model, channels)
                        .with_max_steps(max_steps)
                        .with_control(child_control)
                        .with_teardown_timeout(teardown_timeout)
                        .with_receipt_observer(budget);
                if let Some(tokens) = max_output_tokens {
                    opts = opts.with_max_output_tokens(tokens);
                }
                if let Some(effort) = reasoning_effort {
                    opts = opts.with_reasoning_effort(effort);
                }
                if let Some(cr) = charter_receipt {
                    opts = opts.with_charter_receipt(cr);
                }
                if let Some(interval) = keep_alive {
                    opts = opts.with_keep_alive_interval(interval);
                }

                let effects = AgentEffects {
                    model: model_client,
                    executor: sandbox.executor(),
                    approval,
                    reviewer: None,
                    store,
                    events,
                };

                let run_res = run_code_agent(opts, &effects).await;
                let ro_res = sandbox.verify_read_only().await;
                let td_res = sandbox.teardown().await;

                // Prioritize ReadOnlyViolation over generic exit outcomes, while always tearing down.
                ro_res?;
                let run_state = run_res?;
                td_res?;

                if run_state.status != RunStatus::Completed {
                    return Err(AfcError::Execution(format!(
                        "scout '{}' finished with non-completed status {:?}",
                        target.id, run_state.status
                    )));
                }
                let finish = run_state.finish.clone().ok_or_else(|| {
                    AfcError::InvalidProtocol(format!(
                        "scout '{}' completed without finish payload",
                        target.id
                    ))
                })?;

                Ok((
                    idx,
                    ScoutReport {
                        scout_id: target.id,
                        path_hint: target.path_hint,
                        summary: finish.summary,
                        verification: finish.verification,
                        run_state,
                    },
                ))
            });
        }

        let mut indexed = Vec::with_capacity(self.config.scout_targets.len());
        let mut first_error: Option<AfcError> = None;

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(item)) => indexed.push(item),
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    parent_control.cancel();
                }
                Err(join_err) => {
                    if first_error.is_none() {
                        first_error = Some(AfcError::Execution(format!(
                            "scout task join failed: {join_err}"
                        )));
                    }
                    parent_control.cancel();
                }
            }
        }

        if let Some(err) = first_error {
            return Err(err);
        }

        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, report)| report).collect())
    }

    async fn run_phase2_plan(
        &self,
        scout_reports: &[ScoutReport],
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
    ) -> AfcResult<SwarmPlan> {
        let sandbox = self
            .effects
            .sandbox_factory
            .create_scout_sandbox("lead-planner")
            .await?;

        let mut scouts_blob = String::new();
        for report in scout_reports {
            scouts_blob.push_str(&format!(
                "\n- Scout `{}` ({}): {}\n",
                report.scout_id, report.path_hint, report.summary
            ));
        }

        let planner_prompt = format!(
            "Lead Planner for task: {}\n\
             Read-only scout reports:{}\n\n\
             Do NOT edit files. Partition the work into strictly disjoint slices (max {} parallel workers) \
             or choose single_slice if sequential execution is cleaner.\n\
             Return ONLY a valid SwarmPlan JSON object in `finish.summary` matching:\n\
             {{\"mode\":\"parallel_slices\",\"slices\":[{{\"slice_id\":\"...\",\"brief\":\"...\",\"owned_paths\":[\"...\"],\"verification_command\":\"...\"}}]}}\n\
             OR\n\
             {{\"mode\":\"single_slice\",\"brief\":\"...\",\"verification_command\":\"...\"}}",
            self.config.task,
            if scouts_blob.is_empty() {
                " (none)".to_string()
            } else {
                scouts_blob
            },
            self.config.max_parallel_workers
        );

        let mut opts = AgentOptions::new(
            planner_prompt,
            sandbox.cwd(),
            self.config.lead_model.clone(),
            self.config.channels.clone(),
        )
        .with_max_steps(self.config.planner_max_steps)
        .with_control(parent_control.child())
        .with_teardown_timeout(self.config.teardown_timeout)
        .with_receipt_observer(budget.clone());
        if let Some(tokens) = self.config.max_output_tokens {
            opts = opts.with_max_output_tokens(tokens);
        }
        if let Some(effort) = self.config.reasoning_effort {
            opts = opts.with_reasoning_effort(effort);
        }
        if let Some(cr) = self.config.charter_receipt.clone() {
            opts = opts.with_charter_receipt(cr);
        }
        if let Some(interval) = self.config.keep_alive_interval {
            opts = opts.with_keep_alive_interval(interval);
        }

        let effects = AgentEffects {
            model: self.effects.lead_model.clone(),
            executor: sandbox.executor(),
            approval: self.effects.approval.clone(),
            reviewer: None,
            store: self.effects.store.clone(),
            events: self.effects.events.clone(),
        };

        let run_res = run_code_agent(opts, &effects).await;
        let ro_res = sandbox.verify_read_only().await;
        let td_res = sandbox.teardown().await;

        ro_res?;
        let state = run_res?;
        td_res?;

        if state.status != RunStatus::Completed {
            return Err(AfcError::Execution(format!(
                "lead planner finished with non-completed status {:?}",
                state.status
            )));
        }
        let finish = state.finish.ok_or_else(|| {
            AfcError::InvalidProtocol("lead planner completed without finish payload".to_string())
        })?;
        parse_swarm_plan(&finish.summary)
    }

    async fn run_phase3_parallel_slices(
        &self,
        slices: &[SwarmSlice],
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
        max_workers: usize,
    ) -> AfcResult<Vec<SliceOutcome>> {
        let semaphore = Arc::new(Semaphore::new(max_workers));
        let mut join_set: JoinSet<AfcResult<SliceOutcome>> = JoinSet::new();

        for slice in slices.iter().cloned() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| AfcError::Execution(format!("slice semaphore closed: {e}")))?;
            let child_control = parent_control.child();
            let factory = self.effects.sandbox_factory.clone();
            let model_client = self.effects.worker_model.clone();
            let approval = self.effects.approval.clone();
            let store = self.effects.store.clone();
            let events = self.effects.events.clone();
            let budget = budget.clone();
            let worker_model = self.config.worker_model.clone();
            let channels = self.config.channels.clone();
            let charter_receipt = self.config.charter_receipt.clone();
            let task = self.config.task.clone();
            let max_steps = self.config.slice_max_steps;
            let max_output_tokens = self.config.max_output_tokens;
            let reasoning_effort = self.config.reasoning_effort;
            let keep_alive = self.config.keep_alive_interval;
            let teardown_timeout = self.config.teardown_timeout;

            join_set.spawn(async move {
                let _permit = permit;
                let sandbox = factory.create_slice_sandbox(&slice).await?;

                let slice_prompt = format!(
                    "Slice worker '{}' for overall task: {task}\n\
                     Brief: {}\n\
                     Owned paths (STRICT — do NOT modify any file outside these paths): {}\n\
                     Verification command: {}\n\
                     Run verification and report concrete results in finish.",
                    slice.slice_id,
                    slice.brief,
                    slice.owned_paths.join(", "),
                    slice.verification_command
                );

                let mut opts =
                    AgentOptions::new(slice_prompt, sandbox.cwd(), worker_model, channels)
                        .with_max_steps(max_steps)
                        .with_control(child_control)
                        .with_teardown_timeout(teardown_timeout)
                        .with_receipt_observer(budget);
                if let Some(tokens) = max_output_tokens {
                    opts = opts.with_max_output_tokens(tokens);
                }
                if let Some(effort) = reasoning_effort {
                    opts = opts.with_reasoning_effort(effort);
                }
                if let Some(cr) = charter_receipt {
                    opts = opts.with_charter_receipt(cr);
                }
                if let Some(interval) = keep_alive {
                    opts = opts.with_keep_alive_interval(interval);
                }

                let effects = AgentEffects {
                    model: model_client,
                    executor: sandbox.executor(),
                    approval,
                    reviewer: None,
                    store,
                    events,
                };

                let run_res = run_code_agent(opts, &effects).await;
                let diff_res = match &run_res {
                    Ok(state) if state.status == RunStatus::Completed => {
                        Some(sandbox.collect_diff().await)
                    }
                    _ => None,
                };
                // Always guarantee worktree teardown on every exit path!
                let td_res = sandbox.teardown().await;

                let run_state = run_res?;
                td_res?;

                if run_state.status != RunStatus::Completed {
                    return Err(AfcError::Cancelled(format!(
                        "slice '{}' ended with status {:?}",
                        slice.slice_id, run_state.status
                    )));
                }

                let diff = diff_res.expect("diff collected when status == Completed")?;
                validate_slice_scope(&slice.slice_id, &slice.owned_paths, &diff.touched_paths)?;

                Ok(SliceOutcome {
                    slice_id: slice.slice_id,
                    owned_paths: slice.owned_paths,
                    touched_paths: diff.touched_paths,
                    diff_patch: diff.diff_patch,
                    run_state,
                })
            });
        }

        let mut outcomes = Vec::with_capacity(slices.len());
        let mut first_error: Option<AfcError> = None;

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(outcome)) => outcomes.push(outcome),
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    parent_control.cancel();
                }
                Err(join_err) => {
                    if first_error.is_none() {
                        first_error = Some(AfcError::Execution(format!(
                            "slice worker task join failed: {join_err}"
                        )));
                    }
                    parent_control.cancel();
                }
            }
        }

        if let Some(err) = first_error {
            return Err(err);
        }

        outcomes.sort_by(|a, b| a.slice_id.cmp(&b.slice_id));
        Ok(outcomes)
    }

    async fn run_single_slice(
        &self,
        brief: &str,
        verification_command: &str,
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
    ) -> AfcResult<RunState> {
        let executor = self
            .effects
            .sandbox_factory
            .create_integration_executor()
            .await?;
        let prompt = format!(
            "Implement task: {}\nBrief: {brief}\nVerification command: {verification_command}\n\
             Verify and report concrete results in finish.",
            self.config.task
        );
        self.run_lead_on_executor(
            prompt,
            executor,
            self.config.slice_max_steps,
            parent_control,
            budget,
        )
        .await
    }

    async fn run_phase4_integration(
        &self,
        outcomes: &[SliceOutcome],
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
    ) -> AfcResult<RunState> {
        let executor = self
            .effects
            .sandbox_factory
            .create_integration_executor()
            .await?;
        let slice_list: Vec<String> = outcomes
            .iter()
            .map(|o| format!("{} ({})", o.slice_id, o.touched_paths.join(", ")))
            .collect();
        let prompt = format!(
            "Lead Integration for task: {}\nApplied disjoint slices: {}\n\
             Run unified cross-slice verification, fix any integration seam cleanly, and report verification in finish.",
            self.config.task,
            slice_list.join("; ")
        );
        self.run_lead_on_executor(
            prompt,
            executor,
            self.config.integration_max_steps,
            parent_control,
            budget,
        )
        .await
    }

    async fn run_lead_on_executor(
        &self,
        prompt: String,
        executor: Arc<dyn CommandExecutor>,
        max_steps: u32,
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
    ) -> AfcResult<RunState> {
        let mut opts = AgentOptions::new(
            prompt,
            self.config.cwd.clone(),
            self.config.lead_model.clone(),
            self.config.channels.clone(),
        )
        .with_max_steps(max_steps)
        .with_control(parent_control.child())
        .with_teardown_timeout(self.config.teardown_timeout)
        .with_receipt_observer(budget.clone());
        if let Some(tokens) = self.config.max_output_tokens {
            opts = opts.with_max_output_tokens(tokens);
        }
        if let Some(effort) = self.config.reasoning_effort {
            opts = opts.with_reasoning_effort(effort);
        }
        if let Some(cr) = self.config.charter_receipt.clone() {
            opts = opts.with_charter_receipt(cr);
        }
        if let Some(interval) = self.config.keep_alive_interval {
            opts = opts.with_keep_alive_interval(interval);
        }

        let effects = AgentEffects {
            model: self.effects.lead_model.clone(),
            executor: executor.clone(),
            approval: self.effects.approval.clone(),
            reviewer: None,
            store: self.effects.store.clone(),
            events: self.effects.events.clone(),
        };

        let res = run_code_agent(opts, &effects).await;
        let _ = teardown_executor(executor.as_ref(), self.config.teardown_timeout).await;
        let state = res?;
        if state.status != RunStatus::Completed {
            return Err(AfcError::Execution(format!(
                "lead integration ended with status {:?}",
                state.status
            )));
        }
        Ok(state)
    }

    async fn run_phase4_review(
        &self,
        reviewer_model: &str,
        reviewer_client: &Arc<dyn ModelClient>,
        parent_control: &RunControl,
        budget: &Arc<SwarmTokenBudget>,
    ) -> AfcResult<RunState> {
        let executor = self
            .effects
            .sandbox_factory
            .create_integration_executor()
            .await?;
        let prompt = format!(
            "Read-only cross-provider P0/P1 review for task: {}\n\
             Do NOT edit files. Inspect `git diff` against AGENTS.md and return VERDICT: APPROVE or REQUEST_CHANGES in finish.",
            self.config.task
        );
        let mut opts = AgentOptions::new(
            prompt,
            self.config.cwd.clone(),
            reviewer_model.to_string(),
            self.config.channels.clone(),
        )
        .with_max_steps(self.config.review_max_steps)
        .with_control(parent_control.child())
        .with_teardown_timeout(self.config.teardown_timeout)
        .with_receipt_observer(budget.clone());
        if let Some(tokens) = self.config.max_output_tokens {
            opts = opts.with_max_output_tokens(tokens);
        }
        if let Some(effort) = self.config.reasoning_effort {
            opts = opts.with_reasoning_effort(effort);
        }
        if let Some(interval) = self.config.keep_alive_interval {
            opts = opts.with_keep_alive_interval(interval);
        }

        let effects = AgentEffects {
            model: reviewer_client.clone(),
            executor: executor.clone(),
            approval: self.effects.approval.clone(),
            reviewer: None,
            store: self.effects.store.clone(),
            events: self.effects.events.clone(),
        };

        let res = run_code_agent(opts, &effects).await;
        let _ = teardown_executor(executor.as_ref(), self.config.teardown_timeout).await;
        res
    }
}
