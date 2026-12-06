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

use crate::error::{AfcError, AfcResult};
use crate::exec::Observation;
use crate::ir::{
    CharterReceiptRef, CodeToolCall, PromptChannels, ReasoningEffort, Role, TurnItem, TurnRequest,
    TurnResponse,
};
use crate::protocol::{parse_turn_output, validate_channels, validate_history};
use crate::store::{
    AdvisoryReview, AgentEvent, RUN_STATE_VERSION, RecordedReview, RunEventRecord, RunState,
    RunStatus, RunStore, TurnReceipt,
};

/// Cooperative cancellation and pause control shared between caller and [`run_code_agent`].
#[derive(Debug, Clone)]
pub struct RunControl {
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    paused_tx: Arc<watch::Sender<bool>>,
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
        }
    }

    /// Signals cancellation and wakes any task currently waiting in [`Self::checkpoint`].
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Pauses execution at the next checkpoint until [`Self::resume`] or [`Self::cancel`].
    pub fn pause(&self) {
        self.paused_tx.send_replace(true);
    }

    /// Resumes execution if paused.
    pub fn resume(&self) {
        self.paused_tx.send_replace(false);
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

    /// Optional idempotent lifecycle cleanup hook invoked on every run exit path
    /// (normal completion, step limit, approval denial, errors, and operator abort).
    async fn teardown(&self) -> AfcResult<()> {
        Ok(())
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

/// Configuration for a single bounded `code` space agent run.
#[derive(Debug, Clone)]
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
}

impl AgentOptions {
    /// Creates options with sensible defaults (`max_steps = 20`).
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
            max_steps: 20,
            max_output_tokens: None,
            reasoning_effort: None,
            charter_receipt: None,
            metadata: BTreeMap::new(),
            run_id: None,
            control: None,
            teardown_timeout: DEFAULT_TEARDOWN_TIMEOUT,
        }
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
    let teardown_timeout = options.teardown_timeout;
    let result = run_code_agent_inner(options, effects).await;
    let teardown_result = teardown_executor(effects.executor.as_ref(), teardown_timeout).await;
    match (result, teardown_result) {
        (Ok(state), Ok(())) => Ok(state),
        (Ok(state), Err(teardown_err)) => Err(AfcError::Execution(format!(
            "run finished with status {:?}, but executor teardown failed: {teardown_err}",
            state.status
        ))),
        (Err(primary_err), _) => Err(primary_err),
    }
}

async fn run_code_agent_inner(
    options: AgentOptions,
    effects: &AgentEffects,
) -> AfcResult<RunState> {
    let run_started = Instant::now();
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
    validate_channels(&options.channels)?;

    let initial_items = vec![TurnItem::Text {
        role: Role::User,
        content: options.task.clone(),
    }];
    validate_history(&initial_items)?;

    let control = options.control.clone().unwrap_or_default();
    let run_id = options
        .run_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let mut state = RunState {
        version: RUN_STATE_VERSION,
        id: run_id.clone(),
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
        error: None,
    };

    let mut event_seq: u64 = 0;

    effects.store.save_snapshot(&state).await?;
    emit_and_log(
        effects,
        &state.id,
        &mut event_seq,
        AgentEvent::RunStarted {
            run_id: state.id.clone(),
            model: state.model.clone(),
            cwd: state.cwd.clone(),
        },
    )
    .await?;

    let mut consecutive_no_tool_turns: usize = 0;

    while state.steps < options.max_steps {
        if let Err(AfcError::Cancelled(msg)) = control.checkpoint().await {
            state.status = RunStatus::Cancelled;
            state.error = Some(msg);
            break;
        }

        let request = TurnRequest {
            model: options.model.clone(),
            channels: state.channels.clone(),
            items: state.items.clone(),
            max_output_tokens: options.max_output_tokens,
            reasoning_effort: options.reasoning_effort,
            metadata: options.metadata.clone(),
        };

        if !effects.model.context_fits(&request) {
            let approx_bytes = serde_json::to_vec(&request).map(|v| v.len()).unwrap_or(0);
            let err = AfcError::BudgetExceeded {
                actual_bytes: approx_bytes,
                max_bytes: 0,
                message: "request exceeds model client envelope budget".to_string(),
            };
            return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
        }

        state.steps += 1;
        emit_and_log(
            effects,
            &state.id,
            &mut event_seq,
            AgentEvent::QueryStarted { step: state.steps },
        )
        .await?;

        let response = match effects.model.query(&request).await {
            Ok(resp) => resp,
            Err(AfcError::Cancelled(msg)) => {
                state.status = RunStatus::Cancelled;
                state.error = Some(msg);
                break;
            }
            Err(err) => {
                return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
            }
        };

        // Record turn receipt BEFORE terminal status / output validation so usage and
        // provenance are always accounted for even if the turn is incomplete or invalid.
        state.receipts.push(TurnReceipt {
            step: state.steps,
            model: response.model.clone(),
            provider: response.provider.clone(),
            request_id: response.request_id.clone(),
            charter_receipt: response.charter_receipt.clone(),
            usage: response.usage.clone(),
            stop_reason: response.stop_reason.clone(),
        });

        // Fail-closed model confirmation: never accept a silent model substitution.
        if response.model != options.model {
            let err = AfcError::ModelMismatch {
                requested: options.model.clone(),
                returned: response.model,
            };
            return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
        }

        // Fail-closed stop reason check.
        if !response.stop_reason.is_completed() {
            let err = AfcError::IncompleteResponse {
                stop_reason: response.stop_reason,
                message: "model turn did not reach completed status".to_string(),
            };
            return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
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
                            &mut event_seq,
                            AgentEvent::TurnReceived {
                                step: state.steps,
                                model: response.model,
                                assistant_text,
                                tool_call_count: 0,
                            },
                        )
                        .await?;
                        effects.store.save_snapshot(&state).await?;
                        continue;
                    }
                }
                return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
            }
        };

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
                return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
            }
        }

        // Preserve all output items verbatim (including OpaqueReasoning for replay).
        state.items.extend(parsed.items.iter().cloned());
        emit_and_log(
            effects,
            &state.id,
            &mut event_seq,
            AgentEvent::TurnReceived {
                step: state.steps,
                model: response.model,
                assistant_text: parsed.assistant_text,
                tool_call_count: parsed.calls.len(),
            },
        )
        .await?;
        effects.store.save_snapshot(&state).await?;

        let mut pending_call_ids: Vec<String> =
            parsed.calls.iter().map(|c| c.call_id.clone()).collect();
        let mut step_error: Option<AfcError> = None;

        for call in parsed.calls {
            match call.tool {
                CodeToolCall::Finish(payload) => {
                    emit_and_log(
                        effects,
                        &state.id,
                        &mut event_seq,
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
                            "status": "completed",
                            "summary": payload.summary,
                            "verification": payload.verification,
                            "changed_files": payload.changed_files,
                        }),
                    });
                    pending_call_ids.retain(|id| id != &call.call_id);
                    state.finish = Some(payload);
                    state.status = RunStatus::Completed;
                    break;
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
                        &mut event_seq,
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
                                    &mut event_seq,
                                    AgentEvent::CommandReviewed {
                                        step: state.steps,
                                        call_id: call.call_id.clone(),
                                        command: command.clone(),
                                        review: rev.clone(),
                                    },
                                )
                                .await?;
                                effects.store.save_snapshot(&state).await?;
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
                        &mut event_seq,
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
                    state.items.push(TurnItem::ToolResult {
                        call_id: call.call_id.clone(),
                        output: output_value,
                    });
                    pending_call_ids.retain(|id| id != &call.call_id);

                    emit_and_log(
                        effects,
                        &state.id,
                        &mut event_seq,
                        AgentEvent::CommandObserved {
                            step: state.steps,
                            call_id: call.call_id.clone(),
                            observation,
                        },
                    )
                    .await?;
                    effects.store.save_snapshot(&state).await?;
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
            return fail_and_persist(&mut state, effects, &mut event_seq, err).await;
        }

        if state.status != RunStatus::Running {
            break;
        }
    }

    if state.status == RunStatus::Running {
        state.status = RunStatus::LimitReached;
    }

    effects.store.save_snapshot(&state).await?;
    emit_and_log(
        effects,
        &state.id,
        &mut event_seq,
        AgentEvent::RunFinished {
            run_id: state.id.clone(),
            status: state.status,
            steps: state.steps,
            error: state.error.clone(),
        },
    )
    .await?;

    Ok(state)
}

async fn fail_and_persist(
    state: &mut RunState,
    effects: &AgentEffects,
    event_seq: &mut u64,
    err: AfcError,
) -> AfcResult<RunState> {
    state.status = RunStatus::Failed;
    state.error = Some(err.to_string());
    let _ = effects.store.save_snapshot(state).await;
    let _ = emit_and_log(
        effects,
        &state.id,
        event_seq,
        AgentEvent::RunFinished {
            run_id: state.id.clone(),
            status: state.status,
            steps: state.steps,
            error: state.error.clone(),
        },
    )
    .await;
    Err(err)
}

async fn emit_and_log(
    effects: &AgentEffects,
    run_id: &str,
    event_seq: &mut u64,
    event: AgentEvent,
) -> AfcResult<()> {
    if let Some(sink) = &effects.events {
        sink.emit(&event);
    }
    *event_seq += 1;
    effects
        .store
        .append_event(&RunEventRecord {
            seq: *event_seq,
            run_id: run_id.to_string(),
            event,
        })
        .await
}
