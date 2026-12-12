//! Composable per-run workspace, path-scope, worktree, and token-budget guards (`RFC 0003`).
//!
//! These primitives are completely decoupled from any multi-phase orchestration topology so a
//! single `run_code_agent` call, an external interactive harness, or a peer-to-peer swarm can
//! combine them freely:
//! - [`WorkspaceDigestGuard`] / [`ReadOnlyGuardExecutor`]: fail-closed read-only enforcement
//!   ([`AfcError::ReadOnlyViolation`] + automatic rollback).
//! - [`ScopeGuard`] / [`ScopeGuardExecutor`]: fail-closed allowed-path enforcement in a warm
//!   workspace ([`AfcError::SliceScopeViolation`] + automatic rollback of out-of-scope edits).
//! - [`DetachedWorktree`] / [`WorktreeExecutor`]: opt-in `git worktree add --detach` filesystem
//!   isolation with scope-validated patch application back onto the root workspace and guaranteed
//!   teardown on every exit path.
//! - [`TokenBudget`]: shared atomic token ceiling implementing [`TurnReceiptObserver`] across
//!   one or more concurrent runs (recording usage *before* terminal validation per Invariant #6).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use uuid::Uuid;

use crate::agent::{CommandExecutor, RunControl, TurnReceiptObserver};
use crate::error::{AfcError, AfcResult};
use crate::exec::{DEFAULT_MAX_EXEC_TIMEOUT, Observation, ShellExecutor, ShellExecutorConfig};
use crate::ir::TokenUsage;
use crate::redact::SecretRedactor;
use crate::store::TurnReceipt;

/// Maximum file size cached in memory for automatic rollback by [`WorkspaceDigestGuard`]
/// and [`ScopeGuard`].
const MAX_IN_MEMORY_ROLLBACK_BYTES: u64 = 2 * 1024 * 1024;

/// Standard `CACHEDIR.TAG` marker written by Cargo and build tools into cache directories.
const CACHEDIR_TAG_FILE: &str = "CACHEDIR.TAG";

/// Shared atomic token budget and turn-receipt collector across one or more agent runs.
///
/// Implements [`TurnReceiptObserver`] so every run records usage *before* terminal
/// validation (Invariant #6) and immediately cancels the linked [`RunControl`] if
/// `max_total_tokens` is exceeded.
#[derive(Debug)]
pub struct TokenBudget {
    max_total_tokens: Option<u64>,
    used_tokens: AtomicU64,
    control: RunControl,
    receipts: Mutex<Vec<TurnReceipt>>,
}

impl TokenBudget {
    pub fn new(max_total_tokens: Option<u64>, control: RunControl) -> Self {
        Self {
            max_total_tokens,
            used_tokens: AtomicU64::new(0),
            control,
            receipts: Mutex::new(Vec::new()),
        }
    }

    /// Returns cumulative tokens observed across all attached runs so far.
    pub fn used_tokens(&self) -> u64 {
        self.used_tokens.load(Ordering::SeqCst)
    }

    /// Returns a snapshot of all [`TurnReceipt`]s recorded so far.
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

impl TurnReceiptObserver for TokenBudget {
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
            self.control.cancel();
            return Err(AfcError::BudgetExceeded {
                actual_bytes: usize::try_from(new_total).unwrap_or(usize::MAX),
                max_bytes: usize::try_from(limit).unwrap_or(usize::MAX),
                message: format!("token budget exceeded ({new_total} > {limit} total tokens)"),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct CapturedFile {
    sha256: String,
    backup_bytes: Option<Vec<u8>>,
}

/// Snapshot of non-`.git`, non-cache files under a workspace directory used to enforce
/// fail-closed read-only execution.
#[derive(Debug, Clone)]
pub struct WorkspaceDigestGuard {
    root: PathBuf,
    ignored_rel_paths: BTreeSet<String>,
    entries: BTreeMap<String, CapturedFile>,
}

impl WorkspaceDigestGuard {
    /// Captures SHA-256 digests (and bounded in-memory backups for rollback) of all non-`.git`
    /// regular files under `root`.
    pub fn capture(root: impl Into<PathBuf>) -> AfcResult<Self> {
        Self::capture_with_ignored(root, std::iter::empty::<String>())
    }

    /// Captures workspace digests while ignoring specific workspace-relative paths (such as an
    /// attached coordination board `.jsonl` file and its `.lock` sibling).
    pub fn capture_with_ignored<I, S>(root: impl Into<PathBuf>, ignored: I) -> AfcResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let root = root.into();
        let ignored_rel_paths: BTreeSet<String> = ignored
            .into_iter()
            .map(|s| s.into().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .collect();
        let mut entries = BTreeMap::new();
        capture_dir_recursive(&root, &root, &ignored_rel_paths, &mut entries)?;
        Ok(Self {
            root,
            ignored_rel_paths,
            entries,
        })
    }

    /// Checks for any created, modified, or deleted files relative to the baseline capture.
    ///
    /// If any mutation is detected, restores modified/deleted files from captured bytes,
    /// removes newly created files, and fails closed with [`AfcError::ReadOnlyViolation`].
    pub fn verify_and_rollback(&self) -> AfcResult<()> {
        let mut current = BTreeMap::new();
        capture_dir_recursive(
            &self.root,
            &self.root,
            &self.ignored_rel_paths,
            &mut current,
        )?;

        let modified_paths = diff_captured_maps(&self.entries, &current);
        if modified_paths.is_empty() {
            return Ok(());
        }

        rollback_paths(&self.root, &self.entries, &modified_paths);

        Err(AfcError::ReadOnlyViolation {
            message: format!(
                "read-only workspace mutated ({}); changes rolled back",
                modified_paths.join(", ")
            ),
            modified_paths,
        })
    }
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

    pub fn with_ignored_paths<I, S>(
        inner: E,
        workspace_root: impl Into<PathBuf>,
        ignored: I,
    ) -> AfcResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let guard = WorkspaceDigestGuard::capture_with_ignored(workspace_root, ignored)?;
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

/// Snapshot guard enforcing that workspace mutations remain strictly within `allowed_paths`.
///
/// Works in both Git and non-Git workspaces without requiring a separate worktree, rolling back
/// any out-of-scope file creation, edit, or deletion and failing closed with
/// [`AfcError::SliceScopeViolation`].
#[derive(Debug, Clone)]
pub struct ScopeGuard {
    root: PathBuf,
    scope_id: String,
    allowed_paths: Vec<String>,
    ignored_rel_paths: BTreeSet<String>,
    baseline: BTreeMap<String, CapturedFile>,
}

impl ScopeGuard {
    /// Captures a workspace baseline and validates all `allowed_paths` patterns fail-closed.
    pub fn capture(
        root: impl Into<PathBuf>,
        scope_id: impl Into<String>,
        allowed_paths: Vec<String>,
    ) -> AfcResult<Self> {
        Self::capture_with_ignored(root, scope_id, allowed_paths, std::iter::empty::<String>())
    }

    /// Captures a workspace baseline with explicit ignored relative paths (e.g., board files).
    pub fn capture_with_ignored<I, S>(
        root: impl Into<PathBuf>,
        scope_id: impl Into<String>,
        allowed_paths: Vec<String>,
        ignored: I,
    ) -> AfcResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        validate_allowed_patterns(&allowed_paths)?;
        let root = root.into();
        let scope_id = scope_id.into();
        let ignored_rel_paths: BTreeSet<String> = ignored
            .into_iter()
            .map(|s| s.into().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .collect();
        let mut baseline = BTreeMap::new();
        capture_dir_recursive(&root, &root, &ignored_rel_paths, &mut baseline)?;
        Ok(Self {
            root,
            scope_id,
            allowed_paths,
            ignored_rel_paths,
            baseline,
        })
    }

    pub fn allowed_paths(&self) -> &[String] {
        &self.allowed_paths
    }

    /// Returns all currently modified/created/deleted relative paths compared to the baseline.
    pub fn touched_paths(&self) -> AfcResult<Vec<String>> {
        let mut current = BTreeMap::new();
        capture_dir_recursive(
            &self.root,
            &self.root,
            &self.ignored_rel_paths,
            &mut current,
        )?;
        Ok(diff_captured_maps(&self.baseline, &current))
    }

    /// Verifies that every modified, created, or deleted file matches `allowed_paths`.
    ///
    /// Rolls back out-of-scope mutations (preserving valid in-scope edits) and returns
    /// [`AfcError::SliceScopeViolation`] if any out-of-scope path was touched.
    pub fn verify_and_rollback(&self) -> AfcResult<()> {
        let touched = self.touched_paths()?;
        let mut out_of_scope = Vec::new();
        for path in touched {
            let allowed = self
                .allowed_paths
                .iter()
                .any(|pattern| path_matches_owned_pattern(&path, pattern));
            if !allowed {
                out_of_scope.push(path);
            }
        }
        if out_of_scope.is_empty() {
            return Ok(());
        }

        out_of_scope.sort();
        out_of_scope.dedup();
        rollback_paths(&self.root, &self.baseline, &out_of_scope);

        Err(AfcError::SliceScopeViolation {
            slice_id: self.scope_id.clone(),
            message: format!(
                "scope '{}' modified paths outside allowed_paths ({}); out-of-scope changes rolled back",
                self.scope_id,
                out_of_scope.join(", ")
            ),
            out_of_scope_paths: out_of_scope,
        })
    }
}

/// [`CommandExecutor`] wrapper enforcing `allowed_paths` via [`ScopeGuard`] after every command.
pub struct ScopeGuardExecutor<E: CommandExecutor> {
    inner: E,
    guard: ScopeGuard,
}

impl<E: CommandExecutor> ScopeGuardExecutor<E> {
    pub fn new(
        inner: E,
        workspace_root: impl Into<PathBuf>,
        scope_id: impl Into<String>,
        allowed_paths: Vec<String>,
    ) -> AfcResult<Self> {
        let guard = ScopeGuard::capture(workspace_root, scope_id, allowed_paths)?;
        Ok(Self { inner, guard })
    }

    pub fn with_ignored_paths<I, S>(
        inner: E,
        workspace_root: impl Into<PathBuf>,
        scope_id: impl Into<String>,
        allowed_paths: Vec<String>,
        ignored: I,
    ) -> AfcResult<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let guard =
            ScopeGuard::capture_with_ignored(workspace_root, scope_id, allowed_paths, ignored)?;
        Ok(Self { inner, guard })
    }

    pub fn verify_scope(&self) -> AfcResult<()> {
        self.guard.verify_and_rollback()
    }
}

#[async_trait]
impl<E: CommandExecutor> CommandExecutor for ScopeGuardExecutor<E> {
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

fn diff_captured_maps(
    before: &BTreeMap<String, CapturedFile>,
    after: &BTreeMap<String, CapturedFile>,
) -> Vec<String> {
    let mut modified = Vec::new();
    for (path, prev) in before {
        match after.get(path) {
            None => modified.push(path.clone()),
            Some(curr) if curr.sha256 != prev.sha256 => modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in after.keys() {
        if !before.contains_key(path) {
            modified.push(path.clone());
        }
    }
    modified.sort();
    modified.dedup();
    modified
}

fn rollback_paths(root: &Path, baseline: &BTreeMap<String, CapturedFile>, paths: &[String]) {
    for rel in paths {
        let full = root.join(rel);
        if let Some(captured) = baseline.get(rel) {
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

fn capture_dir_recursive(
    root: &Path,
    dir: &Path,
    ignored_rel_paths: &BTreeSet<String>,
    out: &mut BTreeMap<String, CapturedFile>,
) -> AfcResult<()> {
    if !dir.exists() {
        return Ok(());
    }
    // Skip build cache directories marked with a standard CACHEDIR.TAG (such as Cargo `target/`).
    if dir != root && dir.join(CACHEDIR_TAG_FILE).is_file() {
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
        let rel = path
            .strip_prefix(root)
            .map_err(|e| AfcError::Execution(format!("failed to compute relative path: {e}")))?
            .to_string_lossy()
            .replace('\\', "/");
        if ignored_rel_paths.contains(&rel) {
            continue;
        }
        if meta.is_dir() {
            capture_dir_recursive(root, &path, ignored_rel_paths, out)?;
        } else if meta.is_file() {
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

/// Validates and normalizes an owned/allowed relative path pattern, returning its static
/// non-wildcard root prefix and clean pattern segments.
pub(crate) fn normalize_owned_pattern(raw: &str) -> AfcResult<(String, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "path pattern must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(AfcError::InvalidProtocol(
            "path pattern must not contain NUL bytes".to_string(),
        ));
    }
    let normalized_slashes = trimmed.replace('\\', "/");
    if normalized_slashes.starts_with('/') {
        return Err(AfcError::InvalidProtocol(format!(
            "path pattern '{trimmed}' must be a relative path"
        )));
    }
    if normalized_slashes.len() >= 2 && normalized_slashes.as_bytes()[1] == b':' {
        return Err(AfcError::InvalidProtocol(format!(
            "path pattern '{trimmed}' must not contain a drive prefix"
        )));
    }

    let trailing_slash = normalized_slashes.ends_with('/');
    let mut root_parts: Vec<String> = Vec::new();
    let mut pattern_segments: Vec<String> = Vec::new();
    let mut saw_glob = false;

    for seg in normalized_slashes.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AfcError::InvalidProtocol(format!(
                "path pattern '{trimmed}' must not contain '..' traversal"
            )));
        }
        let is_glob_seg = seg.contains('*') || seg.contains('?') || seg.contains('[');
        if is_glob_seg {
            saw_glob = true;
        } else if !saw_glob {
            root_parts.push(seg.to_string());
        }
        pattern_segments.push(seg.to_string());
    }

    if root_parts.is_empty() {
        return Err(AfcError::InvalidProtocol(format!(
            "path pattern '{trimmed}' is too broad (must name a specific file or subdirectory)"
        )));
    }

    let joined_root = root_parts.join("/");
    for comp in Path::new(&joined_root).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(AfcError::InvalidProtocol(format!(
                "path pattern '{trimmed}' contains disallowed path component"
            )));
        }
    }

    // A bare directory/file prefix like `src/auth` or `src/auth/` matches the path itself
    // and any descendants beneath it.
    if !saw_glob && trailing_slash {
        pattern_segments.push("**".to_string());
    }

    Ok((joined_root, pattern_segments))
}

/// Validates a non-empty list of allowed path patterns fail-closed.
pub fn validate_allowed_patterns(patterns: &[String]) -> AfcResult<()> {
    if patterns.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "allowed_paths must contain at least one pattern".to_string(),
        ));
    }
    for raw in patterns {
        normalize_owned_pattern(raw)?;
    }
    Ok(())
}

fn normalize_relative_touched_path(raw: &str) -> AfcResult<Vec<String>> {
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
        parts.push(seg.to_string());
    }
    if parts.is_empty() {
        return Err(AfcError::InvalidProtocol(format!(
            "empty touched path '{raw}'"
        )));
    }
    Ok(parts)
}

/// Returns `true` if two normalized path patterns can overlap (comparing their static roots).
pub fn patterns_overlap(pattern_a: &str, pattern_b: &str) -> AfcResult<bool> {
    let (root_a, _) = normalize_owned_pattern(pattern_a)?;
    let (root_b, _) = normalize_owned_pattern(pattern_b)?;
    Ok(roots_overlap(&root_a, &root_b))
}

pub(crate) fn roots_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

/// Checks whether a normalized relative `touched_path` is permitted by `owned_pattern`.
///
/// Supports exact files (`src/lib.rs`), directory trees (`src/auth`, `src/auth/`, `src/auth/**`),
/// single-directory wildcards (`src/auth/*`, `src/auth/*.rs`), and recursive globs
/// (`crates/afc-core/**/*.rs`).
pub fn path_matches_owned_pattern(touched_path: &str, owned_pattern: &str) -> bool {
    let Ok(touched_segs) = normalize_relative_touched_path(touched_path) else {
        return false;
    };
    let Ok((root, pat_segs)) = normalize_owned_pattern(owned_pattern) else {
        return false;
    };

    let has_glob = pat_segs
        .iter()
        .any(|s| s.contains('*') || s.contains('?') || s.contains('['));
    if !has_glob {
        let touched = touched_segs.join("/");
        return touched == root
            || touched
                .strip_prefix(&root)
                .is_some_and(|rest| rest.starts_with('/'));
    }

    glob_match_segments(&pat_segs, &touched_segs)
}

fn glob_match_segments(pat: &[String], path: &[String]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        // `**` matches zero or more path segments.
        if glob_match_segments(&pat[1..], path) {
            return true;
        }
        if !path.is_empty() {
            return glob_match_segments(pat, &path[1..]);
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    if glob_match_segment(&pat[0], &path[0]) {
        glob_match_segments(&pat[1..], &path[1..])
    } else {
        false
    }
}

fn glob_match_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_chars(&p, &t)
}

fn glob_match_chars(pat: &[char], text: &[char]) -> bool {
    match (pat.first(), text.first()) {
        (None, None) => true,
        (Some('*'), _) => {
            glob_match_chars(&pat[1..], text)
                || (!text.is_empty() && glob_match_chars(pat, &text[1..]))
        }
        (Some('?'), Some(_)) => glob_match_chars(&pat[1..], &text[1..]),
        (Some(pc), Some(tc)) if pc == tc => glob_match_chars(&pat[1..], &text[1..]),
        _ => false,
    }
}

/// Fails closed with [`AfcError::SliceScopeViolation`] if any path in `touched_paths` falls
/// outside `owned_paths`.
pub fn validate_slice_scope(
    slice_id: &str,
    owned_paths: &[String],
    touched_paths: &[String],
) -> AfcResult<()> {
    validate_allowed_patterns(owned_paths)?;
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
                "scope '{slice_id}' modified paths outside allowed_paths: {}",
                out_of_scope.join(", ")
            ),
            out_of_scope_paths: out_of_scope,
        });
    }
    Ok(())
}

/// Unified diff and touched file list extracted from an isolated [`DetachedWorktree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiff {
    pub touched_paths: Vec<String>,
    pub diff_patch: String,
}

/// Opt-in detached Git worktree (`git worktree add --detach`) for race-free concurrent
/// filesystem isolation on a single host repository.
#[derive(Debug)]
pub struct DetachedWorktree {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    base_commit: String,
    cleaned_up: AtomicBool,
}

impl DetachedWorktree {
    /// Creates a new detached Git worktree at `HEAD` under `worktree_base` (or the OS temp dir).
    pub async fn create(
        repo_root: impl Into<PathBuf>,
        label: &str,
        worktree_base: Option<PathBuf>,
    ) -> AfcResult<Self> {
        let repo_root = repo_root.into();
        // From a subdirectory Git can silently skip patches outside its prefix and
        // still return success. Never expand the caller's workspace to the repo root.
        let revision = Command::new("git")
            .current_dir(&repo_root)
            .args(["rev-parse", "--show-prefix", "--verify", "HEAD"])
            .output()
            .await?;
        if !revision.status.success() {
            return Err(AfcError::Execution(format!(
                "cannot resolve worktree base: {}",
                String::from_utf8_lossy(&revision.stderr).trim()
            )));
        }
        let revision = String::from_utf8_lossy(&revision.stdout);
        let mut lines = revision.lines();
        if lines.next() != Some("") {
            return Err(AfcError::InvalidProtocol(
                "--worktree requires the Git repository root as the working directory".into(),
            ));
        }
        let base_commit = lines
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AfcError::Execution("missing worktree base commit".into()))?
            .to_owned();

        let base =
            worktree_base.unwrap_or_else(|| std::env::temp_dir().join("afc-detached-worktrees"));
        std::fs::create_dir_all(&base)?;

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
        let worktree_dir = base.join(format!("{safe_label}-{}", Uuid::new_v4().simple()));

        let out = Command::new("git")
            .current_dir(&repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_dir)
            .arg(&base_commit)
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

        Ok(Self {
            repo_root,
            worktree_dir,
            base_commit,
            cleaned_up: AtomicBool::new(false),
        })
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn path(&self) -> &Path {
        &self.worktree_dir
    }

    /// Compare with the original checkout, even if the worker advanced its detached HEAD.
    pub async fn collect_diff(&self) -> AfcResult<WorktreeDiff> {
        let add_out = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args(["add", "-N", "."])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !add_out.status.success() {
            return Err(AfcError::Execution(format!(
                "git add -N failed in worktree: {}",
                String::from_utf8_lossy(&add_out.stderr).trim()
            )));
        }

        // Obtain the path list and patch in one invocation. Disable rename detection so
        // both sides of a move must be in scope. NUL delimiters preserve literal filenames.
        let out = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args([
                "diff",
                "--no-renames",
                "--no-ext-diff",
                "--no-color",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-textconv",
                "--numstat",
                "-z",
                "--binary",
                "-p",
                &self.base_commit,
                "--",
            ])
            .output()
            .await?;
        if !out.status.success() {
            return Err(AfcError::Execution(format!(
                "git diff failed in worktree: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let output = String::from_utf8(out.stdout)
            .map_err(|_| AfcError::Execution("worktree diff contains invalid UTF-8".into()))?;
        if output.is_empty() {
            return Ok(WorktreeDiff {
                touched_paths: Vec::new(),
                diff_patch: output,
            });
        }
        let (stats, patch) = output
            .split_once("\0\0")
            .ok_or_else(|| AfcError::Execution("missing worktree diff path separator".into()))?;
        let mut touched_paths = Vec::new();
        for stat in stats.split('\0') {
            let path = stat
                .splitn(3, '\t')
                .nth(2)
                .filter(|p| !p.is_empty())
                .ok_or_else(|| AfcError::Execution("invalid worktree diff path record".into()))?;
            touched_paths.push(path.to_owned());
        }
        touched_paths.sort();
        touched_paths.dedup();
        Ok(WorktreeDiff {
            touched_paths,
            diff_patch: patch.to_owned(),
        })
    }

    /// Validates optional `allowed_paths` against the worktree diff and applies the patch back
    /// onto `repo_root`.
    pub async fn apply_back(
        &self,
        scope_id: &str,
        allowed_paths: Option<&[String]>,
    ) -> AfcResult<WorktreeDiff> {
        let diff = self.collect_diff().await?;
        self.apply_diff(scope_id, allowed_paths, &diff).await?;
        Ok(diff)
    }

    pub(crate) async fn apply_diff(
        &self,
        scope_id: &str,
        allowed_paths: Option<&[String]>,
        diff: &WorktreeDiff,
    ) -> AfcResult<()> {
        if let Some(allowed) = allowed_paths {
            validate_slice_scope(scope_id, allowed, &diff.touched_paths)?;
        }
        if diff.diff_patch.trim().is_empty() {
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
            stdin.write_all(diff.diff_patch.as_bytes()).await?;
            stdin.shutdown().await?;
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            return Err(AfcError::Execution(format!(
                "failed to apply worktree patch for '{scope_id}' onto {}: {}",
                self.repo_root.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Remove only this worktree. Leave a failed removal recoverable for cleanup-only retry.
    pub async fn teardown(&self) -> AfcResult<()> {
        if self.cleaned_up.load(Ordering::SeqCst) {
            return Ok(());
        }
        let out = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_dir)
            .output()
            .await?;
        if !out.status.success() {
            return Err(AfcError::Execution(format!(
                "git worktree remove failed for {}: {}",
                self.worktree_dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        self.cleaned_up.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// [`CommandExecutor`] running commands inside a [`DetachedWorktree`] and guaranteeing worktree
/// removal on [`CommandExecutor::teardown`].
pub struct WorktreeExecutor {
    worktree: DetachedWorktree,
    shell: ShellExecutor,
}

impl WorktreeExecutor {
    pub async fn create(
        repo_root: impl Into<PathBuf>,
        label: &str,
        worktree_base: Option<PathBuf>,
        max_exec_timeout: Duration,
        redactor: SecretRedactor,
    ) -> AfcResult<Self> {
        let worktree = DetachedWorktree::create(repo_root, label, worktree_base).await?;
        let shell = ShellExecutor::new(
            ShellExecutorConfig::new(worktree.path())
                .with_max_timeout(max_exec_timeout)
                .with_redactor(redactor),
        );
        Ok(Self { worktree, shell })
    }

    pub fn new_default(worktree: DetachedWorktree) -> Self {
        let shell = ShellExecutor::new(
            ShellExecutorConfig::new(worktree.path()).with_max_timeout(DEFAULT_MAX_EXEC_TIMEOUT),
        );
        Self { worktree, shell }
    }

    pub fn worktree(&self) -> &DetachedWorktree {
        &self.worktree
    }
}

#[async_trait]
impl CommandExecutor for WorktreeExecutor {
    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        self.shell.execute(command).await
    }

    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        self.shell.execute_with_timeout(command, timeout_secs).await
    }

    async fn keep_alive(&self) -> AfcResult<()> {
        self.shell.keep_alive().await
    }

    async fn teardown(&self) -> AfcResult<()> {
        self.worktree.teardown().await
    }
}
