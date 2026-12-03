//! Deterministic scriptable [`ModelClient`] for offline tests and CLI smoke demos.

use std::collections::VecDeque;
use std::sync::Mutex;

use afc_core::{
    AfcError, AfcResult, CharterReceiptRef, CodeToolCall, FinishPayload, ModelClient,
    ReasoningEffort, StopReason, TokenUsage, TurnItem, TurnRequest, TurnResponse, async_trait,
    validate_turn_request,
};

/// One scripted outcome yielded by [`FixtureAdapter`].
#[derive(Debug, Clone)]
pub enum FixtureTurn {
    /// Return a complete [`TurnResponse`]. If `response.model` is empty, the requested
    /// model name is echoed back automatically.
    Response(Box<TurnResponse>),
    /// Simulate a backend returning a different model identifier than requested.
    ModelMismatch {
        returned_model: String,
        items: Vec<TurnItem>,
    },
    /// Simulate a non-`Completed` terminal stop reason (for example `MaxTokens`).
    Incomplete {
        stop_reason: StopReason,
        items: Vec<TurnItem>,
    },
    /// Simulate an arbitrary transport or protocol failure message.
    TransportError { retryable: bool, message: String },
}

impl FixtureTurn {
    /// Wraps a complete [`TurnResponse`] as a scripted turn.
    pub fn response(response: TurnResponse) -> Self {
        Self::Response(Box::new(response))
    }

    /// Convenience constructor for a single `exec` tool call turn.
    pub fn exec(call_id: impl Into<String>, command: impl Into<String>) -> Self {
        Self::exec_with_optional_timeout(call_id, command, None)
    }

    /// Convenience constructor for an exec turn with a requested timeout.
    pub fn exec_with_timeout(
        call_id: impl Into<String>,
        command: impl Into<String>,
        timeout_secs: u64,
    ) -> Self {
        Self::exec_with_optional_timeout(call_id, command, Some(timeout_secs))
    }

    fn exec_with_optional_timeout(
        call_id: impl Into<String>,
        command: impl Into<String>,
        timeout_secs: Option<u64>,
    ) -> Self {
        Self::response(TurnResponse {
            model: String::new(),
            items: vec![TurnItem::ToolCall {
                call_id: call_id.into(),
                tool: CodeToolCall::Exec {
                    timeout_secs,
                    command: command.into(),
                },
            }],
            stop_reason: StopReason::Completed,
            usage: Some(TokenUsage {
                input_tokens: 120,
                output_tokens: 32,
                reasoning_tokens: Some(8),
                cached_input_tokens: None,
                total_tokens: Some(152),
            }),
            request_id: Some("fixture-req".to_string()),
            charter_receipt: None,
            provider: Some("fixture".to_string()),
        })
    }

    /// Convenience constructor for a single `finish` tool call turn.
    pub fn finish(
        call_id: impl Into<String>,
        summary: impl Into<String>,
        verification: impl Into<String>,
        changed_files: Vec<String>,
    ) -> Self {
        Self::response(TurnResponse {
            model: String::new(),
            items: vec![TurnItem::ToolCall {
                call_id: call_id.into(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: summary.into(),
                    verification: verification.into(),
                    changed_files,
                }),
            }],
            stop_reason: StopReason::Completed,
            usage: Some(TokenUsage {
                input_tokens: 180,
                output_tokens: 48,
                reasoning_tokens: Some(12),
                cached_input_tokens: None,
                total_tokens: Some(228),
            }),
            request_id: Some("fixture-req".to_string()),
            charter_receipt: None,
            provider: Some("fixture".to_string()),
        })
    }
}

/// Deterministic, offline [`ModelClient`] that records every outbound [`TurnRequest`]
/// and yields scripted turns in FIFO order.
#[derive(Debug)]
pub struct FixtureAdapter {
    adapter_name: String,
    turns: Mutex<VecDeque<FixtureTurn>>,
    recorded: Mutex<Vec<TurnRequest>>,
    supported_efforts: Option<Vec<ReasoningEffort>>,
    max_request_bytes: Option<usize>,
    default_charter_receipt: Option<CharterReceiptRef>,
    fail_closed_response_checks: bool,
}

impl FixtureAdapter {
    /// Creates a fixture adapter seeded with scripted turns.
    ///
    /// By default, all [`ReasoningEffort`] variants are supported and response-level
    /// mismatch/incomplete simulations return the raw [`TurnResponse`] so callers (like
    /// `run_code_agent`) can exercise their own fail-closed checks; use
    /// [`Self::with_fail_closed_response_checks`] to enforce them inside the adapter too.
    pub fn new(turns: impl IntoIterator<Item = FixtureTurn>) -> Self {
        Self {
            adapter_name: "fixture".to_string(),
            turns: Mutex::new(turns.into_iter().collect()),
            recorded: Mutex::new(Vec::new()),
            supported_efforts: Some(vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ]),
            max_request_bytes: None,
            default_charter_receipt: None,
            fail_closed_response_checks: false,
        }
    }

    /// Overrides the adapter label reported in `AfcError::UnsupportedReasoningEffort`.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.adapter_name = name.into();
        self
    }

    /// Declares that this fixture adapter cannot honor any explicit `ReasoningEffort`.
    pub fn without_reasoning_effort_support(mut self) -> Self {
        self.supported_efforts = Some(Vec::new());
        self
    }

    /// Restricts supported `ReasoningEffort` levels to the given list.
    pub fn with_supported_efforts(mut self, efforts: Vec<ReasoningEffort>) -> Self {
        self.supported_efforts = Some(efforts);
        self
    }

    /// Enforces a serialized JSON UTF-8 byte ceiling on outbound [`TurnRequest`]s.
    pub fn with_max_request_bytes(mut self, max_bytes: usize) -> Self {
        self.max_request_bytes = Some(max_bytes);
        self
    }

    /// Attaches a default [`CharterReceiptRef`] to fixture responses that lack one.
    pub fn with_charter_receipt(mut self, receipt: CharterReceiptRef) -> Self {
        self.default_charter_receipt = Some(receipt);
        self
    }

    /// When enabled, `ModelMismatch` and `Incomplete` fixture turns immediately return
    /// typed `AfcError::ModelMismatch` / `AfcError::IncompleteResponse` from `query`.
    pub fn with_fail_closed_response_checks(mut self, enabled: bool) -> Self {
        self.fail_closed_response_checks = enabled;
        self
    }

    /// Returns a snapshot of every outbound [`TurnRequest`] observed so far.
    pub fn recorded_requests(&self) -> Vec<TurnRequest> {
        self.recorded
            .lock()
            .expect("fixture recorded lock poisoned")
            .clone()
    }

    /// Returns the number of remaining scripted turns.
    pub fn remaining_turns(&self) -> usize {
        self.turns
            .lock()
            .expect("fixture turns lock poisoned")
            .len()
    }

    fn serialized_request_bytes(request: &TurnRequest) -> Option<usize> {
        serde_json::to_vec(request).ok().map(|b| b.len())
    }
}

#[async_trait]
impl ModelClient for FixtureAdapter {
    fn context_fits(&self, request: &TurnRequest) -> bool {
        if validate_turn_request(request).is_err() {
            return false;
        }
        match self.max_request_bytes {
            Some(limit) => Self::serialized_request_bytes(request).is_some_and(|n| n <= limit),
            None => true,
        }
    }

    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        validate_turn_request(request)?;

        self.recorded
            .lock()
            .expect("fixture recorded lock poisoned")
            .push(request.clone());

        if let Some(effort) = request.reasoning_effort {
            let allowed = self
                .supported_efforts
                .as_ref()
                .is_none_or(|list| list.contains(&effort));
            if !allowed {
                return Err(AfcError::UnsupportedReasoningEffort {
                    effort,
                    adapter: self.adapter_name.clone(),
                    reason:
                        "fixture adapter is configured without support for this reasoning effort"
                            .to_string(),
                });
            }
        }

        if let Some(limit) = self.max_request_bytes {
            let actual = Self::serialized_request_bytes(request).unwrap_or(usize::MAX);
            if actual > limit {
                return Err(AfcError::BudgetExceeded {
                    actual_bytes: actual,
                    max_bytes: limit,
                    message: "fixture request exceeds configured byte budget".to_string(),
                });
            }
        }

        let turn = self
            .turns
            .lock()
            .expect("fixture turns lock poisoned")
            .pop_front()
            .ok_or_else(|| AfcError::Transport {
                retryable: false,
                message: "fixture adapter exhausted all scripted turns".to_string(),
            })?;

        let seq = self
            .recorded
            .lock()
            .expect("fixture recorded lock poisoned")
            .len();

        match turn {
            FixtureTurn::Response(response) => {
                let mut response = *response;
                if response.model.trim().is_empty() {
                    response.model = request.model.clone();
                }
                if response.request_id.is_none() {
                    response.request_id = Some(format!("fixture-req-{seq}"));
                }
                if response.charter_receipt.is_none() {
                    response.charter_receipt = self.default_charter_receipt.clone();
                }
                if response.provider.is_none() {
                    response.provider = Some(self.adapter_name.clone());
                }
                Ok(response)
            }
            FixtureTurn::ModelMismatch {
                returned_model,
                items,
            } => {
                if self.fail_closed_response_checks {
                    return Err(AfcError::ModelMismatch {
                        requested: request.model.clone(),
                        returned: returned_model,
                    });
                }
                Ok(TurnResponse {
                    model: returned_model,
                    items,
                    stop_reason: StopReason::Completed,
                    usage: Some(TokenUsage {
                        input_tokens: 64,
                        output_tokens: 16,
                        reasoning_tokens: None,
                        cached_input_tokens: None,
                        total_tokens: Some(80),
                    }),
                    request_id: Some(format!("fixture-req-{seq}")),
                    charter_receipt: self.default_charter_receipt.clone(),
                    provider: Some(self.adapter_name.clone()),
                })
            }
            FixtureTurn::Incomplete { stop_reason, items } => {
                if self.fail_closed_response_checks {
                    return Err(AfcError::IncompleteResponse {
                        stop_reason,
                        message: "fixture simulated incomplete turn".to_string(),
                    });
                }
                Ok(TurnResponse {
                    model: request.model.clone(),
                    items,
                    stop_reason,
                    usage: Some(TokenUsage {
                        input_tokens: 96,
                        output_tokens: 4096,
                        reasoning_tokens: None,
                        cached_input_tokens: None,
                        total_tokens: Some(4192),
                    }),
                    request_id: Some(format!("fixture-req-{seq}")),
                    charter_receipt: self.default_charter_receipt.clone(),
                    provider: Some(self.adapter_name.clone()),
                })
            }
            FixtureTurn::TransportError { retryable, message } => {
                Err(AfcError::Transport { retryable, message })
            }
        }
    }
}
