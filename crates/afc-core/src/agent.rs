//! Injectable effects traits and durable execution loop for the bounded `code` space.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default bounded timeout enforced when invoking [`CommandExecutor::teardown`].
pub const DEFAULT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum consecutive text-only turns (zero tool calls) before failing closed.
const MAX_NO_TOOL_NUDGES: usize = 2;

const NO_TOOL_CALL_PROTOCOL_REMINDER: &str = "Protocol reminder: plain text and Markdown never execute commands or complete the run. Invoke the `exec` tool to run a shell command or invoke the `finish` tool with non-empty `summary` and `verification` to complete the task.";

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::board::{
    BoardStore, DEFAULT_BOARD_READ_LIMIT, NewBoardPost, PostKind, validate_agent_name,
};
use crate::error::{AfcError, AfcResult};
use crate::exec::Observation;
use crate::guards::DetachedWorktree;
use crate::ir::{
    CharterReceiptRef, CodeToolCall, PromptChannels, ReasoningEffort, Role, ToolChoicePolicy,
    TurnItem, TurnRequest, TurnResponse,
};
use crate::protocol::{models_match, parse_turn_output, validate_channels, validate_history};
use crate::store::{
    AdvisoryReview, AgentEvent, RUN_STATE_VERSION, RecordedReview, RunEventRecord, RunState,
    RunStatus, RunStore, TurnReceipt, WorktreeApplication, WorktreeOutcome,
};

/// Cooperative cancellation and pause control shared between caller and [`run_code_agent`].
///
/// Supports hierarchical parent→child propagation via [`Self::child`]: cancelling a parent
/// immediately cancels all descendants and wakes tasks parked in [`Self::checkpoint`] or
/// [`Self::wait_cancelled`]. Cancelling a child never cancels its parent.
#[derive(Debug, Clone)]
pub struct RunControl {
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    paused_tx: Arc<watch::Sender<bool>>,
    children: Arc<Mutex<Vec<RunControl>>>,
}

impl Default for RunControl {
    fn default() -> Self {
        Self::new()
    }
}

impl RunControl {
    /// Creates an active, unpaused, uncancelled control handle.
    pub fn new() -> Self {
        let (paused_tx, _rx) = watch::channel(false);
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            paused_tx: Arc::new(paused_tx),
            children: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a child [`RunControl`] linked to `self`.
    ///
    /// If `self` is already cancelled, the returned child starts cancelled immediately.
    /// Subsequent [`Self::cancel`] calls on `self` propagate immediately to all children.
    pub fn child(&self) -> Self {
        let child = Self::new();
        if self.is_paused() {
            child.pause();
        }
        let mut guard = self.children.lock().unwrap();
        if self.is_cancelled() {
            child.cancel();
        } else {
            guard.push(child.clone());
        }
        child
    }

    /// Signals cancellation and wakes any task currently waiting in [`Self::checkpoint`]
    /// or [`Self::wait_cancelled`], propagating immediately to all child controls.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        let children: Vec<RunControl> = {
            let guard = self.children.lock().unwrap();
            guard.clone()
        };
        for child in children {
            child.cancel();
        }
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves as soon as cancellation is signalled (or immediately if already cancelled).
    pub async fn wait_cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        loop {
            let notified = self.cancel_notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }

    /// Pauses execution at the next checkpoint until [`Self::resume`] or [`Self::cancel`].
    pub fn pause(&self) {
        self.paused_tx.send_replace(true);
        let children: Vec<RunControl> = self.children.lock().unwrap().clone();
        for child in children {
            child.pause();
        }
    }

    /// Resumes execution if paused.
    pub fn resume(&self) {
        self.paused_tx.send_replace(false);
        let children: Vec<RunControl> = self.children.lock().unwrap().clone();
        for child in children {
            child.resume();
        }
    }

    /// Returns `true` if currently paused.
    pub fn is_paused(&self) -> bool {
        *self.paused_tx.borrow()
    }

    /// Waits while paused (waking immediately on resume or cancel) and returns
    /// `Err(AfcError::Cancelled)` if cancelled.
    pub async fn checkpoint(&self) -> AfcResult<()> {
        if self.is_cancelled() {
            return Err(AfcError::Cancelled("run cancelled by operator".to_string()));
        }
        let mut rx = self.paused_tx.subscribe();
        while *rx.borrow() {
            if self.is_cancelled() {
                return Err(AfcError::Cancelled(
                    "run cancelled while paused".to_string(),
                ));
            }
            tokio::select! {
                _ = self.cancel_notify.notified() => {
                    if self.is_cancelled() {
                        return Err(AfcError::Cancelled(
                            "run cancelled while paused".to_string(),
                        ));
                    }
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
        if self.is_cancelled() {
            return Err(AfcError::Cancelled("run cancelled by operator".to_string()));
        }
        Ok(())
    }
}

/// Model client abstraction invoked once per step in [`run_code_agent`].
#[async_trait]
pub trait ModelClient: Send + Sync {
    /// Executes a single provider-neutral model turn.
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse>;

    /// Optional pre-flight envelope fit check before issuing a model turn.
    fn context_fits(&self, _request: &TurnRequest) -> bool {
        true
    }
}

/// Command execution hook invoked only after approval succeeds.
#[async_trait]
pub trait CommandExecutor: Send + Sync {
    /// Executes a single shell command and returns a redacted, bounded [`Observation`].
    async fn execute(&self, command: &str) -> AfcResult<Observation>;

    /// Executes with an optional timeout; existing executors may use their default.
    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        let _ = timeout_secs;
        self.execute(command).await
    }

    /// Optional periodic heartbeat hook invoked while awaiting long upstream model calls
    /// so remote container or Durable Object executors do not hit idle eviction mid-turn.
    async fn keep_alive(&self) -> AfcResult<()> {
        Ok(())
    }

    /// Optional idempotent lifecycle cleanup hook invoked on every run exit path
    /// (normal completion, step limit, approval denial, errors, and operator abort).
    async fn teardown(&self) -> AfcResult<()> {
        Ok(())
    }
}

#[async_trait]
impl<T: CommandExecutor + ?Sized> CommandExecutor for Arc<T> {
    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        (**self).execute(command).await
    }

    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        (**self).execute_with_timeout(command, timeout_secs).await
    }

    async fn keep_alive(&self) -> AfcResult<()> {
        (**self).keep_alive().await
    }

    async fn teardown(&self) -> AfcResult<()> {
        (**self).teardown().await
    }
}

/// Invokes [`CommandExecutor::teardown`] under a strict wall-clock ceiling so cleanup
/// can never hang indefinitely on an unresponsive remote sandbox.
pub async fn teardown_executor(executor: &dyn CommandExecutor, timeout: Duration) -> AfcResult<()> {
    match tokio::time::timeout(timeout, executor.teardown()).await {
        Ok(result) => result,
        Err(_elapsed) => Err(AfcError::Execution(format!(
            "executor teardown timed out after {}ms",
            timeout.as_millis()
        ))),
    }
}

/// Explicit execution authority gate.
///
/// A command is ONLY executed when [`ApprovalGate::approve`] returns `Ok(true)`.
/// Advisory reviews may inform this decision, but can never replace or bypass it.
#[async_trait]
pub trait ApprovalGate: Send + Sync {
    /// Returns `Ok(true)` to authorize executing `command`, or `Ok(false)` to deny it.
    async fn approve(&self, command: &str, review: Option<&AdvisoryReview>) -> AfcResult<bool>;
}

/// Advisory command reviewer hook.
///
/// Reviewers are strictly advisory (`AdvisoryReview::advisory == true`) and can never
/// grant execution authority on their own.
#[async_trait]
pub trait AdvisoryReviewer: Send + Sync {
    /// Evaluates a proposed `command` in the context of `task`.
    async fn review(&self, task: &str, command: &str) -> AfcResult<AdvisoryReview>;
}

/// Streaming/observer sink notified synchronously of lifecycle events.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: &AgentEvent);
}

/// Approval gate that authorizes every command (for non-interactive tests or explicit `--yes`).
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysApprove;

#[async_trait]
impl ApprovalGate for AlwaysApprove {
    async fn approve(&self, _command: &str, _review: Option<&AdvisoryReview>) -> AfcResult<bool> {
        Ok(true)
    }
}

/// Approval gate that denies every command.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysDeny;

#[async_trait]
impl ApprovalGate for AlwaysDeny {
    async fn approve(&self, _command: &str, _review: Option<&AdvisoryReview>) -> AfcResult<bool> {
        Ok(false)
    }
}

/// Event sink that discards all events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: &AgentEvent) {}
}

/// Event sink that collects emitted events in memory (useful for tests and inspection).
#[derive(Debug, Default)]
pub struct CollectingEventSink {
    events: Mutex<Vec<AgentEvent>>,
}

impl CollectingEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<AgentEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for CollectingEventSink {
    fn emit(&self, event: &AgentEvent) {
        self.events.lock().unwrap().push(event.clone());
    }
}

/// Optional per-turn receipt observer invoked immediately after a [`TurnReceipt`] is
/// recorded and BEFORE terminal validation (Invariant #6).
///
/// Returning `Err(...)` fails the run cleanly (for example when a shared token budget
/// is exceeded).
pub trait TurnReceiptObserver: Send + Sync {
    fn on_receipt(&self, receipt: &TurnReceipt) -> AfcResult<()>;
}

/// Shared coordination board attachment for mid-flight peer reconciliation in [`run_code_agent`].
#[derive(Clone)]
pub struct BoardAttachment {
    pub store: Arc<dyn BoardStore>,
    pub agent_name: String,
    /// When `true` (default), unread relevant board updates are injected into each `exec`
    /// [`TurnItem::ToolResult`] (`output["board_updates"]`), a [`PostKind::Finish`] summary is
    /// posted after successful finalization, and claims are released on every exit path.
    pub auto_reconcile: bool,
}

impl BoardAttachment {
    pub fn new(store: Arc<dyn BoardStore>, agent_name: impl Into<String>) -> Self {
        Self {
            store,
            agent_name: agent_name.into(),
            auto_reconcile: true,
        }
    }

    pub fn with_auto_reconcile(mut self, auto_reconcile: bool) -> Self {
        self.auto_reconcile = auto_reconcile;
        self
    }
}

impl std::fmt::Debug for BoardAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardAttachment")
            .field("agent_name", &self.agent_name)
            .field("auto_reconcile", &self.auto_reconcile)
            .finish()
    }
}

/// Configuration for a single bounded `code` space agent run.
#[derive(Clone)]
pub struct AgentOptions {
    pub task: String,
    pub cwd: String,
    pub model: String,
    pub channels: PromptChannels,
    pub max_steps: u32,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Optional locally composed charter provenance stored on [`RunState::charter_receipt`].
    /// Never copied into server-confirmed per-turn [`TurnReceipt::charter_receipt`].
    pub charter_receipt: Option<CharterReceiptRef>,
    pub metadata: BTreeMap<String, String>,
    pub run_id: Option<String>,
    pub control: Option<RunControl>,
    /// Bounded timeout applied to [`CommandExecutor::teardown`] on exit.
    pub teardown_timeout: Duration,
    /// When `true` (default) and `max_steps > 1`, attaches a penultimate-turn `step_budget_notice`
    /// and sets [`ToolChoicePolicy::FinishOnly`] on the final step (`step == max_steps`).
    pub enforce_final_step_finish: bool,
    /// Optional heartbeat interval for [`CommandExecutor::keep_alive`] during model queries.
    pub keep_alive_interval: Option<Duration>,
    /// Optional observer invoked right after each [`TurnReceipt`] is recorded (before validation).
    pub receipt_observer: Option<Arc<dyn TurnReceiptObserver>>,
    /// Optional shared coordination board attachment for mid-flight updates and claim cleanup.
    pub board: Option<BoardAttachment>,
}

impl std::fmt::Debug for AgentOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentOptions")
            .field("task", &self.task)
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("max_steps", &self.max_steps)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("run_id", &self.run_id)
            .field("enforce_final_step_finish", &self.enforce_final_step_finish)
            .field("keep_alive_interval", &self.keep_alive_interval)
            .field("board", &self.board)
            .finish()
    }
}

/// Default maximum agent turns (runaway-loop backstop).
pub const DEFAULT_MAX_STEPS: u32 = 50;

impl AgentOptions {
    /// Creates options with sensible defaults (`max_steps = DEFAULT_MAX_STEPS`, `enforce_final_step_finish = true`).
    pub fn new(
        task: impl Into<String>,
        cwd: impl Into<String>,
        model: impl Into<String>,
        channels: PromptChannels,
    ) -> Self {
        Self {
            task: task.into(),
            cwd: cwd.into(),
            model: model.into(),
            channels,
            max_steps: DEFAULT_MAX_STEPS,
            max_output_tokens: None,
            reasoning_effort: None,
            charter_receipt: None,
            metadata: BTreeMap::new(),
            run_id: None,
            control: None,
            teardown_timeout: DEFAULT_TEARDOWN_TIMEOUT,
            enforce_final_step_finish: true,
            keep_alive_interval: None,
            receipt_observer: None,
            board: None,
        }
    }

    pub fn with_board(mut self, store: Arc<dyn BoardStore>, agent_name: impl Into<String>) -> Self {
        self.board = Some(BoardAttachment::new(store, agent_name));
        self
    }

    pub fn with_board_attachment(mut self, attachment: BoardAttachment) -> Self {
        self.board = Some(attachment);
        self
    }

    pub fn with_enforce_final_step_finish(mut self, enforce: bool) -> Self {
        self.enforce_final_step_finish = enforce;
        self
    }

    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = Some(interval);
        self
    }

    pub fn with_receipt_observer(mut self, observer: Arc<dyn TurnReceiptObserver>) -> Self {
        self.receipt_observer = Some(observer);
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

    pub fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    pub fn with_charter_receipt(mut self, receipt: CharterReceiptRef) -> Self {
        self.charter_receipt = Some(receipt);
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

    pub fn with_teardown_timeout(mut self, timeout: Duration) -> Self {
        self.teardown_timeout = timeout;
        self
    }
}

/// Injectable effect handles required by [`run_code_agent`].
pub struct AgentEffects {
    pub model: Arc<dyn ModelClient>,
    pub executor: Arc<dyn CommandExecutor>,
    pub approval: Arc<dyn ApprovalGate>,
    pub reviewer: Option<Arc<dyn AdvisoryReviewer>>,
    pub store: Arc<dyn RunStore>,
    pub events: Option<Arc<dyn EventSink>>,
}

/// Runs the durable, fail-closed bounded `code` functional space loop.
///
/// Guaranteed invariants:
/// - Validates initial 3-channel prompt and task bounds before making any model call.
/// - Refuses silent model substitution (`AfcError::ModelMismatch`).
/// - Refuses incomplete terminal responses (`AfcError::IncompleteResponse`) after recording
///   the turn receipt/usage.
/// - Preserves `TurnItem::OpaqueReasoning` items verbatim for multi-turn replay.
/// - Enforces unique `call_id`s across the entire run and exact 1:1 `ToolCall` -> `ToolResult`
///   correlation, recording explicit `"denied"`, `"cancelled"`, or `"failed"` tool results
///   for any unexecuted calls in a batch.
/// - Handles `CodeToolCall::Finish` without spawning a shell or invoking `CommandExecutor`.
/// - Treats `AdvisoryReviewer` strictly as advisory — `ApprovalGate` always owns execution authority.
/// - Invokes [`CommandExecutor::teardown`] under a bounded timeout on every exit path.
pub async fn run_code_agent(options: AgentOptions, effects: &AgentEffects) -> AfcResult<RunState> {
    run_with_workspace(options, effects, None).await
}

/// Run with a detached workspace owned by the coordinator. The supplied executor
/// must run inside this worktree and leave its removal to this function.
pub async fn run_code_agent_in_worktree(
    options: AgentOptions,
    effects: &AgentEffects,
    worktree: DetachedWorktree,
    scope_id: &str,
    allowed_paths: &[String],
    read_only: bool,
) -> AfcResult<RunState> {
    let workspace = WorktreeRun {
        worktree,
        scope_id,
        allowed_paths,
        read_only,
    };
    run_with_workspace(options, effects, Some(workspace)).await
}

struct WorktreeRun<'a> {
    worktree: DetachedWorktree,
    scope_id: &'a str,
    allowed_paths: &'a [String],
    read_only: bool,
}

impl WorktreeRun<'_> {
    async fn apply(&self, outcome: &mut WorktreeOutcome, control: &RunControl) -> AfcResult<()> {
        let diff = self.worktree.collect_diff().await.inspect_err(|_| {
            outcome.application = WorktreeApplication::Failed;
        })?;
        // Respect cancellation up to the commit point. Once Git starts, await its decision.
        if let Err(err) = control.checkpoint().await {
            outcome.actual_paths = Some(diff.touched_paths);
            return Err(err);
        }
        let allowed = (!self.allowed_paths.is_empty()).then_some(self.allowed_paths);
        let result = self
            .worktree
            .apply_diff(self.scope_id, allowed, &diff)
            .await;
        outcome.application = match &result {
            Ok(()) if diff.touched_paths.is_empty() => WorktreeApplication::NoChanges,
            Ok(()) => WorktreeApplication::Applied,
            Err(AfcError::SliceScopeViolation { .. }) => WorktreeApplication::ScopeRejected,
            Err(_) => WorktreeApplication::Failed,
        };
        outcome.actual_paths = Some(diff.touched_paths);
        result
    }
}

async fn run_with_workspace(
    options: AgentOptions,
    effects: &AgentEffects,
    workspace: Option<WorktreeRun<'_>>,
) -> AfcResult<RunState> {
    let board = options
        .board
        .as_ref()
        .filter(|b| b.auto_reconcile && validate_agent_name(&b.agent_name).is_ok());
    let result = run_and_publish(&options, effects, workspace.as_ref(), board).await;
    // Single release point, including errors and cancellation. Do not release on proposal.
    if let Some(board) = board {
        let release = board.store.release_claims(&board.agent_name, &[]).await;
        if result.is_ok() {
            release?;
        }
    }
    result
}

async fn run_and_publish(
    options: &AgentOptions,
    effects: &AgentEffects,
    workspace: Option<&WorktreeRun<'_>>,
    board: Option<&BoardAttachment>,
) -> AfcResult<RunState> {
    let mut state = match start_run(options, effects, workspace.is_some()).await {
        Ok(state) => state,
        Err(err) => {
            // No run was started. In particular, never overwrite an existing run ID.
            let _ = teardown_executor(effects.executor.as_ref(), options.teardown_timeout).await;
            if let Some(ws) = workspace {
                let _ = ws.worktree.teardown().await;
            }
            return Err(err);
        }
    };
    let control = options.control.clone().unwrap_or_default();
    let mut event_seq = 0;
    let steps = run_steps(options, effects, &control, &mut state, &mut event_seq).await;
    // Scope/read-only executors perform their final rollback check on teardown.
    let teardown = teardown_executor(effects.executor.as_ref(), options.teardown_timeout)
        .await
        .map_err(|err| AfcError::Execution(format!("executor teardown failed: {err}")));
    let mut result = steps.and(teardown);
    if result.is_ok() && state.finish.is_some() {
        result = match (workspace, &mut state.worktree) {
            (Some(ws), Some(outcome)) if !ws.read_only => ws.apply(outcome, &control).await,
            _ => control.checkpoint().await,
        };
        match result {
            Ok(()) => state.status = RunStatus::Completed,
            Err(AfcError::Cancelled(msg)) => {
                state.status = RunStatus::Cancelled;
                state.error_code = Some("cancelled".to_string());
                state.error = Some(msg);
                result = Ok(());
            }
            Err(_) => {}
        }
    }
    if let (Some(ws), Some(outcome)) = (workspace, &mut state.worktree)
        && let Err(err) = ws.worktree.teardown().await
    {
        outcome.cleanup_error = Some(err.to_string());
        let message = if outcome.application == WorktreeApplication::Applied {
            "parent patch applied. Retry cleanup only"
        } else {
            "worktree cleanup failed"
        };
        result = result.and(Err(AfcError::Execution(format!("{message}: {err}"))));
    }

    if let Err(err) = &result {
        if state.status != RunStatus::Cancelled {
            state.status = RunStatus::Failed;
        }
        state.error_code = Some(err.error_code().to_string());
        state.error = Some(err.to_string());
    }
    if let Some(board) = board {
        let posted = post_outcome(&state, board).await;
        if result.is_ok()
            && let Err(err) = posted
        {
            state.status = RunStatus::Failed;
            state.error_code = Some(err.error_code().to_string());
            state.error = Some(err.to_string());
            result = Err(err);
        }
    }
    if state.error_code.is_none() {
        state.error_code = match state.status {
            RunStatus::Denied => Some("command_denied".to_string()),
            RunStatus::LimitReached => Some("step_limit_reached".to_string()),
            RunStatus::Cancelled => Some("cancelled".to_string()),
            RunStatus::Failed => Some("failed".to_string()),
            RunStatus::Running | RunStatus::Completed => None,
        };
    }
    let published = publish_terminal(&state, effects, &mut event_seq).await;
    result.and(published).map(|()| state)
}

async fn publish_terminal(
    state: &RunState,
    effects: &AgentEffects,
    event_seq: &mut u64,
) -> AfcResult<()> {
    effects.store.save_snapshot(state).await?;
    emit_and_log(
        effects,
        &state.id,
        event_seq,
        AgentEvent::RunFinished {
            run_id: state.id.clone(),
            status: state.status,
            steps: state.steps,
            error_code: state.error_code.clone(),
            error: state.error.clone(),
            worktree: state.worktree.clone(),
        },
    )
    .await
}

async fn post_outcome(state: &RunState, board: &BoardAttachment) -> AfcResult<()> {
    let actual = state
        .worktree
        .as_ref()
        .and_then(|w| w.actual_paths.as_ref());
    let (kind, body, paths) = match (&state.finish, state.status) {
        (Some(finish), RunStatus::Completed) => (
            PostKind::Finish,
            finish.summary.clone(),
            actual.unwrap_or(&finish.changed_files).clone(),
        ),
        _ if state.worktree.is_some() => (
            PostKind::Blocker,
            format!(
                "Run {} {:?}: {}",
                state.id,
                state.status,
                state.error.as_deref().unwrap_or("no patch applied")
            ),
            actual.cloned().unwrap_or_default(),
        ),
        _ => return Ok(()),
    };
    board
        .store
        .post(NewBoardPost {
            author: board.agent_name.clone(),
            kind,
            mentions: Vec::new(),
            paths,
            body,
        })
        .await?;
    Ok(())
}

async fn start_run(
    options: &AgentOptions,
    effects: &AgentEffects,
    detached: bool,
) -> AfcResult<RunState> {
    if options.max_steps == 0 {
        return Err(AfcError::InvalidProtocol(
            "max_steps must be at least 1".to_string(),
        ));
    }
    if options.model.trim().is_empty() {
        return Err(AfcError::InvalidProtocol(
            "options.model must be non-empty".to_string(),
        ));
    }
    if options.task.trim().is_empty() {
        return Err(AfcError::InvalidProtocol(
            "options.task must be non-empty".to_string(),
        ));
    }
    if let Some(board) = &options.board {
        validate_agent_name(&board.agent_name)?;
    }
    validate_channels(&options.channels)?;

    let initial_items = vec![TurnItem::Text {
        role: Role::User,
        content: options.task.clone(),
    }];
    validate_history(&initial_items)?;

    let run_id = options
        .run_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let state = RunState {
        version: RUN_STATE_VERSION,
        id: run_id,
        cwd: options.cwd.clone(),
        model: options.model.clone(),
        reasoning_effort: options.reasoning_effort,
        charter_receipt: options.charter_receipt.clone(),
        status: RunStatus::Running,
        steps: 0,
        channels: options.channels.clone(),
        items: initial_items,
        receipts: Vec::new(),
        reviews: Vec::new(),
        finish: None,
        worktree: detached.then(WorktreeOutcome::default),
        error_code: None,
        error: None,
        run_receipt: None,
    };

    if detached {
        effects.store.begin_worktree_run(&state).await?;
    } else {
        effects.store.save_snapshot(&state).await?;
    }
    Ok(state)
}

async fn run_steps(
    options: &AgentOptions,
    effects: &AgentEffects,
    control: &RunControl,
    state: &mut RunState,
    event_seq: &mut u64,
) -> AfcResult<()> {
    let run_started = Instant::now();
    emit_and_log(
        effects,
        &state.id,
        event_seq,
        AgentEvent::RunStarted {
            run_id: state.id.clone(),
            model: state.model.clone(),
            cwd: state.cwd.clone(),
        },
    )
    .await?;

    let mut consecutive_no_tool_turns: usize = 0;
    let mut board_last_seq: u64 = 0;

    while state.steps < options.max_steps {
        if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
            state.status = RunStatus::Cancelled;
            state.error = Some(msg);
            break;
        }

        let next_step = state.steps + 1;
        let is_final_step = options.enforce_final_step_finish
            && options.max_steps > 1
            && next_step == options.max_steps;
        let tool_choice = if is_final_step {
            Some(ToolChoicePolicy::FinishOnly)
        } else {
            None
        };

        let request = TurnRequest {
            model: options.model.clone(),
            channels: state.channels.clone(),
            items: state.items.clone(),
            max_output_tokens: options.max_output_tokens,
            reasoning_effort: options.reasoning_effort,
            tool_choice,
            metadata: options.metadata.clone(),
        };

        if !effects.model.context_fits(&request) {
            let approx_bytes = serde_json::to_vec(&request).map(|v| v.len()).unwrap_or(0);
            let err = AfcError::BudgetExceeded {
                actual_bytes: approx_bytes,
                max_bytes: 0,
                message: "request exceeds model client envelope budget".to_string(),
            };
            return Err(err);
        }

        state.steps += 1;
        emit_and_log(
            effects,
            &state.id,
            event_seq,
            AgentEvent::QueryStarted { step: state.steps },
        )
        .await?;

        let (response, rejection) = match query_with_keep_alive_and_cancel(
            effects,
            &request,
            control,
            options.keep_alive_interval,
        )
        .await
        {
            Ok(resp) => (resp, None),
            Err(AfcError::RejectedResponse { response, source }) => (*response, Some(source)),
            Err(AfcError::Cancelled(msg)) => {
                state.status = RunStatus::Cancelled;
                state.error = Some(msg);
                break;
            }
            Err(err) => {
                return Err(err);
            }
        };

        // Record turn receipt BEFORE terminal status / output validation so usage and
        // provenance are always accounted for even if the turn is incomplete or invalid.
        let receipt = TurnReceipt {
            step: state.steps,
            model: response.model.clone(),
            provider: response.provider.clone(),
            request_id: response.request_id.clone(),
            charter_receipt: response.charter_receipt.clone(),
            usage: response.usage.clone(),
            stop_reason: response.stop_reason.clone(),
        };
        state.receipts.push(receipt.clone());

        if let Some(observer) = &options.receipt_observer
            && let Err(err) = observer.on_receipt(&receipt)
        {
            return Err(err);
        }

        if let Some(err) = rejection {
            return Err(*err);
        }

        // Fail-closed model confirmation: never accept a silent model substitution.
        if !models_match(&options.model, &response.model) {
            let err = AfcError::ModelMismatch {
                requested: options.model.clone(),
                returned: response.model,
            };
            return Err(err);
        }

        // Fail-closed stop reason check.
        if !response.stop_reason.is_completed() {
            let err = AfcError::IncompleteResponse {
                stop_reason: response.stop_reason,
                message: "model turn did not reach completed status".to_string(),
            };
            return Err(err);
        }

        if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
            state.status = RunStatus::Cancelled;
            state.error = Some(msg);
            break;
        }

        let parsed = match parse_turn_output(&response.items) {
            Ok(parsed) => {
                consecutive_no_tool_turns = 0;
                parsed
            }
            Err(err) => {
                let text_only_turn = !response.items.is_empty()
                    && response.items.iter().all(|item| {
                        matches!(
                            item,
                            TurnItem::AssistantText { .. } | TurnItem::OpaqueReasoning { .. }
                        )
                    });
                if text_only_turn
                    && consecutive_no_tool_turns < MAX_NO_TOOL_NUDGES
                    && state.steps < options.max_steps
                {
                    let mut candidate_items = state.items.clone();
                    candidate_items.extend(response.items.iter().cloned());
                    candidate_items.push(TurnItem::Text {
                        role: Role::User,
                        content: NO_TOOL_CALL_PROTOCOL_REMINDER.to_string(),
                    });
                    if validate_history(&candidate_items).is_ok() {
                        consecutive_no_tool_turns += 1;
                        let assistant_text = response
                            .items
                            .iter()
                            .filter_map(|item| match item {
                                TurnItem::AssistantText { text, .. } if !text.is_empty() => {
                                    Some(text.as_str())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        state.items = candidate_items;
                        emit_and_log(
                            effects,
                            &state.id,
                            event_seq,
                            AgentEvent::TurnReceived {
                                step: state.steps,
                                model: response.model,
                                assistant_text,
                                tool_call_count: 0,
                            },
                        )
                        .await?;
                        effects.store.save_snapshot(state).await?;
                        continue;
                    }
                }
                return Err(err);
            }
        };

        // Enforce ToolChoicePolicy::FinishOnly on the final step (receipt is already recorded).
        if is_final_step && parsed.calls.iter().any(|c| !c.tool.is_finish()) {
            let err = AfcError::InvalidProtocol(
                "final step requires finish tool (ToolChoicePolicy::FinishOnly); exec is disallowed"
                    .to_string(),
            );
            return Err(err);
        }

        // Reject any call_id already seen in prior history.
        let prior_call_ids: HashSet<&str> = state
            .items
            .iter()
            .filter_map(|item| match item {
                TurnItem::ToolCall { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        for call in &parsed.calls {
            if prior_call_ids.contains(call.call_id.as_str()) {
                let err = AfcError::InvalidProtocol(format!(
                    "reused tool call_id '{}' from earlier turn",
                    call.call_id
                ));
                return Err(err);
            }
        }

        // Preserve all output items verbatim (including OpaqueReasoning for replay).
        state.items.extend(parsed.items.iter().cloned());
        emit_and_log(
            effects,
            &state.id,
            event_seq,
            AgentEvent::TurnReceived {
                step: state.steps,
                model: response.model,
                assistant_text: parsed.assistant_text,
                tool_call_count: parsed.calls.len(),
            },
        )
        .await?;
        effects.store.save_snapshot(state).await?;

        let mut pending_call_ids: Vec<String> =
            parsed.calls.iter().map(|c| c.call_id.clone()).collect();
        let mut step_error: Option<AfcError> = None;

        for call in parsed.calls {
            match call.tool {
                CodeToolCall::Finish(payload) => {
                    emit_and_log(
                        effects,
                        &state.id,
                        event_seq,
                        AgentEvent::FinishProposed {
                            step: state.steps,
                            call_id: call.call_id.clone(),
                            payload: payload.clone(),
                        },
                    )
                    .await?;
                    state.items.push(TurnItem::ToolResult {
                        call_id: call.call_id.clone(),
                        output: json!({
                            "status": if state.worktree.is_some() { "proposed" } else { "completed" },
                            "summary": payload.summary,
                            "verification": payload.verification,
                            "changed_files": payload.changed_files,
                        }),
                    });
                    // Protocol validation guarantees this is the only call on the turn.
                    state.finish = Some(payload);
                    return Ok(());
                }
                CodeToolCall::Exec {
                    command,
                    timeout_secs,
                } => {
                    if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
                        state.status = RunStatus::Cancelled;
                        state.error = Some(msg);
                        break;
                    }

                    emit_and_log(
                        effects,
                        &state.id,
                        event_seq,
                        AgentEvent::CommandProposed {
                            step: state.steps,
                            call_id: call.call_id.clone(),
                            command: command.clone(),
                        },
                    )
                    .await?;

                    // Advisory review (optional). Forced `advisory = true`; never grants authority.
                    let advisory_review = if let Some(reviewer) = &effects.reviewer {
                        match reviewer.review(&options.task, &command).await {
                            Ok(mut rev) => {
                                rev.advisory = true;
                                state.reviews.push(RecordedReview {
                                    step: state.steps,
                                    call_id: call.call_id.clone(),
                                    command: command.clone(),
                                    review: rev.clone(),
                                });
                                emit_and_log(
                                    effects,
                                    &state.id,
                                    event_seq,
                                    AgentEvent::CommandReviewed {
                                        step: state.steps,
                                        call_id: call.call_id.clone(),
                                        command: command.clone(),
                                        review: rev.clone(),
                                    },
                                )
                                .await?;
                                effects.store.save_snapshot(state).await?;
                                Some(rev)
                            }
                            Err(AfcError::Cancelled(msg)) => {
                                state.status = RunStatus::Cancelled;
                                state.error = Some(msg);
                                break;
                            }
                            Err(err) => {
                                step_error = Some(err);
                                break;
                            }
                        }
                    } else {
                        None
                    };

                    if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
                        state.status = RunStatus::Cancelled;
                        state.error = Some(msg);
                        break;
                    }

                    // Explicit approval gate: always required before shell execution.
                    let approved = match effects
                        .approval
                        .approve(&command, advisory_review.as_ref())
                        .await
                    {
                        Ok(flag) => flag,
                        Err(AfcError::Cancelled(msg)) => {
                            state.status = RunStatus::Cancelled;
                            state.error = Some(msg);
                            break;
                        }
                        Err(err) => {
                            step_error = Some(err);
                            break;
                        }
                    };

                    emit_and_log(
                        effects,
                        &state.id,
                        event_seq,
                        AgentEvent::ApprovalDecision {
                            step: state.steps,
                            call_id: call.call_id.clone(),
                            command: command.clone(),
                            approved,
                        },
                    )
                    .await?;

                    if !approved {
                        state.status = RunStatus::Denied;
                        state.error_code = Some("command_denied".to_string());
                        if state.error.is_none() {
                            state.error =
                                Some("command execution denied by approval gate".to_string());
                        }
                        break;
                    }

                    if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
                        state.status = RunStatus::Cancelled;
                        state.error = Some(msg);
                        break;
                    }

                    let observation = match effects
                        .executor
                        .execute_with_timeout(&command, timeout_secs)
                        .await
                    {
                        Ok(obs) => obs,
                        Err(AfcError::Cancelled(msg)) => {
                            state.status = RunStatus::Cancelled;
                            state.error = Some(msg);
                            break;
                        }
                        Err(err) => {
                            step_error = Some(err);
                            break;
                        }
                    };

                    let mut output_value = serde_json::to_value(&observation).map_err(|err| {
                        AfcError::InvalidProtocol(format!("failed to serialize observation: {err}"))
                    })?;
                    let (cum_in, cum_out) = state
                        .receipts
                        .iter()
                        .filter_map(|r| r.usage.as_ref())
                        .fold((0u64, 0u64), |(i, o), usage| {
                            (
                                i.saturating_add(usage.input_tokens),
                                o.saturating_add(usage.output_tokens),
                            )
                        });
                    output_value["meter"] = json!({
                        "step": state.steps, "max_steps": options.max_steps,
                        "input_tokens": cum_in, "output_tokens": cum_out,
                        "elapsed_secs": run_started.elapsed().as_secs()
                    });
                    if options.enforce_final_step_finish
                        && options.max_steps > 1
                        && state.steps + 1 == options.max_steps
                    {
                        output_value["step_budget_notice"] = json!(
                            "Final step next: exec will be disabled (ToolChoicePolicy::FinishOnly). Call finish on the next turn."
                        );
                    }
                    if let Some(board) = &options.board
                        && board.auto_reconcile
                    {
                        let recent = match board
                            .store
                            .read_since(board_last_seq, DEFAULT_BOARD_READ_LIMIT)
                            .await
                        {
                            Ok(posts) => posts,
                            Err(err) => {
                                step_error = Some(err);
                                break;
                            }
                        };
                        if let Some(max_seq) = recent.last().map(|p| p.seq) {
                            board_last_seq = max_seq;
                        }
                        let relevant: Vec<_> = recent
                            .into_iter()
                            .filter(|p| p.is_relevant_to(&board.agent_name))
                            .collect();
                        if !relevant.is_empty() {
                            match serde_json::to_value(&relevant) {
                                Ok(val) => output_value["board_updates"] = val,
                                Err(err) => {
                                    step_error = Some(AfcError::InvalidProtocol(format!(
                                        "failed to serialize board_updates: {err}"
                                    )));
                                    break;
                                }
                            }
                        }
                    }
                    state.items.push(TurnItem::ToolResult {
                        call_id: call.call_id.clone(),
                        output: output_value,
                    });
                    pending_call_ids.retain(|id| id != &call.call_id);

                    emit_and_log(
                        effects,
                        &state.id,
                        event_seq,
                        AgentEvent::CommandObserved {
                            step: state.steps,
                            call_id: call.call_id.clone(),
                            observation,
                        },
                    )
                    .await?;
                    effects.store.save_snapshot(state).await?;
                }
            }
        }

        // Correlate EVERY unexecuted call_id so history always maintains exact 1:1 pairing.
        if !pending_call_ids.is_empty() {
            let outcome_status = if step_error.is_some() {
                "failed"
            } else if state.status == RunStatus::Cancelled || control.is_cancelled() {
                "cancelled"
            } else if state.status == RunStatus::Denied {
                "denied"
            } else {
                "failed"
            };
            let reason = match outcome_status {
                "denied" => "Command not executed: denied by approval gate",
                "cancelled" => "Command not executed: run cancelled",
                _ => "Command not executed: execution failed",
            };
            for call_id in pending_call_ids {
                state.items.push(TurnItem::ToolResult {
                    call_id,
                    output: json!({
                        "status": outcome_status,
                        "error": reason,
                    }),
                });
            }
        }

        if let Some(err) = step_error {
            return Err(err);
        }

        if state.status != RunStatus::Running {
            break;
        }
    }

    if state.status == RunStatus::Running {
        state.status = RunStatus::LimitReached;
        state.error_code = Some("step_limit_reached".to_string());
        if state.error.is_none() {
            state.error = Some(format!(
                "step limit reached ({} of {} steps)",
                state.steps, options.max_steps
            ));
        }
    }

    Ok(())
}

async fn query_with_keep_alive_and_cancel(
    effects: &AgentEffects,
    request: &TurnRequest,
    control: &RunControl,
    keep_alive_interval: Option<Duration>,
) -> AfcResult<TurnResponse> {
    let query_fut = effects.model.query(request);
    tokio::pin!(query_fut);

    if let Some(interval) = keep_alive_interval.filter(|d| !d.is_zero()) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = control.wait_cancelled() => {
                    return Err(AfcError::Cancelled(
                        "run cancelled while awaiting model".to_string(),
                    ));
                }
                res = &mut query_fut => return res,
                _ = ticker.tick() => {
                    let _ = effects.executor.keep_alive().await;
                }
            }
        }
    } else {
        tokio::select! {
            biased;
            _ = control.wait_cancelled() => {
                Err(AfcError::Cancelled(
                    "run cancelled while awaiting model".to_string(),
                ))
            }
            res = &mut query_fut => res,
        }
    }
}

async fn emit_and_log(
    effects: &AgentEffects,
    run_id: &str,
    event_seq: &mut u64,
    event: AgentEvent,
) -> AfcResult<()> {
    *event_seq += 1;
    let record = RunEventRecord {
        seq: *event_seq,
        run_id: run_id.to_string(),
        event,
    };
    effects.store.append_event(&record).await?;
    if let Some(sink) = &effects.events {
        sink.emit(&record.event);
    }
    Ok(())
}
