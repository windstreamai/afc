//! `afc`: Public facade crate for Always Factory Coding (AFC).
//!
//! Re-exports [`afc_core`], [`afc_charter`], and [`afc_adapters`] alongside
//! [`CodeSpaceRunner`], a high-level builder that wires charter resolution,
//! ancestor `AGENTS.md` project instructions, 3-channel prompt composition,
//! composable workspace/scope/worktree guards, shared board coordination,
//! bounded `code` space execution, and a [`afc_core::ModelClient`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use afc_adapters::anthropic::{
    ANTHROPIC_PROVIDER_ID, AnthropicConfig, AnthropicMessagesAdapter, AnthropicWireOptions,
    DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT, DEFAULT_ANTHROPIC_VERSION, decode_anthropic_response,
    decode_anthropic_response_with_options, encode_anthropic_request,
};

pub use afc_adapters as adapters;
pub use afc_adapters::{
    DEFAULT_LMSTUDIO_ENDPOINT, DEFAULT_OLLAMA_ENDPOINT, LMSTUDIO_PROVIDER_ID, LocalAdapter,
    LocalCapabilities, LocalConfig, LocalProtocol, LocalRuntime, OLLAMA_PROVIDER_ID, WireTrace,
    decode_lmstudio_response, decode_ollama_response, encode_lmstudio_request,
    encode_ollama_request,
};
pub use afc_charter as charter;
pub use afc_core as core;

pub use afc_adapters::{
    AdmittedExecLease, AdmittedRunLease, CompleteRunLeaseRequest, DEFAULT_EXEC_HTTP_GRACE,
    DEFAULT_GEMINI_BASE_ENDPOINT, DEFAULT_LEASE_TIMEOUT, EXEC_CONTRACT_VERSION, EndpointPolicy,
    ExecGateway, ExecGatewayConfig, ExecGatewayRequest, ExecGatewayResponse, ExecTeardownResponse,
    FixtureAdapter, FixtureTurn, GEMINI_PROVIDER_ID, GatewayAdapter, GatewayConfig, GeminiConfig,
    GeminiGenerateContentAdapter, GeminiWireOptions, HandlerTransport, HeaderAlertCallback,
    OpenAiConfig, OpenAiResponsesAdapter, OpenExecLeaseRequest, OpenRunLeaseRequest,
    RetryModelClient, RetryPolicy, RunLeaseClient, RunLeaseClientConfig, RunSettlementState,
    SessionIdPolicy, TurnHandler, TurnHandlerConfig, build_gemini_endpoint, decode_gemini_response,
    encode_gemini_request, validate_gemini_model_name,
};
pub use afc_adapters::{
    ModelCommandReviewer, ModelReviewerConfig, ReviewerProvider, decode_review_verdict,
};
pub use afc_charter::{
    CharterAuthorityMode, CharterReceipt, CharterSpec, CommandReview, CommandReviewRequest,
    CommandReviewer, ComposedChannels, PromptComposer, ReviewVerdict, load_project_instructions,
    load_project_instructions_rendered,
};
pub use afc_core::{
    AdvisoryReview, AdvisoryReviewer, AdvisoryVerdict, AfcError, AfcResult, AgentEffects,
    AgentEvent, AgentOptions, AlwaysApprove, AlwaysDeny, ApprovalGate, BoardAttachment, BoardPost,
    BoardStore, CharterReceiptRef, CodeToolCall, CollectingEventSink, CommandExecutor,
    DEFAULT_BOARD_READ_LIMIT, DEFAULT_TEARDOWN_TIMEOUT, DetachedWorktree, EventSink,
    FileBoardStore, FinishPayload, JsonRunStore, MAX_AGENT_NAME_LEN, MemoryBoardStore,
    MemoryRunStore, ModelClient, NewBoardPost, NoopEventSink, Observation, PathClaim, PostKind,
    PromptApprovalGate, PromptChannels, ReadOnlyGuardExecutor, ReasoningEffort, RunControl,
    RunState, RunStatus, RunStore, ScopeGuard, ScopeGuardExecutor, SecretRedactor, ShellExecutor,
    ShellExecutorConfig, StopReason, TokenBudget, TokenUsage, ToolChoicePolicy, TurnItem,
    TurnReceipt, TurnReceiptObserver, TurnRequest, TurnResponse, WorkspaceDigestGuard,
    WorktreeDiff, WorktreeExecutor, WrapperExecutor, WrapperExecutorConfig, async_trait,
    code_space_protocol_prompt, derive_active_claims, extract_mentions, models_match,
    path_matches_owned_pattern, patterns_overlap, run_code_agent, split_shell_words,
    teardown_executor, validate_agent_name, validate_allowed_patterns, validate_slice_scope,
};

/// Bridges an [`afc_charter::CommandReviewer`] onto [`afc_core::AdvisoryReviewer`].
///
/// Preserves the strict advisory-only contract (`advisory == true`): this adapter
/// can inform an [`ApprovalGate`] but never grants execution authority.
pub struct CharterAdvisoryReviewer {
    charter: CharterSpec,
    cwd: Option<String>,
    reviewer: Arc<dyn CommandReviewer>,
    reviewer_name: String,
}

impl CharterAdvisoryReviewer {
    pub fn new(
        charter: CharterSpec,
        reviewer: Arc<dyn CommandReviewer>,
        reviewer_name: impl Into<String>,
    ) -> Self {
        Self {
            charter,
            cwd: None,
            reviewer,
            reviewer_name: reviewer_name.into(),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

#[async_trait]
impl AdvisoryReviewer for CharterAdvisoryReviewer {
    async fn review(&self, task: &str, command: &str) -> AfcResult<AdvisoryReview> {
        let req = CommandReviewRequest::for_charter(task, command, self.cwd.clone(), &self.charter);
        let review =
            self.reviewer.review(&req).await.map_err(|err| {
                AfcError::Execution(format!("advisory command review failed: {err}"))
            })?;
        let verdict = match review.verdict {
            ReviewVerdict::Allow => AdvisoryVerdict::Allow,
            ReviewVerdict::Caution => AdvisoryVerdict::Caution,
            ReviewVerdict::Block => AdvisoryVerdict::Block,
        };
        Ok(AdvisoryReview {
            verdict,
            reason: review.reason,
            reviewer: Some(self.reviewer_name.clone()),
            charter_id: Some(review.charter_id),
            charter_revision: Some(review.charter_revision),
            advisory: true,
        })
    }
}

struct ChainedReceiptObserver(Vec<Arc<dyn TurnReceiptObserver>>);

impl TurnReceiptObserver for ChainedReceiptObserver {
    fn on_receipt(&self, receipt: &TurnReceipt) -> AfcResult<()> {
        for obs in &self.0 {
            obs.on_receipt(receipt)?;
        }
        Ok(())
    }
}

/// High-level runner wiring charter composition, ancestor `AGENTS.md` discovery,
/// 3-channel prompt construction, composable workspace/scope/worktree guards,
/// shared coordination board attachment, model adapter, and bounded `code` space execution.
pub struct CodeSpaceRunner {
    cwd: PathBuf,
    model: String,
    model_client: Arc<dyn ModelClient>,
    approval: Arc<dyn ApprovalGate>,
    executor: Option<Arc<dyn CommandExecutor>>,
    reviewer: Option<Arc<dyn AdvisoryReviewer>>,
    store: Option<Arc<dyn RunStore>>,
    events: Option<Arc<dyn EventSink>>,
    charter: Option<CharterSpec>,
    authority_mode: CharterAuthorityMode,
    extra_instructions_path: Option<PathBuf>,
    extra_protocol_note: Option<String>,
    redactor: SecretRedactor,
    max_exec_timeout: Duration,
    max_steps: u32,
    max_output_tokens: Option<u32>,
    max_total_tokens: Option<u64>,
    receipt_observer: Option<Arc<dyn TurnReceiptObserver>>,
    reasoning_effort: Option<ReasoningEffort>,
    keep_alive_interval: Option<Duration>,
    read_only: bool,
    allowed_paths: Vec<String>,
    use_worktree: bool,
    worktree_base: Option<PathBuf>,
    ignored_guard_paths: Vec<String>,
    board: Option<BoardAttachment>,
    metadata: BTreeMap<String, String>,
    run_id: Option<String>,
    control: Option<RunControl>,
}

impl CodeSpaceRunner {
    /// Creates a new runner requiring an explicit [`ModelClient`] and [`ApprovalGate`].
    ///
    /// Execution authority is never granted implicitly; callers must supply an explicit
    /// [`ApprovalGate`] (such as an interactive prompt or [`AlwaysApprove`] for offline tests).
    pub fn new(
        cwd: impl Into<PathBuf>,
        model: impl Into<String>,
        model_client: Arc<dyn ModelClient>,
        approval: Arc<dyn ApprovalGate>,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            model: model.into(),
            model_client,
            approval,
            executor: None,
            reviewer: None,
            store: None,
            events: None,
            charter: None,
            authority_mode: CharterAuthorityMode::ClientBundled,
            extra_instructions_path: None,
            extra_protocol_note: None,
            redactor: SecretRedactor::new(),
            max_exec_timeout: afc_core::DEFAULT_MAX_EXEC_TIMEOUT,
            max_steps: 20,
            max_output_tokens: None,
            max_total_tokens: None,
            receipt_observer: None,
            reasoning_effort: None,
            keep_alive_interval: None,
            read_only: false,
            allowed_paths: Vec::new(),
            use_worktree: false,
            worktree_base: None,
            ignored_guard_paths: Vec::new(),
            board: None,
            metadata: BTreeMap::new(),
            run_id: None,
            control: None,
        }
    }

    /// Sets the timeout ceiling for model requests on the built-in shell executor.
    /// Custom executors retain their own timeout policy.
    pub fn with_max_exec_timeout(mut self, timeout: Duration) -> Self {
        self.max_exec_timeout = timeout;
        self
    }

    pub fn with_charter(
        mut self,
        charter: CharterSpec,
        authority_mode: CharterAuthorityMode,
    ) -> Self {
        self.charter = Some(charter);
        self.authority_mode = authority_mode;
        self
    }

    pub fn with_authority_mode(mut self, mode: CharterAuthorityMode) -> Self {
        self.authority_mode = mode;
        self
    }

    pub fn with_executor(mut self, executor: Arc<dyn CommandExecutor>) -> Self {
        self.executor = Some(executor);
        self
    }

    pub fn with_reviewer(mut self, reviewer: Arc<dyn AdvisoryReviewer>) -> Self {
        self.reviewer = Some(reviewer);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn RunStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_events(mut self, events: Arc<dyn EventSink>) -> Self {
        self.events = Some(events);
        self
    }

    /// Alias for [`Self::with_events`]; defaults to quiet (`NoopEventSink` / `None`).
    pub fn with_event_sink(self, events: Arc<dyn EventSink>) -> Self {
        self.with_events(events)
    }

    pub fn with_extra_instructions_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.extra_instructions_path = Some(path.into());
        self
    }

    pub fn with_extra_protocol_note(mut self, note: impl Into<String>) -> Self {
        self.extra_protocol_note = Some(note.into());
        self
    }

    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps;
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: u32) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    pub fn with_max_total_tokens(mut self, max_total_tokens: u64) -> Self {
        self.max_total_tokens = Some(max_total_tokens);
        self
    }

    /// Attaches a shared [`TurnReceiptObserver`] (such as an `Arc<TokenBudget>` shared across
    /// concurrent workers).
    pub fn with_receipt_observer(mut self, observer: Arc<dyn TurnReceiptObserver>) -> Self {
        self.receipt_observer = Some(observer);
        self
    }

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = Some(interval);
        self
    }

    /// Enforces fail-closed read-only execution via [`WorkspaceDigestGuard`], rolling back any
    /// workspace file mutation and failing with [`AfcError::ReadOnlyViolation`].
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Restricts workspace file modifications to `paths` via [`ScopeGuard`], rolling back any
    /// out-of-scope file changes and failing closed with [`AfcError::SliceScopeViolation`].
    pub fn with_allowed_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Runs commands inside an isolated [`DetachedWorktree`] (`git worktree add --detach`) and
    /// applies verified changes back onto `cwd` when the run finishes cleanly.
    pub fn with_worktree(mut self, use_worktree: bool) -> Self {
        self.use_worktree = use_worktree;
        self
    }

    pub fn with_worktree_base(mut self, base: impl Into<PathBuf>) -> Self {
        self.worktree_base = Some(base.into());
        self
    }

    /// Excludes specific workspace-relative paths (e.g., an in-workspace `.jsonl` board file)
    /// from [`WorkspaceDigestGuard`] and [`ScopeGuard`] checks.
    pub fn with_ignored_guard_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignored_guard_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Attaches a [`BoardStore`] under `agent_name` for mid-flight `board_updates` delivery,
    /// automatic path-claim registration (when `allowed_paths` is set), and automatic claim
    /// release on completion or failure.
    pub fn with_board(mut self, store: Arc<dyn BoardStore>, agent_name: impl Into<String>) -> Self {
        self.board = Some(BoardAttachment::new(store, agent_name));
        self
    }

    pub fn with_board_attachment(mut self, attachment: BoardAttachment) -> Self {
        self.board = Some(attachment);
        self
    }

    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_control(mut self, control: RunControl) -> Self {
        self.control = Some(control);
        self
    }

    /// Composes the 3-channel prompt (charter, code protocol, and ancestor `AGENTS.md`),
    /// enforces charter model allowlists and workspace/scope/worktree/board guards when
    /// configured, and executes [`run_code_agent`].
    ///
    /// If a custom executor was supplied and preflight fails before `run_code_agent` starts,
    /// `executor.teardown()` is still invoked under a bounded timeout.
    pub async fn run(&self, task: impl Into<String>) -> AfcResult<RunState> {
        let task = task.into();
        if let Err(err) = self.validate_preflight() {
            self.teardown_custom_executor_on_preflight_err().await;
            return Err(err);
        }

        let scope_id = self
            .board
            .as_ref()
            .map(|b| b.agent_name.clone())
            .or_else(|| self.run_id.clone())
            .unwrap_or_else(|| "run".to_string());

        // When both a coordination board and allowed_paths are configured on a writable run,
        // claim the paths atomically on preflight before issuing any model turn.
        let claimed_on_board = if let Some(board) = &self.board
            && !self.allowed_paths.is_empty()
            && !self.read_only
        {
            if let Err(err) = board
                .store
                .claim_paths(&board.agent_name, &self.allowed_paths)
                .await
            {
                self.teardown_custom_executor_on_preflight_err().await;
                return Err(err);
            }
            true
        } else {
            false
        };

        let worktree = if self.use_worktree {
            match DetachedWorktree::create(&self.cwd, &scope_id, self.worktree_base.clone()).await {
                Ok(wt) => Some(wt),
                Err(err) => {
                    if claimed_on_board && let Some(board) = &self.board {
                        let _ = board.store.release_claims(&board.agent_name, &[]).await;
                    }
                    self.teardown_custom_executor_on_preflight_err().await;
                    return Err(err);
                }
            }
        } else {
            None
        };

        let active_dir = worktree
            .as_ref()
            .map(|wt| wt.path().to_path_buf())
            .unwrap_or_else(|| self.cwd.clone());

        let prepared = self.prepare_run(task, &active_dir, &scope_id);
        let (options, effects) = match prepared {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(wt) = &worktree {
                    let _ = wt.teardown().await;
                }
                if claimed_on_board && let Some(board) = &self.board {
                    let _ = board.store.release_claims(&board.agent_name, &[]).await;
                }
                self.teardown_custom_executor_on_preflight_err().await;
                return Err(err);
            }
        };

        let run_res = run_code_agent(options, &effects).await;

        if let Some(wt) = worktree {
            let allowed_opt = if self.allowed_paths.is_empty() {
                None
            } else {
                Some(self.allowed_paths.as_slice())
            };
            let apply_res = match &run_res {
                Ok(state) if state.status == RunStatus::Completed && !self.read_only => {
                    wt.apply_back(&scope_id, allowed_opt).await.map(|_| ())
                }
                _ => Ok(()),
            };
            let td_res = wt.teardown().await;
            let state = run_res?;
            apply_res?;
            td_res?;
            Ok(state)
        } else {
            run_res
        }
    }

    async fn teardown_custom_executor_on_preflight_err(&self) {
        if let Some(exec) = &self.executor {
            let _ = teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await;
        }
    }

    fn validate_preflight(&self) -> AfcResult<()> {
        if self.read_only && !self.allowed_paths.is_empty() {
            return Err(AfcError::InvalidProtocol(
                "read_only cannot be combined with allowed_paths".to_string(),
            ));
        }
        if self.use_worktree && self.executor.is_some() {
            return Err(AfcError::InvalidProtocol(
                "with_worktree cannot be combined with a custom executor".to_string(),
            ));
        }
        if !self.allowed_paths.is_empty() {
            validate_allowed_patterns(&self.allowed_paths)?;
        }
        if let Some(board) = &self.board {
            validate_agent_name(&board.agent_name)?;
        }
        if let Some(charter) = &self.charter {
            charter
                .validate()
                .map_err(|err| AfcError::InvalidProtocol(format!("invalid charter spec: {err}")))?;
            if !charter.permits_model(&self.model) {
                return Err(AfcError::CharterDenied(format!(
                    "model '{}' is not permitted by charter '{}' revision '{}'",
                    self.model, charter.id, charter.revision
                )));
            }
        }
        Ok(())
    }

    fn compose_protocol_note(&self) -> Option<String> {
        let mut notes = Vec::new();
        if let Some(existing) = &self.extra_protocol_note
            && !existing.trim().is_empty()
        {
            notes.push(existing.trim().to_string());
        }
        if self.read_only {
            notes.push(
                "Workspace guard: READ-ONLY mode is active. Do not create, modify, or delete workspace files; any mutation is rolled back and fails the run."
                    .to_string(),
            );
        } else if !self.allowed_paths.is_empty() {
            notes.push(format!(
                "Workspace guard: modifications are restricted to allowed paths [{}]. Touching files outside these paths rolls back out-of-scope edits and fails the run.",
                self.allowed_paths.join(", ")
            ));
        }
        if let Some(board) = &self.board {
            notes.push(format!(
                "Shared coordination board attached as agent '{}'. Unread peer @mentions and broadcasts arrive in `exec` tool results under `board_updates`, and your `finish` summary is posted automatically.",
                board.agent_name
            ));
        }
        if notes.is_empty() {
            None
        } else {
            Some(notes.join("\n"))
        }
    }

    fn prepare_run(
        &self,
        task: String,
        active_dir: &std::path::Path,
        scope_id: &str,
    ) -> AfcResult<(AgentOptions, AgentEffects)> {
        let cwd_str = active_dir.to_string_lossy().into_owned();
        let protocol_note = self.compose_protocol_note();
        let protocol = code_space_protocol_prompt(&cwd_str, protocol_note.as_deref());
        let rendered_instructions =
            load_project_instructions_rendered(&self.cwd, self.extra_instructions_path.as_deref())
                .map_err(|err| {
                    AfcError::InvalidProtocol(format!("failed loading project instructions: {err}"))
                })?;
        let project_context = if rendered_instructions.trim().is_empty() {
            None
        } else {
            Some(rendered_instructions)
        };

        let (channels, client_charter_receipt) = match (self.authority_mode, &self.charter) {
            (CharterAuthorityMode::ClientBundled, Some(charter)) => {
                let composed = PromptComposer::compose_local(charter, protocol, project_context)
                    .map_err(|err| {
                        AfcError::InvalidProtocol(format!("failed composing 3 channels: {err}"))
                    })?;
                let receipt_ref = composed.charter_receipt.map(|r| CharterReceiptRef {
                    id: r.id,
                    revision: r.revision,
                    sha256: Some(r.sha256),
                });
                (
                    PromptChannels::new(
                        composed.charter,
                        composed.protocol,
                        composed.project_context,
                    ),
                    receipt_ref,
                )
            }
            (CharterAuthorityMode::ServerResolved, maybe_charter) => {
                let composed = PromptComposer::compose_for_server_resolved(
                    protocol,
                    project_context,
                    maybe_charter.as_ref(),
                )
                .map_err(|err| {
                    AfcError::InvalidProtocol(format!("failed composing 3 channels: {err}"))
                })?;
                (
                    PromptChannels::new(
                        composed.charter,
                        composed.protocol,
                        composed.project_context,
                    ),
                    None,
                )
            }
            (CharterAuthorityMode::ClientBundled, None) => (
                PromptChannels::without_charter(protocol, project_context),
                None,
            ),
        };

        let base_executor: Arc<dyn CommandExecutor> = match &self.executor {
            Some(exec) => Arc::clone(exec),
            None => Arc::new(ShellExecutor::new(
                ShellExecutorConfig::new(active_dir)
                    .with_max_timeout(self.max_exec_timeout)
                    .with_redactor(self.redactor.clone()),
            )),
        };

        let executor: Arc<dyn CommandExecutor> = if self.read_only {
            Arc::new(ReadOnlyGuardExecutor::with_ignored_paths(
                base_executor,
                active_dir,
                self.ignored_guard_paths.iter().cloned(),
            )?)
        } else if !self.allowed_paths.is_empty() {
            Arc::new(ScopeGuardExecutor::with_ignored_paths(
                base_executor,
                active_dir,
                scope_id,
                self.allowed_paths.clone(),
                self.ignored_guard_paths.iter().cloned(),
            )?)
        } else {
            base_executor
        };

        let store: Arc<dyn RunStore> = match &self.store {
            Some(store) => Arc::clone(store),
            None => Arc::new(MemoryRunStore::new()),
        };

        let mut options =
            AgentOptions::new(task, cwd_str, &self.model, channels).with_max_steps(self.max_steps);
        options.max_output_tokens = self.max_output_tokens;
        options.reasoning_effort = self.reasoning_effort;
        options.keep_alive_interval = self.keep_alive_interval;
        options.charter_receipt = client_charter_receipt;
        options.metadata = self.metadata.clone();
        options.run_id = self.run_id.clone();
        options.board = self.board.clone();

        let control = self.control.clone().unwrap_or_default();
        options.control = Some(control.clone());

        let mut observers: Vec<Arc<dyn TurnReceiptObserver>> = Vec::new();
        if let Some(obs) = &self.receipt_observer {
            observers.push(Arc::clone(obs));
        }
        if let Some(max_total) = self.max_total_tokens {
            observers.push(Arc::new(TokenBudget::new(Some(max_total), control)));
        }
        options.receipt_observer = match observers.len() {
            0 => None,
            1 => observers.into_iter().next(),
            _ => Some(Arc::new(ChainedReceiptObserver(observers))),
        };

        let effects = AgentEffects {
            model: Arc::clone(&self.model_client),
            executor,
            approval: Arc::clone(&self.approval),
            reviewer: self.reviewer.clone(),
            store,
            events: self.events.clone(),
        };

        Ok((options, effects))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_charter() -> CharterSpec {
        CharterSpec {
            id: "facade-test".to_string(),
            revision: "v1".to_string(),
            identity: "Test engineering charter.".to_string(),
            principles: vec!["Verify output.".to_string()],
            traits: BTreeMap::new(),
            coding_guidance: vec!["Stay bounded.".to_string()],
            allowed_models: vec!["fixture-model".to_string()],
            metadata: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn code_space_runner_wires_charter_instructions_exec_and_finish() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("AGENTS.md"),
            "Always verify created files.\n",
        )
        .expect("write AGENTS.md");

        let charter = test_charter();
        let receipt = charter.receipt();
        let adapter = Arc::new(FixtureAdapter::new([
            FixtureTurn::exec("c1", "echo 'hello-afc' > greeting.txt && cat greeting.txt"),
            FixtureTurn::finish(
                "c2",
                "Created greeting.txt in workspace.",
                "Verified `cat greeting.txt` printed hello-afc.",
                vec!["greeting.txt".to_string()],
            ),
        ]));

        let runner = CodeSpaceRunner::new(
            tmp.path(),
            "fixture-model",
            adapter.clone(),
            Arc::new(AlwaysApprove),
        )
        .with_charter(charter, CharterAuthorityMode::ClientBundled)
        .with_reasoning_effort(ReasoningEffort::Medium);

        let state = runner
            .run("Create greeting.txt and verify its contents.")
            .await
            .expect("runner completes");

        assert_eq!(state.status, RunStatus::Completed);
        assert_eq!(state.steps, 2);
        assert_eq!(
            state.charter_receipt,
            Some(CharterReceiptRef {
                id: receipt.id,
                revision: receipt.revision,
                sha256: Some(receipt.sha256),
            })
        );
        assert!(state.receipts.iter().all(|r| r.charter_receipt.is_none()));
        assert_eq!(
            state.finish.as_ref().unwrap().changed_files,
            vec!["greeting.txt"]
        );
        assert!(
            state
                .channels
                .project_context
                .as_deref()
                .unwrap_or_default()
                .contains("Always verify created files.")
        );
        assert_eq!(
            adapter.recorded_requests()[0].reasoning_effort,
            Some(ReasoningEffort::Medium)
        );
    }

    #[tokio::test]
    async fn code_space_runner_tears_down_executor_on_preflight_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingExec(Arc<AtomicUsize>);
        #[async_trait]
        impl CommandExecutor for CountingExec {
            async fn execute(&self, _cmd: &str) -> AfcResult<Observation> {
                Ok(Observation {
                    output: "ok".to_string(),
                    exit_code: 0,
                    timed_out: false,
                })
            }
            async fn teardown(&self) -> AfcResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let td_calls = Arc::new(AtomicUsize::new(0));
        let charter = test_charter(); // permits only "fixture-model"
        let adapter = Arc::new(FixtureAdapter::new([]));

        let runner = CodeSpaceRunner::new(
            tmp.path(),
            "disallowed-model",
            adapter,
            Arc::new(AlwaysApprove),
        )
        .with_charter(charter, CharterAuthorityMode::ClientBundled)
        .with_executor(Arc::new(CountingExec(td_calls.clone())));

        let err = runner.run("task").await.unwrap_err();
        assert!(matches!(err, AfcError::CharterDenied(_)));
        assert_eq!(td_calls.load(Ordering::SeqCst), 1);
    }
}
