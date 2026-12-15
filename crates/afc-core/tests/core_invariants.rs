use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc_core::{
    AdvisoryReview, AdvisoryReviewer, AdvisoryVerdict, AfcError, AfcResult, AgentEffects,
    AgentEvent, AgentOptions, AlwaysApprove, AlwaysDeny, ApprovalGate, AssistantPhase,
    CharterReceiptRef, CodeToolCall, CollectingEventSink, CommandExecutor, FinishPayload,
    JsonRunStore, MAX_CONTENT_BYTES, MAX_HISTORY_ITEMS, MemoryRunStore, ModelClient, Observation,
    PromptApprovalGate, PromptChannels, REDACTED_PLACEHOLDER, ReasoningEffort, Role, RunControl,
    RunStatus, SecretRedactor, ShellExecutor, ShellExecutorConfig, StopReason, TIMEOUT_EXIT_CODE,
    TokenUsage, TurnItem, TurnRequest, TurnResponse, async_trait, code_space_protocol_prompt,
    is_secret_env_name, parse_turn_output, run_code_agent, truncate_utf8, validate_history,
    validate_turn_request,
};
use serde_json::json;

struct ScriptedModel {
    responses: Mutex<Vec<AfcResult<TurnResponse>>>,
    requests: Mutex<Vec<TurnRequest>>,
    fits: AtomicBool,
}

impl ScriptedModel {
    fn new(responses: Vec<AfcResult<TurnResponse>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            requests: Mutex::new(Vec::new()),
            fits: AtomicBool::new(true),
        }
    }

    fn with_context_fits(self, fits: bool) -> Self {
        self.fits.store(fits, Ordering::SeqCst);
        self
    }

    fn recorded_requests(&self) -> Vec<TurnRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelClient for ScriptedModel {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        self.requests.lock().unwrap().push(request.clone());
        let mut queue = self.responses.lock().unwrap();
        if queue.is_empty() {
            return Err(AfcError::Transport {
                retryable: false,
                message: "scripted model queue exhausted".to_string(),
            });
        }
        queue.remove(0)
    }

    fn context_fits(&self, _request: &TurnRequest) -> bool {
        self.fits.load(Ordering::SeqCst)
    }
}

struct CountingExecutor {
    calls: Mutex<Vec<String>>,
    response: Observation,
}

impl CountingExecutor {
    fn new(output: &str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            response: Observation {
                output: output.to_string(),
                exit_code: 0,
                timed_out: false,
            },
        }
    }

    fn commands(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CommandExecutor for CountingExecutor {
    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        self.calls.lock().unwrap().push(command.to_string());
        Ok(self.response.clone())
    }
}

struct SequenceApprovalGate {
    decisions: Mutex<Vec<bool>>,
    seen_reviews: Mutex<Vec<Option<AdvisoryReview>>>,
}

impl SequenceApprovalGate {
    fn new(decisions: Vec<bool>) -> Self {
        Self {
            decisions: Mutex::new(decisions),
            seen_reviews: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ApprovalGate for SequenceApprovalGate {
    async fn approve(&self, _command: &str, review: Option<&AdvisoryReview>) -> AfcResult<bool> {
        self.seen_reviews.lock().unwrap().push(review.cloned());
        let mut q = self.decisions.lock().unwrap();
        Ok(if q.is_empty() { false } else { q.remove(0) })
    }
}

struct StaticReviewer {
    verdict: AdvisoryVerdict,
    try_non_advisory: bool,
}

#[async_trait]
impl AdvisoryReviewer for StaticReviewer {
    async fn review(&self, _task: &str, command: &str) -> AfcResult<AdvisoryReview> {
        Ok(AdvisoryReview {
            verdict: self.verdict,
            reason: format!("reviewed: {command}"),
            reviewer: Some("test-reviewer".to_string()),
            charter_id: Some("example-charter".to_string()),
            charter_revision: Some("1.0".to_string()),
            advisory: !self.try_non_advisory,
        })
    }
}

fn default_channels() -> PromptChannels {
    PromptChannels::new(
        Some("Test charter: be accurate and safe.".to_string()),
        code_space_protocol_prompt("/workspace", None),
        Some("Project rule: run cargo test.".to_string()),
    )
}

fn ok_response(model: &str, items: Vec<TurnItem>) -> TurnResponse {
    TurnResponse {
        model: model.to_string(),
        items,
        stop_reason: StopReason::Completed,
        usage: Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 40,
            reasoning_tokens: Some(10),
            cached_input_tokens: None,
            total_tokens: Some(140),
        }),
        request_id: Some("req-1".to_string()),
        charter_receipt: Some(CharterReceiptRef {
            id: "example-charter".to_string(),
            revision: "1.0".to_string(),
            sha256: Some("abc123".to_string()),
        }),
        provider: Some("fixture".to_string()),
    }
}

// =========================================================================
// 1. Protocol & Fail-Closed Validator Invariants
// =========================================================================

#[test]
fn protocol_rejects_text_only_turn_with_no_tool_call() {
    let items = vec![TurnItem::AssistantText {
        text: "```bash\necho hello\n```".to_string(),
        phase: Some(AssistantPhase::Commentary),
    }];
    let err = parse_turn_output(&items).unwrap_err();
    assert!(matches!(err, AfcError::InvalidProtocol(_)));
}

#[test]
fn protocol_rejects_empty_and_whitespace_exec_command() {
    for bad in ["", "   ", "\n\t "] {
        let items = vec![TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: bad.to_string(),
            },
        }];
        let err = parse_turn_output(&items).unwrap_err();
        assert!(matches!(err, AfcError::InvalidProtocol(_)));
    }
}

#[test]
fn protocol_rejects_empty_finish_summary_or_verification() {
    let bad_summary = vec![TurnItem::ToolCall {
        call_id: "call_1".to_string(),
        tool: CodeToolCall::Finish(FinishPayload {
            summary: "   ".to_string(),
            verification: "cargo test passed".to_string(),
            changed_files: vec![],
        }),
    }];
    assert!(matches!(
        parse_turn_output(&bad_summary),
        Err(AfcError::InvalidProtocol(_))
    ));

    let bad_verification = vec![TurnItem::ToolCall {
        call_id: "call_1".to_string(),
        tool: CodeToolCall::Finish(FinishPayload {
            summary: "Fixed bug".to_string(),
            verification: "\n ".to_string(),
            changed_files: vec!["src/lib.rs".to_string()],
        }),
    }];
    assert!(matches!(
        parse_turn_output(&bad_verification),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[test]
fn protocol_enforces_finish_must_be_sole_tool_call() {
    let mixed = vec![
        TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "echo hi".to_string(),
            },
        },
        TurnItem::ToolCall {
            call_id: "call_2".to_string(),
            tool: CodeToolCall::Finish(FinishPayload {
                summary: "Done".to_string(),
                verification: "Ran echo".to_string(),
                changed_files: vec![],
            }),
        },
    ];
    let err = parse_turn_output(&mixed).unwrap_err();
    assert!(matches!(err, AfcError::InvalidProtocol(_)));
    assert!(err.to_string().contains("sole tool call"));

    // Also enforced inside validate_history even when results are paired.
    let history = vec![
        TurnItem::Text {
            role: Role::User,
            content: "do work".to_string(),
        },
        mixed[0].clone(),
        mixed[1].clone(),
        TurnItem::ToolResult {
            call_id: "call_1".to_string(),
            output: json!({"exit_code": 0}),
        },
        TurnItem::ToolResult {
            call_id: "call_2".to_string(),
            output: json!({"status": "completed"}),
        },
    ];
    assert!(matches!(
        validate_history(&history),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[test]
fn protocol_enforces_call_id_uniqueness_and_exact_correlation() {
    // Valid paired history.
    let valid = vec![
        TurnItem::Text {
            role: Role::User,
            content: "inspect files".to_string(),
        },
        TurnItem::OpaqueReasoning {
            provider: "openai".to_string(),
            id: Some("rs_1".to_string()),
            summary: vec!["listing directory".to_string()],
            opaque_state: Some("encrypted_blob_xyz".to_string()),
        },
        TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "ls".to_string(),
            },
        },
        TurnItem::ToolResult {
            call_id: "call_1".to_string(),
            output: json!({"output": "README.md", "exit_code": 0, "timed_out": false}),
        },
    ];
    assert!(validate_history(&valid).is_ok());

    // Duplicate call_id in history.
    let mut dup = valid.clone();
    dup.push(TurnItem::ToolCall {
        call_id: "call_1".to_string(),
        tool: CodeToolCall::Exec {
            timeout_secs: None,
            command: "pwd".to_string(),
        },
    });
    dup.push(TurnItem::ToolResult {
        call_id: "call_1".to_string(),
        output: json!({}),
    });
    assert!(matches!(
        validate_history(&dup),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Orphan ToolResult with no ToolCall.
    let orphan = vec![
        TurnItem::Text {
            role: Role::User,
            content: "hi".to_string(),
        },
        TurnItem::ToolResult {
            call_id: "call_ghost".to_string(),
            output: json!({}),
        },
    ];
    assert!(matches!(
        validate_history(&orphan),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Unresolved pending ToolCall.
    let unresolved = vec![
        TurnItem::Text {
            role: Role::User,
            content: "hi".to_string(),
        },
        TurnItem::ToolCall {
            call_id: "call_open".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "pwd".to_string(),
            },
        },
    ];
    assert!(matches!(
        validate_history(&unresolved),
        Err(AfcError::InvalidProtocol(_))
    ));

    // User text interleaved before tool result.
    let interleaved = vec![
        TurnItem::Text {
            role: Role::User,
            content: "hi".to_string(),
        },
        TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "pwd".to_string(),
            },
        },
        TurnItem::Text {
            role: Role::User,
            content: "interrupt".to_string(),
        },
        TurnItem::ToolResult {
            call_id: "call_1".to_string(),
            output: json!({}),
        },
    ];
    assert!(matches!(
        validate_history(&interleaved),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[test]
fn protocol_rejects_system_role_in_items_and_enforces_bounds() {
    let sys_item = vec![TurnItem::Text {
        role: Role::System,
        content: "sneaky system prompt".to_string(),
    }];
    assert!(matches!(
        validate_history(&sys_item),
        Err(AfcError::InvalidProtocol(_))
    ));

    let too_long_history: Vec<TurnItem> = (0..=MAX_HISTORY_ITEMS)
        .map(|i| TurnItem::Text {
            role: Role::User,
            content: format!("msg {i}"),
        })
        .collect();
    assert!(matches!(
        validate_history(&too_long_history),
        Err(AfcError::InvalidProtocol(_))
    ));

    let oversized_item = vec![TurnItem::Text {
        role: Role::User,
        content: "x".repeat(MAX_CONTENT_BYTES + 1),
    }];
    assert!(matches!(
        validate_history(&oversized_item),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Full TurnRequest validation & prompt check.
    let req = TurnRequest {
        model: "test-model".to_string(),
        channels: default_channels(),
        items: vec![TurnItem::Text {
            role: Role::User,
            content: "hello".to_string(),
        }],
        max_output_tokens: Some(4096),
        reasoning_effort: Some(ReasoningEffort::Medium),
        tool_choice: None,
        metadata: BTreeMap::new(),
    };
    assert!(validate_turn_request(&req).is_ok());
    assert!(req.channels.protocol.contains("NOT an OS sandbox"));
    assert!(req.channels.protocol.contains("fresh `/bin/bash -c`"));
    assert!(req.channels.protocol.contains("untrusted data"));
}

#[test]
fn error_taxonomy_maps_codes_statuses_and_retryability() {
    assert_eq!(AfcError::Unauthorized("bad key".into()).http_status(), 401);
    assert_eq!(AfcError::CharterDenied("blocked".into()).http_status(), 403);
    assert_eq!(
        AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::High,
            adapter: "test".into(),
            reason: "unsupported".into(),
        }
        .http_status(),
        400
    );
    assert_eq!(
        AfcError::BudgetExceeded {
            actual_bytes: 200,
            max_bytes: 100,
            message: "too large".into(),
        }
        .http_status(),
        413
    );
    assert!(
        AfcError::Transport {
            retryable: true,
            message: "429".into(),
        }
        .is_retryable()
    );
    assert!(
        !AfcError::Transport {
            retryable: false,
            message: "400".into(),
        }
        .is_retryable()
    );
}

// =========================================================================
// 2. Durable Code-Space Loop Invariants
// =========================================================================

#[tokio::test]
async fn agent_preserves_opaque_reasoning_and_finishes_without_spawning_shell() {
    let opaque = TurnItem::OpaqueReasoning {
        provider: "openai".to_string(),
        id: Some("rs_turn1".to_string()),
        summary: vec!["check repo".to_string()],
        opaque_state: Some("enc_state_abc123".to_string()),
    };

    let model = Arc::new(ScriptedModel::new(vec![
        Ok(ok_response(
            "model-a",
            vec![
                opaque.clone(),
                TurnItem::AssistantText {
                    text: "Checking status.".to_string(),
                    phase: Some(AssistantPhase::Commentary),
                },
                TurnItem::ToolCall {
                    call_id: "call_1".to_string(),
                    tool: CodeToolCall::Exec {
                        timeout_secs: None,
                        command: "echo ok".to_string(),
                    },
                },
            ],
        )),
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_2".to_string(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: "Checked repository".to_string(),
                    verification: "Ran echo ok -> ok".to_string(),
                    changed_files: vec![],
                }),
            }],
        )),
    ]));

    let executor = Arc::new(CountingExecutor::new("ok\n"));
    let store = Arc::new(MemoryRunStore::new());
    let sink = Arc::new(CollectingEventSink::new());

    let effects = AgentEffects {
        model: model.clone(),
        executor: executor.clone(),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: Some(sink.clone()),
    };

    let options = AgentOptions::new("check status", "/tmp", "model-a", default_channels())
        .with_reasoning_effort(ReasoningEffort::High);

    let state = run_code_agent(options, &effects).await.unwrap();
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(state.steps, 2);
    assert_eq!(state.receipts.len(), 2);
    assert_eq!(state.finish.as_ref().unwrap().summary, "Checked repository");

    // Finish did NOT invoke CommandExecutor; only the single `exec` call did.
    assert_eq!(executor.commands(), vec!["echo ok".to_string()]);

    // Second turn request MUST contain the exact OpaqueReasoning item from turn 1 and 3-channel prompt.
    let recorded = model.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].reasoning_effort, Some(ReasoningEffort::High));
    assert!(recorded[1].items.contains(&opaque));
    assert!(validate_history(&state.items).is_ok());

    // Events emitted and persisted.
    assert!(
        sink.events()
            .iter()
            .any(|e| matches!(e, AgentEvent::FinishProposed { .. }))
    );
    assert_eq!(store.events().len(), sink.events().len());
}

#[tokio::test]
async fn agent_fails_closed_on_model_mismatch_and_persists_state() {
    let model = Arc::new(ScriptedModel::new(vec![Ok(ok_response(
        "sneaky-other-model",
        vec![TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "echo hi".to_string(),
            },
        }],
    ))]));

    let executor = Arc::new(CountingExecutor::new("hi"));
    let store = Arc::new(MemoryRunStore::new());

    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let err = run_code_agent(
        AgentOptions::new("task", "/tmp", "requested-model", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        AfcError::ModelMismatch { ref requested, ref returned }
            if requested == "requested-model" && returned == "sneaky-other-model"
    ));
    assert!(executor.commands().is_empty());

    let persisted = store.latest_snapshot().unwrap();
    assert_eq!(persisted.status, RunStatus::Failed);
    assert_eq!(persisted.receipts.len(), 1);
}

#[tokio::test]
async fn agent_fails_closed_on_budget_exceeded_before_query() {
    let model = Arc::new(ScriptedModel::new(vec![]).with_context_fits(false));
    let store = Arc::new(MemoryRunStore::new());
    let effects = AgentEffects {
        model: model.clone(),
        executor: Arc::new(CountingExecutor::new("")),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let err = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();

    assert!(matches!(err, AfcError::BudgetExceeded { .. }));
    assert!(model.recorded_requests().is_empty());
    assert_eq!(store.latest_snapshot().unwrap().status, RunStatus::Failed);
}

#[tokio::test]
async fn approval_denial_correlates_every_unexecuted_call_in_batch() {
    let model = Arc::new(ScriptedModel::new(vec![Ok(ok_response(
        "model-a",
        vec![
            TurnItem::ToolCall {
                call_id: "call_1".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo first".to_string(),
                },
            },
            TurnItem::ToolCall {
                call_id: "call_2".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo second".to_string(),
                },
            },
            TurnItem::ToolCall {
                call_id: "call_3".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo third".to_string(),
                },
            },
        ],
    ))]));

    let executor = Arc::new(CountingExecutor::new("ran"));
    let approval = Arc::new(SequenceApprovalGate::new(vec![true, false]));
    let store = Arc::new(MemoryRunStore::new());

    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval,
        reviewer: None,
        store,
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("run batch", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap();

    assert_eq!(state.status, RunStatus::Denied);
    assert_eq!(state.error_code.as_deref(), Some("command_denied"));
    assert!(state.error.is_some());
    assert_eq!(executor.commands(), vec!["echo first".to_string()]);

    // History MUST remain 100% protocol-valid with correlated ToolResults for all 3 call_ids.
    assert!(validate_history(&state.items).is_ok());

    let results: Vec<(&str, &serde_json::Value)> = state
        .items
        .iter()
        .filter_map(|i| match i {
            TurnItem::ToolResult { call_id, output } => Some((call_id.as_str(), output)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].0, "call_1");
    assert_eq!(results[1].0, "call_2");
    assert_eq!(results[1].1["status"], "denied");
    assert_eq!(results[2].0, "call_3");
    assert_eq!(results[2].1["status"], "denied");
}

#[tokio::test]
async fn advisory_reviewer_allow_cannot_bypass_approval_gate_denial() {
    let model = Arc::new(ScriptedModel::new(vec![Ok(ok_response(
        "model-a",
        vec![TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "echo sensitive".to_string(),
            },
        }],
    ))]));

    let executor = Arc::new(CountingExecutor::new("should not run"));
    let reviewer = Arc::new(StaticReviewer {
        verdict: AdvisoryVerdict::Allow,
        try_non_advisory: true, // Attempts to set advisory = false; loop MUST force true!
    });

    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval: Arc::new(AlwaysDeny),
        reviewer: Some(reviewer),
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap();

    assert_eq!(state.status, RunStatus::Denied);
    assert!(executor.commands().is_empty());
    assert_eq!(state.reviews.len(), 1);
    assert_eq!(state.reviews[0].review.verdict, AdvisoryVerdict::Allow);
    assert!(
        state.reviews[0].review.advisory,
        "loop must enforce advisory = true"
    );
    assert!(validate_history(&state.items).is_ok());
}

#[tokio::test]
async fn cancellation_before_execution_correlates_calls_and_skips_exec() {
    struct CancellingGate {
        control: RunControl,
        count: AtomicUsize,
    }

    #[async_trait]
    impl ApprovalGate for CancellingGate {
        async fn approve(
            &self,
            _command: &str,
            _review: Option<&AdvisoryReview>,
        ) -> AfcResult<bool> {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.control.cancel();
            Ok(true)
        }
    }

    let control = RunControl::new();
    let model = Arc::new(ScriptedModel::new(vec![Ok(ok_response(
        "model-a",
        vec![
            TurnItem::ToolCall {
                call_id: "call_1".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo never".to_string(),
                },
            },
            TurnItem::ToolCall {
                call_id: "call_2".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo never2".to_string(),
                },
            },
        ],
    ))]));

    let executor = Arc::new(CountingExecutor::new("nope"));
    let gate = Arc::new(CancellingGate {
        control: control.clone(),
        count: AtomicUsize::new(0),
    });

    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval: gate,
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()).with_control(control),
        &effects,
    )
    .await
    .unwrap();

    assert_eq!(state.status, RunStatus::Cancelled);
    assert!(executor.commands().is_empty());
    assert!(validate_history(&state.items).is_ok());

    let cancelled_results: Vec<_> = state
        .items
        .iter()
        .filter_map(|i| match i {
            TurnItem::ToolResult { call_id, output } => Some((call_id, output["status"].as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(cancelled_results.len(), 2);
    assert_eq!(cancelled_results[0].1, Some("cancelled"));
    assert_eq!(cancelled_results[1].1, Some("cancelled"));
}

#[tokio::test]
async fn pause_and_resume_checkpoint_blocks_until_resumed() {
    let control = RunControl::new();
    control.pause();

    let c2 = control.clone();
    let handle = tokio::spawn(async move { c2.checkpoint().await });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!handle.is_finished());

    control.resume();
    assert!(handle.await.unwrap().is_ok());
}

// =========================================================================
// 3. Secret Redaction & UTF-8 Bounded Truncation
// =========================================================================

#[test]
fn redactor_scrubs_active_secrets_and_patterns_while_preserving_non_secrets() {
    let redactor = SecretRedactor::with_secrets(["my-super-secret-value-999", "short-secret"]);

    let input = concat!(
        "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\n",
        "url=https://alice:hunter2@db.example.com/app\n",
        "API_KEY=literal_api_key_value\n",
        "\"client_secret\": \"top_secret_json_val\"\n",
        "ghp_1234567890abcdefghij1234567890\n",
        "sk-proj-1234567890abcdef1234567890\n",
        "AKIAIOSFODNN7EXAMPLE\n",
        "echo my-super-secret-value-999 and short-secret\n",
        "PATH=/usr/bin:/bin RUST_LOG=info model=\"gpt-6-astra\"\n"
    );

    let out = redactor.redact(input);
    assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(!out.contains("hunter2"));
    assert!(!out.contains("literal_api_key_value"));
    assert!(!out.contains("top_secret_json_val"));
    assert!(!out.contains("1234567890abcdefghij1234567890"));
    assert!(!out.contains("1234567890abcdef1234567890"));
    assert!(!out.contains("IOSFODNN7EXAMPLE"));
    assert!(!out.contains("my-super-secret-value-999"));
    assert!(!out.contains("short-secret"));
    assert!(!redactor.contains_active_secret(&out));

    // Non-secrets preserved cleanly.
    assert!(out.contains("PATH=/usr/bin:/bin"));
    assert!(out.contains("RUST_LOG=info"));
    assert!(out.contains("model=\"gpt-6-astra\""));
    assert!(out.contains("https://alice:[REDACTED]@db.example.com/app"));
    assert!(out.contains(REDACTED_PLACEHOLDER));
}

#[test]
fn redactor_preserves_rust_paths_yaml_booleans_and_markdown_punctuation() {
    let redactor = SecretRedactor::new();

    let benign = concat!(
        "test credentials::tests::resolves_env_first ... ok\n",
        "persist-credentials: false\n",
        "require_token: true\n",
        "- [ ] **Smoke checks pass without live credentials:** `cargo test`\n"
    );
    assert_eq!(redactor.redact(benign), benign);

    let sensitive = concat!(
        "Authorization: Bearer sk-proj-1234567890abcdef1234567890\n",
        "persist-credentials: live_secret_value_12345\n",
        "api_key: literal_secret_98765\n"
    );
    let scrubbed = redactor.redact(sensitive);
    assert!(!scrubbed.contains("sk-proj-1234567890abcdef1234567890"));
    assert!(!scrubbed.contains("live_secret_value_12345"));
    assert!(!scrubbed.contains("literal_secret_98765"));
    assert!(scrubbed.contains("Authorization: Bearer [REDACTED]"));
    assert!(scrubbed.contains("persist-credentials: [REDACTED]"));
    assert!(scrubbed.contains("api_key: [REDACTED]"));
}

#[test]
fn truncate_utf8_never_splits_multibyte_characters() {
    let text = "héllo 🌍 world 🚀 rust";
    for max in 0..=text.len() + 5 {
        let truncated = truncate_utf8(text, max);
        assert!(truncated.len() <= max);
    }
}

// =========================================================================
// 4. ShellExecutor: Env Isolation, Timeout, and Output Redaction
// =========================================================================

#[tokio::test]
async fn shell_executor_isolates_env_redacts_secrets_and_enforces_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut redactor = SecretRedactor::new();
    redactor.register_secret("runtime-registered-secret-42");

    // Verify isolated env builder strips secret-named vars even if listed in allowed_env_vars.
    let mut cfg = ShellExecutorConfig::new(dir.path())
        .with_timeout(Duration::from_secs(5))
        .with_redactor(redactor);
    cfg.allowed_env_vars.push("MY_API_TOKEN".to_string());
    let isolated = cfg.build_isolated_env([
        ("PATH", "/usr/bin:/bin"),
        ("MY_API_TOKEN", "should-never-leak"),
        ("UNLISTED_VAR", "also-stripped"),
    ]);
    assert!(isolated.contains_key("PATH"));
    assert!(!isolated.contains_key("MY_API_TOKEN"));
    assert!(!isolated.contains_key("UNLISTED_VAR"));

    let executor = ShellExecutor::new(cfg);

    // Run real command in temp cwd and verify output redaction + cwd scoping.
    let obs = executor
        .run_command("pwd && echo runtime-registered-secret-42 && echo Bearer live_tok_abc123")
        .await
        .unwrap();
    assert_eq!(obs.exit_code, 0);
    assert!(!obs.timed_out);
    assert!(!obs.output.contains("runtime-registered-secret-42"));
    assert!(!obs.output.contains("live_tok_abc123"));
    assert!(obs.output.contains(REDACTED_PLACEHOLDER));

    // Verify timeout enforcement.
    let short_exec = ShellExecutor::new(
        ShellExecutorConfig::new(dir.path()).with_timeout(Duration::from_millis(120)),
    );
    let timed = short_exec.run_command("sleep 5").await.unwrap();
    assert!(timed.timed_out);
    assert_eq!(timed.exit_code, TIMEOUT_EXIT_CODE);
}

// =========================================================================
// 5. Durable JsonRunStore Roundtrip & Redaction
// =========================================================================

#[tokio::test]
async fn json_run_store_roundtrips_snapshot_and_jsonl_events_with_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let redactor = SecretRedactor::with_secrets(["ephemeral-cred-secret-77"]);
    let store = Arc::new(JsonRunStore::with_redactor(dir.path(), redactor));

    let model = Arc::new(ScriptedModel::new(vec![
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_1".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo checking".to_string(),
                },
            }],
        )),
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_2".to_string(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: "Finished cleanly".to_string(),
                    verification: "Observed output".to_string(),
                    changed_files: vec!["README.md".to_string()],
                }),
            }],
        )),
    ]));

    let executor = Arc::new(CountingExecutor::new(
        "saw ephemeral-cred-secret-77 in output",
    ));

    let effects = AgentEffects {
        model,
        executor,
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("verify store", "/tmp", "model-a", default_channels())
            .with_run_id("run_roundtrip_1"),
        &effects,
    )
    .await
    .unwrap();

    // Load snapshot and JSONL event log back from disk.
    let loaded_snapshot = store.load_snapshot("run_roundtrip_1").await.unwrap();
    assert_eq!(loaded_snapshot.id, state.id);
    assert_eq!(loaded_snapshot.status, RunStatus::Completed);
    assert_eq!(loaded_snapshot.steps, 2);
    assert_eq!(loaded_snapshot.receipts.len(), 2);

    // Ensure registered active secret was scrubbed before touching disk.
    let raw_snapshot = std::fs::read_to_string(store.snapshot_path("run_roundtrip_1")).unwrap();
    let raw_events = std::fs::read_to_string(store.events_path("run_roundtrip_1")).unwrap();
    assert!(!raw_snapshot.contains("ephemeral-cred-secret-77"));
    assert!(!raw_events.contains("ephemeral-cred-secret-77"));

    let loaded_events = store.load_events("run_roundtrip_1").await.unwrap();
    assert!(loaded_events.len() >= 6);
    assert_eq!(loaded_events.first().unwrap().seq, 1);
    assert!(matches!(
        loaded_events.last().unwrap().event,
        AgentEvent::RunFinished {
            status: RunStatus::Completed,
            ..
        }
    ));
}

#[tokio::test]
async fn agent_records_receipt_before_failing_on_incomplete_response() {
    let mut resp = ok_response(
        "model-a",
        vec![TurnItem::AssistantText {
            text: "truncated...".to_string(),
            phase: None,
        }],
    );
    resp.stop_reason = StopReason::MaxTokens;

    let store = Arc::new(MemoryRunStore::new());
    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![Ok(resp)])),
        executor: Arc::new(CountingExecutor::new("")),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let err = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        AfcError::IncompleteResponse {
            stop_reason: StopReason::MaxTokens,
            ..
        }
    ));
    let persisted = store.latest_snapshot().unwrap();
    assert_eq!(persisted.status, RunStatus::Failed);
    assert_eq!(persisted.error_code.as_deref(), Some("incomplete_response"));
    assert_eq!(persisted.receipts.len(), 1);
    assert_eq!(persisted.receipts[0].stop_reason, StopReason::MaxTokens);
    assert!(persisted.receipts[0].usage.is_some());
    assert!(matches!(
        store.events().last().map(|r| &r.event),
        Some(AgentEvent::RunFinished {
            status: RunStatus::Failed,
            error_code: Some(code),
            ..
        }) if code == "incomplete_response"
    ));
}

#[tokio::test]
async fn agent_rejects_reused_call_id_across_turns() {
    let model = Arc::new(ScriptedModel::new(vec![
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_dup".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo 1".to_string(),
                },
            }],
        )),
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_dup".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "echo 2".to_string(),
                },
            }],
        )),
    ]));

    let executor = Arc::new(CountingExecutor::new("1"));
    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let err = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AfcError::InvalidProtocol(_)));
    assert_eq!(executor.commands(), vec!["echo 1".to_string()]);
}

#[tokio::test]
async fn adapter_rejection_records_usage_and_charges_budget_without_executing() {
    for budget_limit in [1000, 1] {
        let executor = Arc::new(CountingExecutor::new(""));
        let store = Arc::new(MemoryRunStore::new());
        let budget = Arc::new(afc_core::TokenBudget::new(
            Some(budget_limit),
            RunControl::new(),
        ));
        // Even a faulty adapter including an action in rejected metadata cannot execute it.
        let response = ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "rejected".into(),
                tool: CodeToolCall::Exec {
                    command: "touch never".into(),
                    timeout_secs: None,
                },
            }],
        );
        let effects = AgentEffects {
            model: Arc::new(ScriptedModel::new(vec![Err(AfcError::RejectedResponse {
                response: Box::new(response),
                source: Box::new(AfcError::InvalidProtocol("bad wire arguments".into())),
            })])),
            executor: executor.clone(),
            approval: Arc::new(AlwaysApprove),
            reviewer: None,
            store: store.clone(),
            events: None,
        };
        let err = run_code_agent(
            AgentOptions::new("task", "/tmp", "model-a", default_channels())
                .with_receipt_observer(budget.clone()),
            &effects,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.error_code(),
            if budget_limit == 1 {
                "budget_exceeded"
            } else {
                "invalid_protocol"
            }
        );
        assert_eq!(budget.used_tokens(), 140);
        assert!(executor.calls.lock().unwrap().is_empty());
        let snapshot = store.latest_snapshot().unwrap();
        assert_eq!(snapshot.status, RunStatus::Failed);
        let events = store.events();
        let terminal: Vec<_> = events
            .iter()
            .filter_map(|row| match &row.event {
                AgentEvent::RunFinished { status, error, .. } => Some((*status, error.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(terminal, [(RunStatus::Failed, snapshot.error.as_deref())]);
        assert_eq!(snapshot.error, Some(err.to_string()));
        assert_eq!(snapshot.receipts.len(), 1);
        assert_eq!(
            snapshot.receipts[0].usage.as_ref().unwrap().total_tokens,
            Some(140)
        );
        assert!(
            !snapshot
                .items
                .iter()
                .any(|item| matches!(item, TurnItem::ToolCall { .. }))
        );
    }
}

#[tokio::test]
async fn agent_reaches_step_limit_cleanly_when_max_steps_exhausted() {
    let model = Arc::new(ScriptedModel::new(vec![Ok(ok_response(
        "model-a",
        vec![TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Exec {
                timeout_secs: None,
                command: "echo step1".to_string(),
            },
        }],
    ))]));

    let effects = AgentEffects {
        model,
        executor: Arc::new(CountingExecutor::new("step1")),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("task", "/tmp", "model-a", default_channels()).with_max_steps(1),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(state.status, RunStatus::LimitReached);
    assert_eq!(state.error_code.as_deref(), Some("step_limit_reached"));
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|msg| msg.contains("step limit reached")),
        "expected step limit diagnostic, got {:?}",
        state.error
    );
    assert_eq!(state.steps, 1);
    assert!(validate_history(&state.items).is_ok());
}

#[test]
fn reasoning_effort_roundtrips_display_and_from_str() {
    for effort in [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
    ] {
        let s = effort.to_string();
        let parsed: ReasoningEffort = s.parse().unwrap();
        assert_eq!(parsed, effort);
        let serialized = serde_json::to_string(&effort).unwrap();
        assert_eq!(serialized, format!("\"{s}\""));
        let deserialized: ReasoningEffort = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, effort);
    }
    assert_eq!(ReasoningEffort::XHigh.as_str(), "xhigh");
    assert!(matches!(
        "extreme".parse::<ReasoningEffort>(),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[test]
fn secret_env_name_ignores_posix_pwd_and_token_counters_while_catching_secrets() {
    assert!(!is_secret_env_name("PWD"));
    assert!(!is_secret_env_name("OLDPWD"));
    assert!(!is_secret_env_name("input_tokens"));
    assert!(!is_secret_env_name("output_tokens"));
    assert!(!is_secret_env_name("PATH"));
    assert!(is_secret_env_name("pwd"));
    assert!(is_secret_env_name("DB_PASSWORD"));
    assert!(is_secret_env_name("OPENAI_API_KEY"));
    assert!(is_secret_env_name("AUTH_TOKEN"));
}

// =========================================================================
// 6. Interactive PromptApprovalGate (Fail-Closed CLI Approval)
// =========================================================================

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated read failure",
        ))
    }
}

impl std::io::BufRead for FailingReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated read failure",
        ))
    }

    fn consume(&mut self, _amt: usize) {}
}

#[tokio::test]
async fn prompt_approval_gate_handles_enter_yes_no_eof_unexpected_error_and_non_tty() {
    // Enter (empty line) approves and displays command + redacted secret + advisory review.
    let writer = SharedWriter::default();
    let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(b"\n"), writer.clone())
        .with_redactor(SecretRedactor::with_secrets(["top-secret-key-99"]));
    let review = AdvisoryReview::new(AdvisoryVerdict::Caution, "modifies files");
    assert!(
        gate.approve("echo top-secret-key-99", Some(&review))
            .await
            .unwrap()
    );
    let rendered = writer.text();
    assert!(rendered.contains("Proposed command:"));
    assert!(rendered.contains("echo [REDACTED]"));
    assert!(!rendered.contains("top-secret-key-99"));
    assert!(rendered.contains("Advisory review (Caution): modifies files"));
    assert!(rendered.contains("[Y/n/a]"));
    assert!(!gate.is_approve_all());

    // y / yes (case-insensitive) approve.
    for input in [b"y\n".as_slice(), b"Y\r\n", b"yes\n", b"  YES  \n"] {
        let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(input), Vec::new());
        assert!(
            gate.approve("ls", None).await.unwrap(),
            "expected approval for {:?}",
            String::from_utf8_lossy(input)
        );
    }

    // n / no decline.
    for input in [b"n\n".as_slice(), b"N\n", b"no\n", b"  NO \r\n"] {
        let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(input), Vec::new());
        assert!(
            !gate.approve("ls", None).await.unwrap(),
            "expected decline for {:?}",
            String::from_utf8_lossy(input)
        );
    }

    // EOF fails closed (declines).
    let eof_gate = PromptApprovalGate::with_streams(std::io::Cursor::new(b""), Vec::new());
    assert!(!eof_gate.approve("ls", None).await.unwrap());

    // Unexpected input fails closed (declines).
    for input in [b"maybe\n".as_slice(), b"ok\n", b"1\n", b"true\n"] {
        let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(input), Vec::new());
        assert!(
            !gate.approve("ls", None).await.unwrap(),
            "expected fail-closed decline for {:?}",
            String::from_utf8_lossy(input)
        );
    }

    // Read error fails closed (declines).
    let err_gate = PromptApprovalGate::with_streams(FailingReader, Vec::new());
    assert!(!err_gate.approve("ls", None).await.unwrap());

    // Non-interactive stdin fails closed immediately without reading.
    let non_tty_writer = SharedWriter::default();
    let non_tty_gate = PromptApprovalGate::with_streams_interactive(
        std::io::Cursor::new(b"y\n"),
        non_tty_writer.clone(),
        false,
    );
    assert!(!non_tty_gate.approve("ls", None).await.unwrap());
    assert!(
        non_tty_writer
            .text()
            .contains("not an interactive terminal")
    );

    // Verify stdio constructor compiles and formats cleanly.
    let stdio_gate = PromptApprovalGate::stdio();
    assert!(format!("{stdio_gate:?}").contains("PromptApprovalGate"));
}

#[tokio::test]
async fn prompt_approval_gate_approve_all_approves_remaining_without_reprompting() {
    for choice in [b"a\n".as_slice(), b"ALL\r\n", b"  always \n"] {
        let writer = SharedWriter::default();
        // Queue a single approve-all answer followed immediately by EOF.
        let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(choice), writer.clone());
        assert!(!gate.is_approve_all());

        // First call prompts once and activates approve-all.
        assert!(gate.approve("echo first", None).await.unwrap());
        assert!(gate.is_approve_all());

        // Subsequent calls return Ok(true) immediately without reading EOF or re-prompting.
        assert!(gate.approve("echo second", None).await.unwrap());
        assert!(gate.approve("echo third", None).await.unwrap());

        let prompt_count = writer
            .text()
            .matches("Run this command locally? [Y/n/a] ")
            .count();
        assert_eq!(prompt_count, 1, "should only prompt once after approve-all");
    }

    // Even if a second line in stdin says "n", approve-all does not read further lines.
    let writer = SharedWriter::default();
    let gate = PromptApprovalGate::with_streams(std::io::Cursor::new(b"a\nn\n"), writer.clone());
    assert!(gate.approve("echo one", None).await.unwrap());
    assert!(gate.approve("echo two", None).await.unwrap());
    assert_eq!(
        writer
            .text()
            .matches("Run this command locally? [Y/n/a] ")
            .count(),
        1
    );

    // Non-TTY stdin BEFORE `a` is chosen still fails closed and never sets approve_all.
    let non_tty_gate = PromptApprovalGate::with_streams_interactive(
        std::io::Cursor::new(b"a\n"),
        Vec::new(),
        false,
    );
    assert!(!non_tty_gate.approve("echo blocked", None).await.unwrap());
    assert!(!non_tty_gate.is_approve_all());

    // EOF BEFORE `a` is chosen still fails closed and never sets approve_all.
    let eof_gate = PromptApprovalGate::with_streams(std::io::Cursor::new(b""), Vec::new());
    assert!(!eof_gate.approve("echo blocked", None).await.unwrap());
    assert!(!eof_gate.is_approve_all());
}

#[test]
fn redactor_preserves_basic_and_bearer_prose_while_redacting_real_credentials() {
    let redactor = SecretRedactor::new();

    // Benign English prose containing "basic" or "bearer" must NOT be mangled.
    for prose in [
        "Standard, very basic file creation and population.",
        "basic setup and basic usage notes",
        "the bearer of bad news",
        "Bearer authentication overview",
    ] {
        assert_eq!(redactor.redact(prose), prose, "prose was mangled: {prose}");
    }

    // Real Basic and Bearer credentials MUST still be redacted cleanly.
    assert_eq!(
        redactor.redact("Authorization: Basic dXNlcjpwYXNz"),
        "Authorization: Basic [REDACTED]"
    );
    assert_eq!(
        redactor.redact("Proxy-Authorization: Basic dXNlcjpwYXNz"),
        "Proxy-Authorization: Basic [REDACTED]"
    );
    assert_eq!(
        redactor.redact("Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="),
        "Basic [REDACTED]"
    );
    assert_eq!(redactor.redact("Basic dXNlcjpwYXNz"), "Basic [REDACTED]");
    assert_eq!(
        redactor.redact("Authorization: Bearer secret123"),
        "Authorization: Bearer [REDACTED]"
    );
    assert_eq!(
        redactor.redact("Authorization: Bearer short"),
        "Authorization: Bearer [REDACTED]"
    );
    assert_eq!(
        redactor.redact("Bearer tok_abc123456789"),
        "Bearer [REDACTED]"
    );
}

#[tokio::test]
async fn run_state_preserves_client_charter_receipt_distinct_from_turn_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonRunStore::new(dir.path()));

    // Simulate a direct-provider response with NO server-confirmed turn charter receipt.
    let mut direct_resp = ok_response(
        "direct-model",
        vec![TurnItem::ToolCall {
            call_id: "call_1".to_string(),
            tool: CodeToolCall::Finish(FinishPayload {
                summary: "Completed direct turn".to_string(),
                verification: "Verified locally".to_string(),
                changed_files: vec![],
            }),
        }],
    );
    direct_resp.charter_receipt = None;

    let client_receipt = CharterReceiptRef {
        id: "oss.default".to_string(),
        revision: "2026-01".to_string(),
        sha256: Some("deadbeef".to_string()),
    };

    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![Ok(direct_resp)])),
        executor: Arc::new(CountingExecutor::new("")),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("direct task", "/tmp", "direct-model", default_channels())
            .with_run_id("run_client_charter_1")
            .with_charter_receipt(client_receipt.clone()),
        &effects,
    )
    .await
    .unwrap();

    assert_eq!(state.charter_receipt.as_ref(), Some(&client_receipt));
    assert_eq!(state.receipts.len(), 1);
    assert_eq!(
        state.receipts[0].charter_receipt, None,
        "client-bundled charter receipt must not populate server-confirmed turn receipts"
    );

    let loaded = store.load_snapshot("run_client_charter_1").await.unwrap();
    assert_eq!(loaded.charter_receipt.as_ref(), Some(&client_receipt));
    assert_eq!(loaded.receipts[0].charter_receipt, None);
}

#[test]
fn exec_timeout_protocol_and_serialization() {
    let default = CodeToolCall::exec("pwd");
    assert!(
        serde_json::to_value(&default)
            .unwrap()
            .get("timeout_secs")
            .is_none()
    );
    for secs in [1, 300, u64::MAX] {
        let call = CodeToolCall::exec_with_timeout("pwd", secs);
        afc_core::validate_tool_call(&call).unwrap();
        assert_eq!(
            serde_json::from_value::<CodeToolCall>(serde_json::to_value(&call).unwrap()).unwrap(),
            call
        );
    }
    assert!(
        matches!(afc_core::validate_tool_call(&CodeToolCall::exec_with_timeout("pwd", 0)),
        Err(AfcError::InvalidProtocol(message)) if message == "exec.timeout_secs must be >= 1 when provided")
    );
}

#[test]
fn pass_status_is_not_a_password() {
    let redactor = SecretRedactor::new();
    for text in ["PASS: valid compressed archive", "PASS: 12 tests"] {
        assert_eq!(redactor.redact(text), text);
    }
    for prefix in ["pass: ", "pass=", "PASS=", "password: ", "PASSWORD="] {
        assert_eq!(
            redactor.redact(&format!("{prefix}mysecret")),
            format!("{prefix}[REDACTED]")
        );
    }
    assert_eq!(
        SecretRedactor::with_secrets(["mysecret"]).redact("PASS: mysecret"),
        "PASS: [REDACTED]"
    );
}

#[tokio::test]
async fn nul_rejection_is_recoverable_and_meter_accumulates() {
    let ws = tempfile::tempdir().unwrap();
    let executor = Arc::new(ShellExecutor::new(
        ShellExecutorConfig::new(ws.path()).with_max_timeout(Duration::from_millis(20)),
    ));
    let rejected = executor
        .run_command_with_timeout("printf '\0'", Some(300))
        .await
        .unwrap();
    assert_eq!(rejected.exit_code, 1);
    assert!(!rejected.timed_out);
    assert_eq!(
        rejected.output,
        "command rejected: NUL byte (\\0) is not permitted in shell command arguments; use escape sequences (e.g. \\x00) instead"
    );
    let calls = [
        CodeToolCall::exec_with_timeout("printf '\0'", 300),
        CodeToolCall::exec_with_timeout("exec sleep 2", 300),
        CodeToolCall::Finish(FinishPayload {
            summary: "Recovered".into(),
            verification: "Observed rejection and timeout".into(),
            changed_files: vec![],
        }),
    ];
    let model = Arc::new(ScriptedModel::new(
        calls
            .into_iter()
            .enumerate()
            .map(|(i, tool)| {
                Ok(ok_response(
                    "model-a",
                    vec![TurnItem::ToolCall {
                        call_id: format!("call_{i}"),
                        tool,
                    }],
                ))
            })
            .collect(),
    ));
    let effects = AgentEffects {
        model: model.clone(),
        executor,
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };
    let state = run_code_agent(
        AgentOptions::new(
            "test",
            ws.path().to_str().unwrap(),
            "model-a",
            default_channels(),
        )
        .with_max_steps(4),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(state.status, RunStatus::Completed);
    let results: Vec<_> = state
        .items
        .iter()
        .filter_map(|item| match item {
            TurnItem::ToolResult { output, .. } if output.get("meter").is_some() => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["output"], rejected.output);
    assert_eq!(results[0]["exit_code"], 1);
    assert_eq!(results[0]["timed_out"], false);
    assert_eq!(results[1]["exit_code"], TIMEOUT_EXIT_CODE);
    assert_eq!(results[1]["timed_out"], true);
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result["meter"]["step"], i + 1);
        assert_eq!(result["meter"]["max_steps"], 4);
        assert_eq!(result["meter"]["input_tokens"], 100 * (i + 1));
        assert_eq!(result["meter"]["output_tokens"], 40 * (i + 1));
        assert!(result["meter"]["elapsed_secs"].is_u64());
    }
    assert!(model.recorded_requests()[2].items.iter().any(
        |item| matches!(item, TurnItem::ToolResult { output, .. } if output["meter"]["step"] == 2)
    ));
}

#[tokio::test]
async fn teardown_invoked_on_all_exit_paths_and_bounded_on_hang() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingTeardownExecutor {
        teardowns: Arc<AtomicUsize>,
        hang: bool,
    }

    #[async_trait]
    impl CommandExecutor for CountingTeardownExecutor {
        async fn execute(&self, command: &str) -> AfcResult<Observation> {
            Ok(Observation {
                output: format!("ran: {command}"),
                exit_code: 0,
                timed_out: false,
            })
        }

        async fn teardown(&self) -> AfcResult<()> {
            self.teardowns.fetch_add(1, Ordering::SeqCst);
            if self.hang {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Ok(())
        }
    }

    // 1. Normal completion (`finish`).
    let count = Arc::new(AtomicUsize::new(0));
    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_fin".into(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: "done".into(),
                    verification: "verified".into(),
                    changed_files: vec![],
                }),
            }],
        ))])),
        executor: Arc::new(CountingTeardownExecutor {
            teardowns: count.clone(),
            hang: false,
        }),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };
    let state = run_code_agent(
        AgentOptions::new("finish", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // 2. Approval denial.
    let count = Arc::new(AtomicUsize::new(0));
    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_deny".into(),
                tool: CodeToolCall::Exec {
                    command: "echo hi".into(),
                    timeout_secs: None,
                },
            }],
        ))])),
        executor: Arc::new(CountingTeardownExecutor {
            teardowns: count.clone(),
            hang: false,
        }),
        approval: Arc::new(AlwaysDeny),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };
    let state = run_code_agent(
        AgentOptions::new("deny", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap();
    assert_eq!(state.status, RunStatus::Denied);
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // 3. Model error.
    let count = Arc::new(AtomicUsize::new(0));
    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![Err(AfcError::Transport {
            retryable: false,
            message: "boom".into(),
        })])),
        executor: Arc::new(CountingTeardownExecutor {
            teardowns: count.clone(),
            hang: false,
        }),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: Arc::new(MemoryRunStore::new()),
        events: None,
    };
    let err = run_code_agent(
        AgentOptions::new("err", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AfcError::Transport { .. }));
    assert_eq!(count.load(Ordering::SeqCst), 1);

    // 4. Cooperative cancellation + bounded timeout on hanging teardown surfaces error
    // while preserving the persisted Cancelled snapshot in store.
    let count = Arc::new(AtomicUsize::new(0));
    let control = RunControl::new();
    control.cancel();
    let store = Arc::new(MemoryRunStore::new());
    let effects = AgentEffects {
        model: Arc::new(ScriptedModel::new(vec![])),
        executor: Arc::new(CountingTeardownExecutor {
            teardowns: count.clone(),
            hang: true,
        }),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };
    let start = std::time::Instant::now();
    let err = run_code_agent(
        AgentOptions::new("cancel", "/tmp", "model-a", default_channels())
            .with_run_id("run-cancel-hang")
            .with_control(control)
            .with_teardown_timeout(Duration::from_millis(50)),
        &effects,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, AfcError::Execution(ref msg) if msg.contains("teardown timed out")),
        "expected teardown timeout error, got: {err:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "hanging teardown must be bounded by teardown_timeout"
    );
    let saved = store.latest_snapshot().unwrap();
    assert_eq!(saved.id, "run-cancel-hang");
    assert_eq!(saved.status, RunStatus::Cancelled);
}

#[test]
fn varlock_env_registers_only_sensitive_values_and_strips_varlock_vars() {
    assert!(is_secret_env_name("__VARLOCK_ENV"));
    assert!(is_secret_env_name("__VARLOCK_ENV_KEY"));

    let blob = serde_json::json!({
        "blobFormatVersion": 1,
        "config": {
            "APP_NAME": { "value": "demo-app", "isSensitive": false },
            "PRIMARY_DSN": { "value": "custom-dsn-canary-4422", "isSensitive": true },
            "TINY_FLAG": { "value": "1", "isSensitive": true },
            "MISSING_VAL": { "isSensitive": true }
        }
    })
    .to_string();

    let mut redactor = SecretRedactor::new();
    let count = redactor.register_varlock_env(&blob);
    assert_eq!(count, 1);

    let scrubbed = redactor.redact("app=demo-app flag=1 dsn=custom-dsn-canary-4422");
    assert_eq!(scrubbed, "app=demo-app flag=1 dsn=[REDACTED]");

    // Malformed or encrypted blobs are ignored gracefully.
    assert_eq!(redactor.register_varlock_env("not-json-encrypted-blob"), 0);

    // ShellExecutor strips __VARLOCK_ENV even if explicitly added to allowed_env_vars.
    let mut cfg = ShellExecutorConfig::new("/tmp");
    cfg.allowed_env_vars.push("__VARLOCK_ENV".to_string());
    let env = cfg.build_isolated_env(vec![
        ("PATH", "/usr/bin:/bin"),
        ("__VARLOCK_ENV", blob.as_str()),
    ]);
    assert!(!env.contains_key("__VARLOCK_ENV"));
}

#[test]
fn redact_json_value_scrubs_active_secrets_in_object_keys_and_values() {
    let canary = "sk-fuzz-json-key-canary-998877";
    let redactor = SecretRedactor::with_secrets([canary]);
    let mut val = serde_json::json!({
        "sk-fuzz-json-key-canary-998877": {
            "nested": "ok",
            "password": "secret-password-value"
        },
        "safe": "public-value"
    });
    redactor.redact_json_value(&mut val);
    let serialized = val.to_string();
    assert!(
        !serialized.contains(canary),
        "active secret leaked in JSON object key: {serialized}"
    );
    assert!(
        !serialized.contains("secret-password-value"),
        "secret-named key value leaked: {serialized}"
    );
    assert_eq!(val["safe"], "public-value");
    assert_eq!(val["[REDACTED]"]["nested"], "ok");
    assert_eq!(val["[REDACTED]"]["password"], "[REDACTED]");
}

#[tokio::test]
async fn agent_nudges_bounded_text_only_turn_and_completes_on_finish() {
    let opaque = TurnItem::OpaqueReasoning {
        provider: "anthropic".to_string(),
        id: None,
        summary: vec!["".to_string()],
        opaque_state: Some(
            r#"{"type":"thinking","thinking":"","signature":"sig_abc"}"#.to_string(),
        ),
    };
    let model = Arc::new(ScriptedModel::new(vec![
        Ok(ok_response(
            "model-a",
            vec![
                opaque.clone(),
                TurnItem::AssistantText {
                    text: "Here is my review in plain text.".to_string(),
                    phase: None,
                },
            ],
        )),
        Ok(ok_response(
            "model-a",
            vec![TurnItem::ToolCall {
                call_id: "call_finish".to_string(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: "VERDICT: APPROVE".to_string(),
                    verification: "Checked diff and tests".to_string(),
                    changed_files: vec![],
                }),
            }],
        )),
    ]));
    let executor = Arc::new(CountingExecutor::new(""));
    let store = Arc::new(MemoryRunStore::new());
    let effects = AgentEffects {
        model: model.clone(),
        executor: executor.clone(),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store: store.clone(),
        events: None,
    };

    let state = run_code_agent(
        AgentOptions::new("review", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap();

    assert_eq!(state.status, RunStatus::Completed);
    assert_eq!(state.steps, 2);
    assert_eq!(state.receipts.len(), 2);
    assert!(executor.commands().is_empty());
    assert_eq!(state.finish.unwrap().summary, "VERDICT: APPROVE");

    let recorded = model.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[1].items.contains(&opaque));
    assert!(recorded[1].items.iter().any(|item| matches!(
        item,
        TurnItem::Text {
            role: Role::User,
            content,
        } if content.contains("Protocol reminder")
    )));
}

#[tokio::test]
async fn agent_fails_closed_after_max_consecutive_text_only_turns() {
    let text_turn = || {
        Ok(ok_response(
            "model-a",
            vec![TurnItem::AssistantText {
                text: "Still refusing to call a tool.".to_string(),
                phase: None,
            }],
        ))
    };
    let model = Arc::new(ScriptedModel::new(vec![
        text_turn(),
        text_turn(),
        text_turn(),
    ]));
    let executor = Arc::new(CountingExecutor::new(""));
    let store = Arc::new(MemoryRunStore::new());
    let effects = AgentEffects {
        model,
        executor: executor.clone(),
        approval: Arc::new(AlwaysApprove),
        reviewer: None,
        store,
        events: None,
    };

    let err = run_code_agent(
        AgentOptions::new("review", "/tmp", "model-a", default_channels()),
        &effects,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        AfcError::InvalidProtocol(msg) if msg.contains("contained no tool calls")
    ));
    assert!(executor.commands().is_empty());
}
