//! Append-only shared coordination board (`RFC 0003`).
//!
//! Enables peer-to-peer and coordinator-assisted reconciliation across concurrent `afc` workers
//! and external interactive harnesses without mutating [`crate::ir::CodeToolCall`] (`exec` + `finish`
//! only, preserving Invariant #1):
//! - Monotonically sequenced [`BoardPost`] stream (`seq = 1..N`) with automatic `@mention` extraction.
//! - Advisory/fail-closed [`PathClaim`] registry derived directly from the append-only event stream,
//!   rejecting overlapping active peer path claims with [`AfcError::SliceScopeViolation`].
//! - Pluggable [`BoardStore`] trait with [`MemoryBoardStore`] (in-process / tests) and
//!   [`FileBoardStore`] (lockfile-serialized, secret-redacted local `.jsonl`), while allowing
//!   remote gateways (such as Cloudflare Durable Objects) to implement the exact same trait.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{AfcError, AfcResult};
use crate::guards::{normalize_owned_pattern, roots_overlap};
use crate::redact::SecretRedactor;

/// Maximum length of an agent roster handle (`--as <NAME>`).
pub const MAX_AGENT_NAME_LEN: usize = 64;

/// Maximum number of posts returned by a single [`BoardStore::read_since`] call when uncapped.
pub const DEFAULT_BOARD_READ_LIMIT: usize = 100;

/// Semantic category of a [`BoardPost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PostKind {
    #[default]
    Note,
    Brief,
    Claim,
    Release,
    Finding,
    Verdict,
    Blocker,
    Finish,
}

impl fmt::Display for PostKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Note => "note",
            Self::Brief => "brief",
            Self::Claim => "claim",
            Self::Release => "release",
            Self::Finding => "finding",
            Self::Verdict => "verdict",
            Self::Blocker => "blocker",
            Self::Finish => "finish",
        };
        f.write_str(s)
    }
}

impl FromStr for PostKind {
    type Err = AfcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "note" => Ok(Self::Note),
            "brief" => Ok(Self::Brief),
            "claim" => Ok(Self::Claim),
            "release" => Ok(Self::Release),
            "finding" => Ok(Self::Finding),
            "verdict" => Ok(Self::Verdict),
            "blocker" => Ok(Self::Blocker),
            "finish" => Ok(Self::Finish),
            other => Err(AfcError::InvalidProtocol(format!(
                "invalid board post kind '{other}' (valid: note, brief, claim, release, finding, verdict, blocker, finish)"
            ))),
        }
    }
}

/// Validates an agent roster handle (`[a-zA-Z0-9._-]+`, 1..=64 chars).
pub fn validate_agent_name(raw: &str) -> AfcResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "board agent name must not be empty".to_string(),
        ));
    }
    if trimmed.len() > MAX_AGENT_NAME_LEN {
        return Err(AfcError::InvalidProtocol(format!(
            "board agent name '{trimmed}' exceeds {MAX_AGENT_NAME_LEN} characters"
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(AfcError::InvalidProtocol(format!(
            "board agent name '{trimmed}' must contain only ASCII letters, digits, '-', '_', or '.'"
        )));
    }
    Ok(trimmed.to_string())
}

/// Extracts `@<handle>` mentions from message text (normalized without the leading `@`).
pub fn extract_mentions(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let preceded_by_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'-' | b'.'));
            if !preceded_by_ident {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || matches!(bytes[end], b'-' | b'_' | b'.'))
                {
                    end += 1;
                }
                // Trim trailing sentence punctuation `.` on `@worker-1.`
                while end > start && bytes[end - 1] == b'.' {
                    end -= 1;
                }
                if end > start && (end - start) <= MAX_AGENT_NAME_LEN {
                    seen.insert(text[start..end].to_string());
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    seen.into_iter().collect()
}

/// Sequenced immutable message recorded on a [`BoardStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPost {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub author: String,
    pub kind: PostKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub body: String,
}

impl BoardPost {
    /// Returns `true` if `agent_name` should receive this post during mid-flight reconciliation.
    ///
    /// - Posts authored by `agent_name` itself are skipped (no self-echo).
    /// - Broadcast posts (`mentions` empty or containing `"all"`) match every peer.
    /// - Targeted posts (`mentions` non-empty) match only named recipients.
    pub fn is_relevant_to(&self, agent_name: &str) -> bool {
        if self.author.eq_ignore_ascii_case(agent_name) {
            return false;
        }
        if self.mentions.is_empty() {
            return true;
        }
        self.mentions
            .iter()
            .any(|m| m.eq_ignore_ascii_case(agent_name) || m.eq_ignore_ascii_case("all"))
    }
}

/// Unsequenced board post submitted to [`BoardStore::post`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBoardPost {
    pub author: String,
    pub kind: PostKind,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    pub body: String,
}

impl NewBoardPost {
    pub fn note(author: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            author: author.into(),
            kind: PostKind::Note,
            mentions: Vec::new(),
            paths: Vec::new(),
            body: body.into(),
        }
    }

    pub fn with_kind(mut self, kind: PostKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_mentions<I, S>(mut self, mentions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.mentions = mentions.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.paths = paths.into_iter().map(Into::into).collect();
        self
    }
}

/// Active path ownership record derived from [`PostKind::Claim`] and [`PostKind::Release`] posts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathClaim {
    pub owner: String,
    pub pattern: String,
    pub claimed_at_seq: u64,
}

/// Pluggable shared coordination board store.
///
/// Can be backed by in-process memory ([`MemoryBoardStore`]), a local lockfile-serialized
/// `.jsonl` file ([`FileBoardStore`]), or a remote HTTP / Durable Object coordination service.
#[async_trait]
pub trait BoardStore: Send + Sync {
    /// Appends a post to the board and returns the sequenced [`BoardPost`].
    async fn post(&self, entry: NewBoardPost) -> AfcResult<BoardPost>;

    /// Reads posts with `seq > since_seq` in ascending sequence order, capped at `limit`.
    async fn read_since(&self, since_seq: u64, limit: usize) -> AfcResult<Vec<BoardPost>>;

    /// Returns all currently active [`PathClaim`]s in claim sequence order.
    async fn active_claims(&self) -> AfcResult<Vec<PathClaim>>;

    /// Atomically claims `patterns` for `owner`.
    ///
    /// Fails closed with [`AfcError::SliceScopeViolation`] if any pattern is invalid or overlaps
    /// an active claim held by another agent. Appends a [`PostKind::Claim`] record on success.
    async fn claim_paths(&self, owner: &str, patterns: &[String]) -> AfcResult<Vec<PathClaim>>;

    /// Releases active claims held by `owner` (matching `patterns`, or all claims for `owner`
    /// when `patterns` is empty) and appends a [`PostKind::Release`] record when any claim
    /// is released.
    async fn release_claims(&self, owner: &str, patterns: &[String]) -> AfcResult<usize>;
}

fn now_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn sanitize_new_post(entry: NewBoardPost, redactor: &SecretRedactor) -> AfcResult<NewBoardPost> {
    let author = validate_agent_name(&redactor.redact(&entry.author))?;
    let body = redactor.redact(entry.body.trim());
    if body.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "board post body must not be empty".to_string(),
        ));
    }

    let mut mention_set: BTreeSet<String> = BTreeSet::new();
    for m in entry.mentions {
        let cleaned = redactor.redact(m.trim().trim_start_matches('@'));
        if !cleaned.is_empty() {
            mention_set.insert(validate_agent_name(&cleaned)?);
        }
    }
    for extracted in extract_mentions(&body) {
        if validate_agent_name(&extracted).is_ok() {
            mention_set.insert(extracted);
        }
    }

    let mut clean_paths = Vec::new();
    for p in entry.paths {
        let scrubbed = redactor.redact(p.trim());
        if !scrubbed.is_empty() {
            clean_paths.push(scrubbed);
        }
    }

    Ok(NewBoardPost {
        author,
        kind: entry.kind,
        mentions: mention_set.into_iter().collect(),
        paths: clean_paths,
        body,
    })
}

/// Reconstructs active [`PathClaim`]s deterministically from an ordered [`BoardPost`] log.
pub fn derive_active_claims(posts: &[BoardPost]) -> Vec<PathClaim> {
    let mut claims: Vec<PathClaim> = Vec::new();
    for post in posts {
        match post.kind {
            PostKind::Claim => {
                for pat in &post.paths {
                    let already_held = claims
                        .iter()
                        .any(|c| c.owner == post.author && c.pattern == *pat);
                    if !already_held {
                        claims.push(PathClaim {
                            owner: post.author.clone(),
                            pattern: pat.clone(),
                            claimed_at_seq: post.seq,
                        });
                    }
                }
            }
            PostKind::Release => {
                if post.paths.is_empty() {
                    claims.retain(|c| c.owner != post.author);
                } else {
                    claims.retain(|c| {
                        !(c.owner == post.author && post.paths.iter().any(|p| p == &c.pattern))
                    });
                }
            }
            _ => {}
        }
    }
    claims
}

fn check_and_prepare_claims(
    existing_claims: &[PathClaim],
    owner: &str,
    patterns: &[String],
) -> AfcResult<Vec<String>> {
    let owner = validate_agent_name(owner)?;
    if patterns.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "claim_paths requires at least one path pattern".to_string(),
        ));
    }

    let mut normalized_inputs: Vec<(String, String)> = Vec::new();
    for raw in patterns {
        let trimmed = raw.trim().to_string();
        let (root, _) = normalize_owned_pattern(&trimmed)?;
        normalized_inputs.push((trimmed, root));
    }

    let mut conflicting = Vec::new();
    for (raw_pat, req_root) in &normalized_inputs {
        for active in existing_claims {
            if active.owner == owner {
                continue;
            }
            if let Ok((active_root, _)) = normalize_owned_pattern(&active.pattern)
                && roots_overlap(req_root, &active_root)
            {
                conflicting.push(format!(
                    "{raw_pat} (conflicts with '{}' claimed by '{}')",
                    active.pattern, active.owner
                ));
            }
        }
    }

    if !conflicting.is_empty() {
        return Err(AfcError::SliceScopeViolation {
            slice_id: owner,
            message: format!(
                "path claim rejected due to overlapping active peer claims: {}",
                conflicting.join("; ")
            ),
            out_of_scope_paths: conflicting,
        });
    }

    let mut deduped = Vec::new();
    for (raw_pat, _) in normalized_inputs {
        if !deduped.contains(&raw_pat) {
            deduped.push(raw_pat);
        }
    }
    Ok(deduped)
}

/// In-memory [`BoardStore`] for Rust embedders, concurrent tasks in one process, and offline tests.
#[derive(Debug)]
pub struct MemoryBoardStore {
    posts: Mutex<Vec<BoardPost>>,
    redactor: SecretRedactor,
}

impl Default for MemoryBoardStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryBoardStore {
    pub fn new() -> Self {
        Self {
            posts: Mutex::new(Vec::new()),
            redactor: SecretRedactor::new(),
        }
    }

    pub fn with_redactor(redactor: SecretRedactor) -> Self {
        Self {
            posts: Mutex::new(Vec::new()),
            redactor,
        }
    }

    fn append_locked(posts: &mut Vec<BoardPost>, clean: NewBoardPost) -> BoardPost {
        let seq = u64::try_from(posts.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let record = BoardPost {
            seq,
            timestamp_ms: now_timestamp_ms(),
            author: clean.author,
            kind: clean.kind,
            mentions: clean.mentions,
            paths: clean.paths,
            body: clean.body,
        };
        posts.push(record.clone());
        record
    }
}

#[async_trait]
impl BoardStore for MemoryBoardStore {
    async fn post(&self, entry: NewBoardPost) -> AfcResult<BoardPost> {
        let clean = sanitize_new_post(entry, &self.redactor)?;
        let mut guard = self.posts.lock().unwrap();
        Ok(Self::append_locked(&mut guard, clean))
    }

    async fn read_since(&self, since_seq: u64, limit: usize) -> AfcResult<Vec<BoardPost>> {
        let cap = if limit == 0 {
            DEFAULT_BOARD_READ_LIMIT
        } else {
            limit
        };
        let guard = self.posts.lock().unwrap();
        Ok(guard
            .iter()
            .filter(|p| p.seq > since_seq)
            .take(cap)
            .cloned()
            .collect())
    }

    async fn active_claims(&self) -> AfcResult<Vec<PathClaim>> {
        let guard = self.posts.lock().unwrap();
        Ok(derive_active_claims(&guard))
    }

    async fn claim_paths(&self, owner: &str, patterns: &[String]) -> AfcResult<Vec<PathClaim>> {
        let owner = validate_agent_name(&self.redactor.redact(owner))?;
        let mut guard = self.posts.lock().unwrap();
        let active = derive_active_claims(&guard);
        let deduped = check_and_prepare_claims(&active, &owner, patterns)?;

        let newly_added: Vec<String> = deduped
            .iter()
            .filter(|pat| {
                !active
                    .iter()
                    .any(|c| c.owner == owner && &c.pattern == *pat)
            })
            .cloned()
            .collect();

        if !newly_added.is_empty() {
            let body = format!("claimed paths: {}", newly_added.join(", "));
            let clean = sanitize_new_post(
                NewBoardPost {
                    author: owner.clone(),
                    kind: PostKind::Claim,
                    mentions: Vec::new(),
                    paths: newly_added,
                    body,
                },
                &self.redactor,
            )?;
            Self::append_locked(&mut guard, clean);
        }

        Ok(derive_active_claims(&guard)
            .into_iter()
            .filter(|c| c.owner == owner)
            .collect())
    }

    async fn release_claims(&self, owner: &str, patterns: &[String]) -> AfcResult<usize> {
        let owner = validate_agent_name(&self.redactor.redact(owner))?;
        let mut guard = self.posts.lock().unwrap();
        let before = derive_active_claims(&guard);
        let matching_count = before
            .iter()
            .filter(|c| {
                c.owner == owner
                    && (patterns.is_empty() || patterns.iter().any(|p| p.trim() == c.pattern))
            })
            .count();

        if matching_count > 0 {
            let clean_pats: Vec<String> = patterns
                .iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            let body = if clean_pats.is_empty() {
                "released all path claims".to_string()
            } else {
                format!("released paths: {}", clean_pats.join(", "))
            };
            let clean = sanitize_new_post(
                NewBoardPost {
                    author: owner,
                    kind: PostKind::Release,
                    mentions: Vec::new(),
                    paths: clean_pats,
                    body,
                },
                &self.redactor,
            )?;
            Self::append_locked(&mut guard, clean);
        }

        Ok(matching_count)
    }
}

/// Local append-only `.jsonl` [`BoardStore`] serialized across processes via an atomic `.lock`
/// sibling file and protected by [`SecretRedactor`].
#[derive(Debug, Clone)]
pub struct FileBoardStore {
    path: PathBuf,
    lock_path: PathBuf,
    redactor: SecretRedactor,
}

impl FileBoardStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_redactor(path, SecretRedactor::new())
    }

    pub fn with_redactor(path: impl Into<PathBuf>, redactor: SecretRedactor) -> Self {
        let path = path.into();
        let lock_name = format!(
            "{}.lock",
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "board.jsonl".to_string())
        );
        let lock_path = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(&lock_name))
            .unwrap_or_else(|| PathBuf::from(lock_name));
        Self {
            path,
            lock_path,
            redactor,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Returns workspace-relative paths for the board file and its lockfile when located inside
    /// `workspace_root`, so [`crate::guards::WorkspaceDigestGuard`] and [`crate::guards::ScopeGuard`]
    /// can exclude them automatically.
    pub fn workspace_relative_files(&self, workspace_root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let canon_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        for candidate in [&self.path, &self.lock_path] {
            let resolved = if candidate.is_absolute() {
                candidate.clone()
            } else {
                workspace_root.join(candidate)
            };
            let normalized = resolved
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .and_then(|cp| resolved.file_name().map(|f| cp.join(f)))
                .unwrap_or(resolved);
            if let Ok(rel) = normalized.strip_prefix(&canon_root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            } else if let Ok(rel) = candidate.strip_prefix(workspace_root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
        out
    }

    fn acquire_lock(&self) -> AfcResult<FileLockGuard> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let stale_threshold = Duration::from_secs(30);

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&self.lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "pid={}", std::process::id());
                    return Ok(FileLockGuard {
                        lock_path: self.lock_path.clone(),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Ok(meta) = fs::metadata(&self.lock_path)
                        && let Ok(modified) = meta.modified()
                        && modified.elapsed().unwrap_or_default() > stale_threshold
                    {
                        let _ = fs::remove_file(&self.lock_path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(AfcError::Execution(format!(
                            "timed out acquiring board lock {}",
                            self.lock_path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(AfcError::Io(err)),
            }
        }
    }

    fn load_all_unlocked(&self) -> AfcResult<Vec<BoardPost>> {
        const MAX_BOARD_FILE_BYTES: u64 = 16 * 1024 * 1024;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let file = OpenOptions::new().read(true).open(&self.path)?;
        if let Ok(meta) = file.metadata()
            && meta.len() > MAX_BOARD_FILE_BYTES
        {
            return Err(AfcError::BudgetExceeded {
                actual_bytes: usize::try_from(meta.len()).unwrap_or(usize::MAX),
                max_bytes: MAX_BOARD_FILE_BYTES as usize,
                message: format!(
                    "board JSONL file {} exceeds 16 MiB safety ceiling",
                    self.path.display()
                ),
            });
        }
        let reader = BufReader::new(file);
        let mut posts = Vec::new();
        for (idx, line) in reader.lines().enumerate() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let post: BoardPost = serde_json::from_str(trimmed).map_err(|e| {
                AfcError::InvalidProtocol(format!(
                    "corrupt board JSONL at {} line {}: {e}",
                    self.path.display(),
                    idx + 1
                ))
            })?;
            posts.push(post);
        }
        Ok(posts)
    }

    fn append_unlocked(&self, next_seq: u64, clean: NewBoardPost) -> AfcResult<BoardPost> {
        let record = BoardPost {
            seq: next_seq,
            timestamp_ms: now_timestamp_ms(),
            author: clean.author,
            kind: clean.kind,
            mentions: clean.mentions,
            paths: clean.paths,
            body: clean.body,
        };
        let encoded = serde_json::to_string(&record).map_err(|e| {
            AfcError::InvalidProtocol(format!("failed to serialize board post: {e}"))
        })?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{encoded}")?;
        file.flush()?;
        Ok(record)
    }
}

struct FileLockGuard {
    lock_path: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[async_trait]
impl BoardStore for FileBoardStore {
    async fn post(&self, entry: NewBoardPost) -> AfcResult<BoardPost> {
        let clean = sanitize_new_post(entry, &self.redactor)?;
        let _lock = self.acquire_lock()?;
        let posts = self.load_all_unlocked()?;
        let next_seq = posts.last().map(|p| p.seq).unwrap_or(0).saturating_add(1);
        self.append_unlocked(next_seq, clean)
    }

    async fn read_since(&self, since_seq: u64, limit: usize) -> AfcResult<Vec<BoardPost>> {
        let cap = if limit == 0 {
            DEFAULT_BOARD_READ_LIMIT
        } else {
            limit
        };
        let _lock = self.acquire_lock()?;
        let posts = self.load_all_unlocked()?;
        Ok(posts
            .into_iter()
            .filter(|p| p.seq > since_seq)
            .take(cap)
            .collect())
    }

    async fn active_claims(&self) -> AfcResult<Vec<PathClaim>> {
        let _lock = self.acquire_lock()?;
        let posts = self.load_all_unlocked()?;
        Ok(derive_active_claims(&posts))
    }

    async fn claim_paths(&self, owner: &str, patterns: &[String]) -> AfcResult<Vec<PathClaim>> {
        let owner = validate_agent_name(&self.redactor.redact(owner))?;
        let _lock = self.acquire_lock()?;
        let mut posts = self.load_all_unlocked()?;
        let active = derive_active_claims(&posts);
        let deduped = check_and_prepare_claims(&active, &owner, patterns)?;

        let newly_added: Vec<String> = deduped
            .iter()
            .filter(|pat| {
                !active
                    .iter()
                    .any(|c| c.owner == owner && &c.pattern == *pat)
            })
            .cloned()
            .collect();

        if !newly_added.is_empty() {
            let next_seq = posts.last().map(|p| p.seq).unwrap_or(0).saturating_add(1);
            let body = format!("claimed paths: {}", newly_added.join(", "));
            let clean = sanitize_new_post(
                NewBoardPost {
                    author: owner.clone(),
                    kind: PostKind::Claim,
                    mentions: Vec::new(),
                    paths: newly_added,
                    body,
                },
                &self.redactor,
            )?;
            let appended = self.append_unlocked(next_seq, clean)?;
            posts.push(appended);
        }

        Ok(derive_active_claims(&posts)
            .into_iter()
            .filter(|c| c.owner == owner)
            .collect())
    }

    async fn release_claims(&self, owner: &str, patterns: &[String]) -> AfcResult<usize> {
        let owner = validate_agent_name(&self.redactor.redact(owner))?;
        let _lock = self.acquire_lock()?;
        let posts = self.load_all_unlocked()?;
        let before = derive_active_claims(&posts);
        let matching_count = before
            .iter()
            .filter(|c| {
                c.owner == owner
                    && (patterns.is_empty() || patterns.iter().any(|p| p.trim() == c.pattern))
            })
            .count();

        if matching_count > 0 {
            let next_seq = posts.last().map(|p| p.seq).unwrap_or(0).saturating_add(1);
            let clean_pats: Vec<String> = patterns
                .iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            let body = if clean_pats.is_empty() {
                "released all path claims".to_string()
            } else {
                format!("released paths: {}", clean_pats.join(", "))
            };
            let clean = sanitize_new_post(
                NewBoardPost {
                    author: owner,
                    kind: PostKind::Release,
                    mentions: Vec::new(),
                    paths: clean_pats,
                    body,
                },
                &self.redactor,
            )?;
            self.append_unlocked(next_seq, clean)?;
        }

        Ok(matching_count)
    }
}
