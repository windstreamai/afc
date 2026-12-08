//! `afc`: Public facade crate for Always Factory Coding (AFC).
//!
//! Re-exports [`afc_core`], [`afc_charter`], and [`afc_adapters`] alongside
//! [`CodeSpaceRunner`], a high-level builder that wires charter resolution,
//! ancestor `AGENTS.md` project instructions, 3-channel prompt composition,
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
pub use afc_charter as charter;
pub use afc_core as core;

pub use afc_adapters::{
    DEFAULT_EXEC_HTTP_GRACE, DEFAULT_GEMINI_BASE_ENDPOINT, EXEC_CONTRACT_VERSION, EndpointPolicy,
    ExecGateway, ExecGatewayConfig, ExecGatewayRequest, ExecGatewayResponse, ExecTeardownResponse,
    FixtureAdapter, FixtureTurn, GEMINI_PROVIDER_ID, GatewayAdapter, GatewayConfig, GeminiConfig,
    GeminiGenerateContentAdapter, GeminiWireOptions, HandlerTransport, OpenAiConfig,
    OpenAiResponsesAdapter, RetryModelClient, RetryPolicy, SessionIdPolicy, TurnHandler,
    TurnHandlerConfig, build_gemini_endpoint, decode_gemini_response, encode_gemini_request,
    validate_gemini_model_name,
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
    AgentEvent, AgentOptions, AlwaysApprove, AlwaysDeny, ApprovalGate, CharterReceiptRef,
    CodeToolCall, CollectingEventSink, CommandExecutor, DEFAULT_MAX_PARALLEL_WORKERS,
    DEFAULT_TEARDOWN_TIMEOUT, EventSink, FinishPayload, HARD_MAX_PARALLEL_WORKERS, JsonRunStore,
    MemoryRunStore, ModelClient, NoopEventSink, Observation, PromptApprovalGate, PromptChannels,
    ReadOnlyGuardExecutor, ReasoningEffort, RunControl, RunState, RunStatus, RunStore,
    SandboxFactory, ScoutReport, ScoutSandbox, ScoutTarget, SecretRedactor, ShellExecutor,
    ShellExecutorConfig, SliceDiff, SliceOutcome, SliceSandbox, StopReason, SwarmConfig,
    SwarmEffects, SwarmPlan, SwarmReceipt, SwarmRunner, SwarmSlice, SwarmTokenBudget, TokenUsage,
    ToolChoicePolicy, TurnItem, TurnReceipt, TurnReceiptObserver, TurnRequest, TurnResponse,
    WorkspaceDigestGuard, WorktreeSandboxFactory, WrapperExecutor, WrapperExecutorConfig,
    async_trait, code_space_protocol_prompt, parse_swarm_plan, path_matches_owned_pattern,
    run_code_agent, split_shell_words, teardown_executor, validate_disjoint_slices,
    validate_slice_scope,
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

/// High-level runner wiring charter composition, ancestor `AGENTS.md` discovery,
/// 3-channel prompt construction, model adapter, and bounded `code` space execution.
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
    reasoning_effort: Option<ReasoningEffort>,
    keep_alive_interval: Option<Duration>,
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
            reasoning_effort: None,
            keep_alive_interval: None,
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

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = Some(interval);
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
    /// enforces charter model allowlists when configured, and executes [`run_code_agent`].
    ///
    /// If a custom executor was supplied and preflight fails before `run_code_agent` starts,
    /// `executor.teardown()` is still invoked under a bounded timeout.
    pub async fn run(&self, task: impl Into<String>) -> AfcResult<RunState> {
        let prepared = match self.prepare_run(task.into()) {
            Ok(p) => p,
            Err(err) => {
                if let Some(exec) = &self.executor {
                    let _ = teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await;
                }
                return Err(err);
            }
        };
        let (options, effects) = prepared;
        run_code_agent(options, &effects).await
    }

    fn prepare_run(&self, task: String) -> AfcResult<(AgentOptions, AgentEffects)> {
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

        let cwd_str = self.cwd.to_string_lossy().into_owned();
        let protocol = code_space_protocol_prompt(&cwd_str, self.extra_protocol_note.as_deref());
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

        let executor: Arc<dyn CommandExecutor> = match &self.executor {
            Some(exec) => Arc::clone(exec),
            None => Arc::new(ShellExecutor::new(
                ShellExecutorConfig::new(&self.cwd)
                    .with_max_timeout(self.max_exec_timeout)
                    .with_redactor(self.redactor.clone()),
            )),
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
        let control = self.control.clone().unwrap_or_default();
        options.control = Some(control.clone());
        if let Some(max_total) = self.max_total_tokens {
            options.receipt_observer =
                Some(Arc::new(SwarmTokenBudget::new(Some(max_total), control)));
        }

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

/// High-level facade for the 4-phase bounded Swarm execution layer (`RFC 0003`).
///
/// Wires [`CharterSpec`] fail-closed model verification (for lead, worker, and optional
/// reviewer models), 3-channel prompt composition (`PromptComposer`), ancestor `AGENTS.md`
/// loading, [`WorktreeSandboxFactory`], and [`SwarmRunner`].
pub struct SwarmSpaceRunner {
    cwd: PathBuf,
    lead_model: String,
    worker_model: String,
    reviewer_model: Option<String>,
    lead_client: Arc<dyn ModelClient>,
    worker_client: Arc<dyn ModelClient>,
    reviewer_client: Option<Arc<dyn ModelClient>>,
    approval: Arc<dyn ApprovalGate>,
    sandbox_factory: Option<Arc<dyn SandboxFactory>>,
    store: Option<Arc<dyn RunStore>>,
    events: Option<Arc<dyn EventSink>>,
    charter: Option<CharterSpec>,
    authority_mode: CharterAuthorityMode,
    extra_instructions_path: Option<PathBuf>,
    redactor: SecretRedactor,
    max_exec_timeout: Duration,
    scout_targets: Vec<ScoutTarget>,
    max_parallel_workers: usize,
    scout_max_steps: u32,
    slice_max_steps: u32,
    integration_max_steps: u32,
    max_output_tokens: Option<u32>,
    max_total_tokens: Option<u64>,
    reasoning_effort: Option<ReasoningEffort>,
    keep_alive_interval: Option<Duration>,
    control: Option<RunControl>,
}

impl SwarmSpaceRunner {
    pub fn new(
        cwd: impl Into<PathBuf>,
        lead_model: impl Into<String>,
        worker_model: impl Into<String>,
        lead_client: Arc<dyn ModelClient>,
        worker_client: Arc<dyn ModelClient>,
        approval: Arc<dyn ApprovalGate>,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            lead_model: lead_model.into(),
            worker_model: worker_model.into(),
            reviewer_model: None,
            lead_client,
            worker_client,
            reviewer_client: None,
            approval,
            sandbox_factory: None,
            store: None,
            events: None,
            charter: None,
            authority_mode: CharterAuthorityMode::ClientBundled,
            extra_instructions_path: None,
            redactor: SecretRedactor::new(),
            max_exec_timeout: afc_core::DEFAULT_MAX_EXEC_TIMEOUT,
            scout_targets: Vec::new(),
            max_parallel_workers: DEFAULT_MAX_PARALLEL_WORKERS,
            scout_max_steps: 5,
            slice_max_steps: 12,
            integration_max_steps: 4,
            max_output_tokens: None,
            max_total_tokens: None,
            reasoning_effort: Some(ReasoningEffort::Medium),
            keep_alive_interval: None,
            control: None,
        }
    }

    pub fn with_reviewer(mut self, model: impl Into<String>, client: Arc<dyn ModelClient>) -> Self {
        self.reviewer_model = Some(model.into());
        self.reviewer_client = Some(client);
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

    pub fn with_sandbox_factory(mut self, factory: Arc<dyn SandboxFactory>) -> Self {
        self.sandbox_factory = Some(factory);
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

    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_max_exec_timeout(mut self, timeout: Duration) -> Self {
        self.max_exec_timeout = timeout;
        self
    }

    pub fn with_scout_targets(mut self, targets: Vec<ScoutTarget>) -> Self {
        self.scout_targets = targets;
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

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub fn with_max_total_tokens(mut self, tokens: u64) -> Self {
        self.max_total_tokens = Some(tokens);
        self
    }

    pub fn with_reasoning_effort(mut self, effort: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = effort;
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

    pub async fn run(&self, task: impl Into<String>) -> AfcResult<SwarmReceipt> {
        let model_validator: Option<afc_core::ModelValidator> = if let Some(charter) = &self.charter
        {
            charter
                .validate()
                .map_err(|err| AfcError::InvalidProtocol(format!("invalid charter spec: {err}")))?;
            let charter_clone = charter.clone();
            Some(Arc::new(move |model: &str| {
                if charter_clone.permits_model(model) {
                    Ok(())
                } else {
                    Err(AfcError::CharterDenied(format!(
                        "model '{model}' is not permitted by charter '{}' revision '{}'",
                        charter_clone.id, charter_clone.revision
                    )))
                }
            }))
        } else {
            None
        };

        let cwd_str = self.cwd.to_string_lossy().into_owned();
        let protocol = code_space_protocol_prompt(&cwd_str, None);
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

        let (channels, charter_receipt) = match (self.authority_mode, &self.charter) {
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

        let mut config = SwarmConfig::new(
            task,
            cwd_str,
            &self.lead_model,
            &self.worker_model,
            channels,
        )
        .with_scout_targets(self.scout_targets.clone())
        .with_max_parallel_workers(self.max_parallel_workers)
        .with_scout_max_steps(self.scout_max_steps)
        .with_slice_max_steps(self.slice_max_steps)
        .with_integration_max_steps(self.integration_max_steps)
        .with_reasoning_effort(self.reasoning_effort);

        if let Some(rm) = &self.reviewer_model {
            config = config.with_reviewer_model(rm.clone());
        }
        if let Some(cr) = charter_receipt {
            config = config.with_charter_receipt(cr);
        }
        if let Some(tokens) = self.max_output_tokens {
            config.max_output_tokens = Some(tokens);
        }
        if let Some(max_total) = self.max_total_tokens {
            config = config.with_max_total_tokens(max_total);
        }
        if let Some(interval) = self.keep_alive_interval {
            config = config.with_keep_alive_interval(interval);
        }
        if let Some(control) = self.control.clone() {
            config = config.with_control(control);
        }

        let sandbox_factory: Arc<dyn SandboxFactory> = match &self.sandbox_factory {
            Some(f) => Arc::clone(f),
            None => Arc::new(
                WorktreeSandboxFactory::new(&self.cwd)
                    .with_redactor(self.redactor.clone())
                    .with_max_exec_timeout(self.max_exec_timeout),
            ),
        };
        let store: Arc<dyn RunStore> = match &self.store {
            Some(s) => Arc::clone(s),
            None => Arc::new(MemoryRunStore::new()),
        };

        let effects = SwarmEffects {
            lead_model: Arc::clone(&self.lead_client),
            worker_model: Arc::clone(&self.worker_client),
            reviewer_model: self.reviewer_client.clone(),
            sandbox_factory,
            approval: Arc::clone(&self.approval),
            store,
            events: self.events.clone(),
            model_validator,
        };

        SwarmRunner::new(config, effects).run().await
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
        // Client-bundled charter provenance is recorded on RunState without falsifying
        // server-confirmed per-turn receipts.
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
            async fn execute(&self, _command: &str) -> AfcResult<Observation> {
                unreachable!("should not execute when charter denies model")
            }
            async fn teardown(&self) -> AfcResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let teardowns = Arc::new(AtomicUsize::new(0));
        let runner = CodeSpaceRunner::new(
            dir.path(),
            "disallowed-model",
            Arc::new(FixtureAdapter::new(vec![])),
            Arc::new(AlwaysApprove),
        )
        .with_charter(test_charter(), CharterAuthorityMode::ClientBundled)
        .with_executor(Arc::new(CountingExec(teardowns.clone())));

        let err = runner.run("should fail preflight").await.unwrap_err();
        assert!(matches!(err, AfcError::CharterDenied(_)));
        assert_eq!(teardowns.load(Ordering::SeqCst), 1);
    }
}
