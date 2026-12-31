use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc_adapters::{
    Authenticator, BoxFuture, CallerAuthority, CharterResolver,
    DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS, DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
    EndpointPolicy, FixtureAdapter, FixtureTurn, GatewayAdapter, GatewayConfig, GatewayErrorBody,
    HandlerTransport, HttpRequest, HttpResponse, HttpTransport, ModelCompleter,
    ModelCompletionInput, ModelCompletionOutput, OPENAI_PROVIDER_ID, OpenAiConfig,
    OpenAiResponsesAdapter, OpenAiWireOptions, SessionIdPolicy, TransportError, TurnHandler,
    TurnHandlerConfig, UsageRecorder, decode_responses_response, encode_responses_request,
    gateway_max_output_tokens_for_effort,
};
use afc_charter::{CharterAuthorityMode, CharterReceipt, CharterSpec};
use afc_core::{
    AfcError, AfcResult, AssistantPhase, CONTRACT_VERSION, CodeToolCall, FinishPayload,
    ModelClient, PromptChannels, ReasoningEffort, Role, StopReason, TokenUsage, TurnItem,
    TurnRequest, async_trait, code_space_protocol_prompt,
};
use serde_json::{Value, json};

fn sample_charter() -> CharterSpec {
    let mut traits = BTreeMap::new();
    traits.insert(
        "verification".to_string(),
        "Verify concrete command output before calling finish.".to_string(),
    );
    CharterSpec {
        id: "acme-engineering".to_string(),
        revision: "2026-01".to_string(),
        identity: "You are a disciplined software engineering assistant for Acme Corp.".to_string(),
        principles: vec![
            "Prefer small, verifiable changes.".to_string(),
            "Never fabricate test results.".to_string(),
        ],
        traits,
        coding_guidance: vec!["Keep interfaces explicit and well-typed.".to_string()],
        allowed_models: vec!["model-alpha".to_string(), "model-beta".to_string()],
        metadata: BTreeMap::new(),
    }
}

fn sample_request(
    model: &str,
    charter: Option<String>,
    effort: Option<ReasoningEffort>,
) -> TurnRequest {
    TurnRequest {
        model: model.to_string(),
        channels: PromptChannels::new(
            charter,
            code_space_protocol_prompt("/workspace/demo", None),
            Some("AGENTS.md: Run cargo test before finishing.".to_string()),
        ),
        items: vec![TurnItem::Text {
            role: Role::User,
            content: "List files in the repository.".to_string(),
        }],
        max_output_tokens: Some(2048),
        reasoning_effort: effort,
        tool_choice: None,
        metadata: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// FixtureAdapter tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fixture_adapter_records_requests_and_enforces_fail_closed_effort_and_budget() {
    let adapter = FixtureAdapter::new([
        FixtureTurn::exec("call_1", "ls -la"),
        FixtureTurn::finish(
            "call_2",
            "Listed workspace files.",
            "Ran `ls -la` and observed directory entries.",
            vec![],
        ),
    ])
    .with_supported_efforts(vec![ReasoningEffort::Low, ReasoningEffort::Medium]);

    let req1 = sample_request(
        "model-alpha",
        Some("Charter".into()),
        Some(ReasoningEffort::Medium),
    );
    let resp1 = adapter.query(&req1).await.expect("turn 1 succeeds");
    assert_eq!(resp1.model, "model-alpha");
    assert_eq!(resp1.stop_reason, StopReason::Completed);

    // Unsupported effort must fail closed.
    let req_high = sample_request(
        "model-alpha",
        Some("Charter".into()),
        Some(ReasoningEffort::High),
    );
    let err = adapter
        .query(&req_high)
        .await
        .expect_err("high effort must fail closed");
    assert!(matches!(
        err,
        AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::High,
            ..
        }
    ));

    let recorded = adapter.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].reasoning_effort, Some(ReasoningEffort::Medium));
    assert_eq!(recorded[0].channels.charter.as_deref(), Some("Charter"));
    assert_eq!(recorded[1].reasoning_effort, Some(ReasoningEffort::High));

    // Budget check
    let small_adapter =
        FixtureAdapter::new([FixtureTurn::exec("c1", "echo hi")]).with_max_request_bytes(64);
    assert!(!small_adapter.context_fits(&req1));
    let budget_err = small_adapter
        .query(&req1)
        .await
        .expect_err("oversized fixture request must fail with BudgetExceeded");
    assert!(matches!(budget_err, AfcError::BudgetExceeded { .. }));
}

#[tokio::test]
async fn fixture_adapter_simulates_model_mismatch_and_incomplete_status() {
    let adapter = FixtureAdapter::new([
        FixtureTurn::ModelMismatch {
            returned_model: "model-wrong".to_string(),
            items: vec![TurnItem::ToolCall {
                call_id: "c1".to_string(),
                tool: CodeToolCall::Exec {
                    timeout_secs: None,
                    command: "pwd".to_string(),
                },
            }],
        },
        FixtureTurn::Incomplete {
            stop_reason: StopReason::MaxTokens,
            items: vec![],
        },
    ])
    .with_fail_closed_response_checks(true);

    let req = sample_request("model-alpha", None, None);
    let err1 = adapter.query(&req).await.expect_err("model mismatch");
    assert!(matches!(
        err1,
        AfcError::ModelMismatch {
            ref requested,
            ref returned
        } if requested == "model-alpha" && returned == "model-wrong"
    ));

    let err2 = adapter.query(&req).await.expect_err("incomplete status");
    assert!(matches!(
        err2,
        AfcError::IncompleteResponse {
            stop_reason: StopReason::MaxTokens,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// OpenAI Responses pure wire translator & offline adapter tests
// ---------------------------------------------------------------------------

struct MockHttpTransport {
    requests: Mutex<Vec<HttpRequest>>,
    response: Mutex<Option<Result<HttpResponse, TransportError>>>,
}

impl MockHttpTransport {
    fn returning(response: HttpResponse) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            response: Mutex::new(Some(Ok(response))),
        }
    }

    fn captured(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for MockHttpTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        let result = self.response.lock().unwrap().take().unwrap_or_else(|| {
            Err(TransportError::Network {
                retryable: false,
                message: "no mocked response configured".to_string(),
            })
        });
        Box::pin(async move { result })
    }
}

#[test]
fn openai_wire_encode_preserves_three_channels_strict_tools_effort_and_opaque_reasoning() {
    let charter_text = sample_charter().render_canonical();
    let mut req = sample_request(
        "gpt-6-astra",
        Some(charter_text.clone()),
        Some(ReasoningEffort::High),
    );
    req.items.push(TurnItem::OpaqueReasoning {
        provider: OPENAI_PROVIDER_ID.to_string(),
        id: Some("rs_123".to_string()),
        summary: vec!["Inspect repository layout".to_string()],
        opaque_state: Some("enc_blob_abc".to_string()),
    });
    req.items.push(TurnItem::ToolCall {
        call_id: "call_1".to_string(),
        tool: CodeToolCall::Exec {
            timeout_secs: None,
            command: "ls".to_string(),
        },
    });
    req.items.push(TurnItem::ToolResult {
        call_id: "call_1".to_string(),
        output: json!({ "output": "README.md\n", "exit_code": 0, "timed_out": false }),
    });

    let encoded =
        encode_responses_request(&req, &OpenAiWireOptions::default()).expect("encode succeeds");

    assert_eq!(encoded["model"], "gpt-6-astra");
    assert_eq!(encoded["instructions"], charter_text);
    assert_eq!(encoded["tool_choice"], "required");
    assert_eq!(encoded["parallel_tool_calls"], false);
    assert_eq!(encoded["store"], false);
    assert_eq!(encoded["stream"], false);
    assert_eq!(encoded["max_output_tokens"], 2048);
    assert_eq!(encoded["reasoning"]["effort"], "high");
    assert_eq!(encoded["include"], json!(["reasoning.encrypted_content"]));

    let tools = encoded["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "exec");
    assert_eq!(tools[0]["strict"], true);
    assert_eq!(tools[1]["name"], "finish");
    assert_eq!(tools[1]["strict"], true);

    let input = encoded["input"].as_array().expect("input array");
    // Protocol and project context stay separate developer messages — never demoted to user.
    assert_eq!(input[0]["role"], "developer");
    assert!(
        input[0]["content"]
            .as_str()
            .unwrap()
            .contains("Bounded Code Functional Space")
    );
    assert_eq!(input[1]["role"], "developer");
    assert!(input[1]["content"].as_str().unwrap().contains("AGENTS.md"));
    assert_eq!(input[2]["role"], "user");

    // OpaqueReasoning round-tripped back as OpenAI reasoning item with encrypted_content.
    let reasoning = &input[3];
    assert_eq!(reasoning["type"], "reasoning");
    assert_eq!(reasoning["id"], "rs_123");
    assert_eq!(reasoning["encrypted_content"], "enc_blob_abc");
    assert_eq!(reasoning["summary"][0]["text"], "Inspect repository layout");
}

#[test]
fn openai_wire_decode_roundtrips_opaque_reasoning_and_fails_closed() {
    let raw = json!({
        "id": "resp_001",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [
            {
                "type": "reasoning",
                "id": "rs_99",
                "summary": [{ "type": "summary_text", "text": "Plan command" }],
                "encrypted_content": "cipher_xyz"
            },
            {
                "type": "message",
                "role": "assistant",
                "phase": "commentary",
                "content": [{ "type": "output_text", "text": "Checking files." }]
            },
            {
                "type": "function_call",
                "call_id": "call_exec_1",
                "name": "exec",
                "arguments": "{\"command\":\"ls -la\"}"
            }
        ],
        "usage": {
            "input_tokens": 100,
            "output_tokens": 40,
            "output_tokens_details": { "reasoning_tokens": 15 },
            "input_tokens_details": { "cached_tokens": 20 },
            "total_tokens": 140
        }
    });

    let decoded = decode_responses_response(&raw, "gpt-6-astra").expect("valid response");
    assert_eq!(decoded.model, "gpt-6-astra");
    assert_eq!(decoded.request_id.as_deref(), Some("resp_001"));
    assert_eq!(decoded.provider.as_deref(), Some(OPENAI_PROVIDER_ID));
    assert_eq!(decoded.usage.as_ref().unwrap().reasoning_tokens, Some(15));
    assert_eq!(
        decoded.usage.as_ref().unwrap().cached_input_tokens,
        Some(20)
    );

    assert!(matches!(
        &decoded.items[0],
        TurnItem::OpaqueReasoning {
            provider,
            id: Some(id),
            opaque_state: Some(enc),
            ..
        } if provider == OPENAI_PROVIDER_ID && id == "rs_99" && enc == "cipher_xyz"
    ));
    assert!(matches!(
        &decoded.items[1],
        TurnItem::AssistantText {
            text,
            phase: Some(AssistantPhase::Commentary)
        } if text == "Checking files."
    ));
    assert!(matches!(
        &decoded.items[2],
        TurnItem::ToolCall {
            call_id,
            tool: CodeToolCall::Exec { command, .. }
        } if call_id == "call_exec_1" && command == "ls -la"
    ));

    // Fail-closed: mismatched model
    let err = decode_responses_response(&raw, "other-model").expect_err("model mismatch");
    assert!(matches!(err, AfcError::ModelMismatch { .. }));

    // Fail-closed: incomplete status
    let mut incomplete = raw.clone();
    incomplete["status"] = json!("incomplete");
    incomplete["incomplete_details"] = json!({ "reason": "max_output_tokens" });
    let err = decode_responses_response(&incomplete, "gpt-6-astra").expect_err("incomplete");
    assert!(matches!(
        err,
        AfcError::IncompleteResponse {
            stop_reason: StopReason::MaxTokens,
            ..
        }
    ));

    // Fail-closed: unknown tool outside bounded code space
    let bad_tool = json!({
        "id": "resp_002",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_1",
            "name": "write_file",
            "arguments": "{}"
        }]
    });
    assert!(matches!(
        decode_responses_response(&bad_tool, "gpt-6-astra"),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Fail-closed: extra unknown argument key on exec
    let bad_args = json!({
        "id": "resp_003",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_1",
            "name": "exec",
            "arguments": "{\"command\":\"ls\",\"extra\":true}"
        }]
    });
    assert!(matches!(
        decode_responses_response(&bad_args, "gpt-6-astra"),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[tokio::test]
async fn openai_adapter_offline_http_roundtrip_and_effort_fail_closed() {
    let raw_resp = json!({
        "id": "resp_live_sim",
        "model": "gpt-6-astra",
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "call_done",
            "name": "finish",
            "arguments": "{\"summary\":\"Done\",\"verification\":\"Verified\",\"changed_files\":[]}"
        }]
    });
    let transport = Arc::new(MockHttpTransport::returning(HttpResponse::json(
        200, &raw_resp,
    )));
    let config = OpenAiConfig::new("test-key-not-real")
        .with_endpoint("http://127.0.0.1:9999/v1/responses")
        .with_timeout(Duration::from_secs(10));

    let adapter =
        OpenAiResponsesAdapter::with_transport(config, transport.clone()).expect("valid config");
    let req = sample_request("gpt-6-astra", None, Some(ReasoningEffort::Low));
    let resp = adapter.query(&req).await.expect("offline roundtrip ok");
    assert_eq!(resp.model, "gpt-6-astra");

    let captured = transport.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].header("authorization"),
        Some("Bearer test-key-not-real")
    );
    let sent_json: Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent_json["reasoning"]["effort"], "low");

    // Fail-closed unsupported reasoning effort
    let restricted = OpenAiResponsesAdapter::with_transport(
        OpenAiConfig::new("test-key").with_supported_efforts(vec![]),
        Arc::new(MockHttpTransport::returning(HttpResponse::json(
            200, &raw_resp,
        ))),
    )
    .unwrap();
    let err = restricted
        .query(&req)
        .await
        .expect_err("unsupported effort must fail closed");
    assert!(matches!(err, AfcError::UnsupportedReasoningEffort { .. }));

    // `xhigh` encodes cleanly on supported OpenAI models and fails closed on pre-xhigh models or API 400.
    for supported_model in ["gpt-6-astra", "gpt-6.1-sol", "gpt-5.2", "gpt-5.1-codex-max"] {
        let req_xhigh = sample_request(supported_model, None, Some(ReasoningEffort::XHigh));
        let encoded_xhigh =
            encode_responses_request(&req_xhigh, &OpenAiWireOptions::default()).unwrap();
        assert_eq!(encoded_xhigh["reasoning"]["effort"], "xhigh");
    }
    for unsupported_model in ["gpt-5-mini", "gpt-5", "gpt-5.1", "o3", "o4-mini", "gpt-4o"] {
        let req_xhigh = sample_request(unsupported_model, None, Some(ReasoningEffort::XHigh));
        assert!(
            matches!(
                encode_responses_request(&req_xhigh, &OpenAiWireOptions::default()),
                Err(AfcError::UnsupportedReasoningEffort {
                    effort: ReasoningEffort::XHigh,
                    ..
                })
            ),
            "expected '{unsupported_model}' to reject xhigh"
        );
    }
    let upstream_effort_err = HttpResponse::json(
        400,
        &json!({
            "error": {
                "message": "Unsupported value: 'xhigh' is not supported",
                "type": "invalid_request_error",
                "param": "reasoning.effort",
                "code": "unsupported_value"
            }
        }),
    );
    let err_adapter = OpenAiResponsesAdapter::with_transport(
        OpenAiConfig::new("test-key").with_endpoint("http://127.0.0.1:9999/v1/responses"),
        Arc::new(MockHttpTransport::returning(upstream_effort_err)),
    )
    .unwrap();
    let wire_err = err_adapter
        .query(&sample_request(
            "gpt-future",
            None,
            Some(ReasoningEffort::XHigh),
        ))
        .await
        .expect_err("upstream HTTP 400 reasoning.effort must map to UnsupportedReasoningEffort");
    assert!(matches!(
        wire_err,
        AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::XHigh,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// GatewayAdapter <-> TurnHandler full offline contract tests
// ---------------------------------------------------------------------------

struct StaticAuth {
    expected_token: String,
    authority: CallerAuthority,
}

#[async_trait]
impl Authenticator for StaticAuth {
    async fn authenticate(&self, request: &HttpRequest) -> AfcResult<Option<CallerAuthority>> {
        let expected = format!("Bearer {}", self.expected_token);
        if request.header("authorization") == Some(expected.as_str()) {
            Ok(Some(self.authority.clone()))
        } else {
            Ok(None)
        }
    }
}

struct StaticCharterResolver {
    allowed_session: String,
    charter: CharterSpec,
}

#[async_trait]
impl CharterResolver for StaticCharterResolver {
    async fn resolve_charter(
        &self,
        _authority: &CallerAuthority,
        session_id: &str,
    ) -> AfcResult<Option<CharterSpec>> {
        if session_id == self.allowed_session {
            Ok(Some(self.charter.clone()))
        } else {
            Ok(None)
        }
    }
}

type CompletionFn =
    Box<dyn Fn(&ModelCompletionInput) -> AfcResult<ModelCompletionOutput> + Send + Sync>;

struct RecordingCompleter {
    supported_efforts: Vec<ReasoningEffort>,
    inputs: Mutex<Vec<ModelCompletionInput>>,
    outcome: Mutex<CompletionFn>,
}

impl RecordingCompleter {
    fn new<F>(supported_efforts: Vec<ReasoningEffort>, f: F) -> Self
    where
        F: Fn(&ModelCompletionInput) -> AfcResult<ModelCompletionOutput> + Send + Sync + 'static,
    {
        Self {
            supported_efforts,
            inputs: Mutex::new(Vec::new()),
            outcome: Mutex::new(Box::new(f)),
        }
    }

    fn captured_inputs(&self) -> Vec<ModelCompletionInput> {
        self.inputs.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelCompleter for RecordingCompleter {
    fn supports_reasoning_effort(&self, effort: ReasoningEffort) -> bool {
        self.supported_efforts.contains(&effort)
    }

    async fn complete(&self, input: ModelCompletionInput) -> AfcResult<ModelCompletionOutput> {
        self.inputs.lock().unwrap().push(input.clone());
        let f = self.outcome.lock().unwrap();
        f(&input)
    }
}

#[derive(Default)]
struct RecordingUsage {
    records: Mutex<Vec<(CallerAuthority, String, TokenUsage, StopReason)>>,
}

impl RecordingUsage {
    fn entries(&self) -> Vec<(CallerAuthority, String, TokenUsage, StopReason)> {
        self.records.lock().unwrap().clone()
    }
}

#[async_trait]
impl UsageRecorder for RecordingUsage {
    async fn record_usage(
        &self,
        authority: &CallerAuthority,
        session_id: &str,
        completion: &ModelCompletionOutput,
    ) -> AfcResult<()> {
        self.records.lock().unwrap().push((
            authority.clone(),
            session_id.to_string(),
            completion.usage.clone(),
            completion.stop_reason.clone(),
        ));
        Ok(())
    }
}

struct CountingTransport {
    calls: AtomicUsize,
    inner: Arc<dyn HttpTransport>,
}

impl CountingTransport {
    fn new(inner: Arc<dyn HttpTransport>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            inner,
        }
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl HttpTransport for CountingTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.send(request)
    }
}

fn build_gateway_pair(
    completer: Arc<RecordingCompleter>,
    usage: Arc<RecordingUsage>,
    token: &str,
    session_id: &str,
    handler_config: TurnHandlerConfig,
    client_max_bytes: usize,
) -> (GatewayAdapter, Arc<CountingTransport>) {
    let auth = StaticAuth {
        expected_token: "valid-token".to_string(),
        authority: CallerAuthority {
            tenant_id: "acme-org".to_string(),
            actor_id: "dev-alice".to_string(),
            attributes: BTreeMap::new(),
        },
    };
    let resolver = StaticCharterResolver {
        allowed_session: "acme/run-42".to_string(),
        charter: sample_charter(),
    };

    struct ArcCompleter(Arc<RecordingCompleter>);
    #[async_trait]
    impl ModelCompleter for ArcCompleter {
        fn supports_reasoning_effort(&self, effort: ReasoningEffort) -> bool {
            self.0.supports_reasoning_effort(effort)
        }
        async fn complete(&self, input: ModelCompletionInput) -> AfcResult<ModelCompletionOutput> {
            self.0.complete(input).await
        }
    }

    let handler = Arc::new(TurnHandler::with_config(
        auth,
        resolver,
        ArcCompleter(completer),
        usage,
        handler_config,
    ));
    let bridge = Arc::new(HandlerTransport::new(handler));
    let counting = Arc::new(CountingTransport::new(bridge));

    let policy =
        EndpointPolicy::https_hosts(["gateway.acme.example"]).with_exact_path("/v1/code/turn");
    let config = GatewayConfig::new(
        "https://gateway.acme.example/v1/code/turn",
        policy,
        token,
        session_id,
    )
    .with_max_request_bytes(client_max_bytes)
    .with_authority_mode(CharterAuthorityMode::ServerResolved);

    let client =
        GatewayAdapter::with_transport(config, counting.clone()).expect("valid gateway client");
    (client, counting)
}

#[tokio::test]
async fn gateway_handler_roundtrip_proves_three_channel_zero_duplication_and_receipt() {
    let charter = sample_charter();
    let expected_canonical = charter.render_canonical();
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
        ],
        |input| {
            Ok(ModelCompletionOutput {
                model: input.model.clone(),
                provider: "mock-upstream".to_string(),
                stop_reason: StopReason::Completed,
                items: vec![
                    TurnItem::OpaqueReasoning {
                        provider: "mock-upstream".to_string(),
                        id: Some("r_1".to_string()),
                        summary: vec!["Check repo".to_string()],
                        opaque_state: Some("opaque_sig_01".to_string()),
                    },
                    TurnItem::ToolCall {
                        call_id: "call_1".to_string(),
                        tool: CodeToolCall::Exec {
                            timeout_secs: None,
                            command: "ls".to_string(),
                        },
                    },
                ],
                usage: TokenUsage {
                    input_tokens: 210,
                    output_tokens: 55,
                    reasoning_tokens: Some(12),
                    cached_input_tokens: None,
                    total_tokens: Some(265),
                },
                request_id: "req-roundtrip-1".to_string(),
            })
        },
    ));

    let (client, counting) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );

    // Server-resolved mode: client omits charter channel so server injects authoritative charter once.
    let req = sample_request("model-alpha", None, Some(ReasoningEffort::XHigh));
    assert!(client.context_fits(&req));

    let resp = client
        .query(&req)
        .await
        .expect("gateway roundtrip succeeds");
    assert_eq!(counting.count(), 1);
    assert_eq!(resp.model, "model-alpha");
    assert_eq!(resp.provider.as_deref(), Some("mock-upstream"));
    assert_eq!(resp.request_id.as_deref(), Some("req-roundtrip-1"));

    // Verify SHA-256 charter receipt against canonical charter spec.
    let receipt_ref = resp.charter_receipt.expect("charter receipt present");
    let full_receipt = CharterReceipt {
        id: receipt_ref.id,
        revision: receipt_ref.revision,
        sha256: receipt_ref.sha256.expect("sha256 present"),
    };
    assert!(charter.verify_receipt(&full_receipt));

    // Verify 3-channel zero duplication and zero system->user demotion in upstream input!
    let inputs = completer.captured_inputs();
    assert_eq!(inputs.len(), 1);
    let captured = &inputs[0];
    assert_eq!(captured.reasoning_effort, Some(ReasoningEffort::XHigh));
    assert_eq!(
        captured.channels.charter.as_deref(),
        Some(expected_canonical.as_str())
    );
    assert!(!captured.channels.protocol.contains(&expected_canonical));
    assert!(
        !captured
            .channels
            .project_context
            .as_deref()
            .unwrap_or_default()
            .contains(&expected_canonical)
    );
    // Original user item is intact; no injected system->user demoted messages!
    assert_eq!(captured.items.len(), 1);
    assert!(matches!(
        &captured.items[0],
        TurnItem::Text {
            role: Role::User,
            content
        } if content == "List files in the repository."
    ));

    // Usage recorded exactly once.
    assert_eq!(usage.entries().len(), 1);
    assert_eq!(usage.entries()[0].2.input_tokens, 210);
}

#[tokio::test]
async fn handler_accounts_for_adapter_rejections_before_returning_error() {
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(vec![], |input| {
        afc_adapters::decode_lmstudio_response(
            &json!({
                "model": input.model, "status": "completed", "output": [],
                "id": "rejected-local-1", "usage": {"input_tokens": 12, "output_tokens": 6, "total_tokens": 18},
            }),
            &input.model,
        )?;
        unreachable!("empty output must fail decoding")
    }));
    let (client, _) = build_gateway_pair(
        completer,
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );
    let error = client
        .query(&sample_request("model-alpha", None, None))
        .await
        .unwrap_err();
    assert_eq!(error.error_code(), "invalid_protocol");
    let entries = usage.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].2.total_tokens, Some(18));
}

#[tokio::test]
async fn gateway_and_handler_reject_duplicate_charter_injection() {
    let charter = sample_charter();
    let canonical = charter.render_canonical();
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(vec![], |_| {
        panic!("completer must not be called when charter is duplicated")
    }));

    let (client, counting) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );

    // 1. Client-side rejects providing `channels.charter` in ServerResolved mode.
    let dup_channel = sample_request("model-alpha", Some(canonical.clone()), None);
    let err = client
        .query(&dup_channel)
        .await
        .expect_err("client must reject charter in ServerResolved mode");
    assert!(matches!(err, AfcError::InvalidProtocol(_)));
    assert_eq!(counting.count(), 0);

    // 2. Server-side rejects charter text smuggled inside `channels.protocol`.
    let mut smuggled = sample_request("model-alpha", None, None);
    smuggled.channels.protocol.push_str("\n\n");
    smuggled.channels.protocol.push_str(&canonical);
    let err = client
        .query(&smuggled)
        .await
        .expect_err("handler must reject charter embedded in protocol");
    assert!(matches!(err, AfcError::InvalidProtocol(_)));
    assert_eq!(completer.captured_inputs().len(), 0);
}

#[tokio::test]
async fn gateway_handler_effort_fail_closed_both_client_and_server() {
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(vec![ReasoningEffort::Low], |_| {
        panic!("completer must not run when reasoning effort is unsupported")
    }));

    let (client, counting) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );

    // Server does not support High -> returns HTTP 400 unsupported_reasoning_effort -> AfcError::UnsupportedReasoningEffort
    for unsupported in [ReasoningEffort::High, ReasoningEffort::XHigh] {
        let req_bad = sample_request("model-alpha", None, Some(unsupported));
        let err = client
            .query(&req_bad)
            .await
            .expect_err("server must fail closed on unsupported effort");
        assert!(matches!(
            err,
            AfcError::UnsupportedReasoningEffort { effort, .. } if effort == unsupported
        ));
    }
    assert_eq!(counting.count(), 2);
    assert_eq!(completer.captured_inputs().len(), 0);

    // Client configured without reasoning effort support fails before transport.
    let policy = EndpointPolicy::https_hosts(["gateway.acme.example"]);
    let cfg = GatewayConfig::new(
        "https://gateway.acme.example/turn",
        policy,
        "valid-token",
        "acme/run-42",
    )
    .without_reasoning_effort_support();
    let client_no_effort = GatewayAdapter::with_transport(cfg, counting.clone()).unwrap();
    let before = counting.count();
    let req_high = sample_request("model-alpha", None, Some(ReasoningEffort::High));
    let err = client_no_effort
        .query(&req_high)
        .await
        .expect_err("client must fail closed on unsupported effort");
    assert!(matches!(err, AfcError::UnsupportedReasoningEffort { .. }));
    assert_eq!(counting.count(), before);
}

#[tokio::test]
async fn gateway_handler_enforces_auth_401_and_model_denial_403() {
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
        |_| panic!("completer must not be invoked on auth/charter denial"),
    ));

    // Auth 401
    let (bad_auth_client, _) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "wrong-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );
    let req = sample_request("model-alpha", None, None);
    let err = bad_auth_client
        .query(&req)
        .await
        .expect_err("invalid token must return 401");
    assert!(matches!(err, AfcError::Unauthorized(_)));
    assert_eq!(completer.captured_inputs().len(), 0);

    // Model denial 403
    let (good_client, _) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );
    let denied_model_req = sample_request("forbidden-model-z", None, None);
    let err = good_client
        .query(&denied_model_req)
        .await
        .expect_err("disallowed model must return 403");
    assert!(matches!(err, AfcError::CharterDenied(_)));
    assert_eq!(completer.captured_inputs().len(), 0);
}

#[tokio::test]
async fn handler_records_usage_before_terminal_validation_on_truncated_and_invalid_outputs() {
    // Case 1: Truncated response (StopReason::MaxTokens) -> HTTP 502 incomplete_response,
    // yet UsageRecorder MUST have recorded the tokens!
    let usage_truncated = Arc::new(RecordingUsage::default());
    let completer_truncated = Arc::new(RecordingCompleter::new(vec![], |input| {
        Ok(ModelCompletionOutput {
            model: input.model.clone(),
            provider: "mock".to_string(),
            stop_reason: StopReason::MaxTokens,
            items: vec![TurnItem::AssistantText {
                text: "partial output cut off".to_string(),
                phase: None,
            }],
            usage: TokenUsage {
                input_tokens: 500,
                output_tokens: 2048,
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(2548),
            },
            request_id: "req-trunc-1".to_string(),
        })
    }));

    let (client, _) = build_gateway_pair(
        completer_truncated,
        usage_truncated.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );

    let req = sample_request("model-alpha", None, None);
    let err = client
        .query(&req)
        .await
        .expect_err("truncated completion must be rejected");
    assert!(matches!(err, AfcError::IncompleteResponse { .. }));

    let entries = usage_truncated.entries();
    assert_eq!(
        entries.len(),
        1,
        "usage must be recorded BEFORE terminal stop_reason validation"
    );
    assert_eq!(entries[0].2.input_tokens, 500);
    assert_eq!(entries[0].2.output_tokens, 2048);
    assert_eq!(entries[0].3, StopReason::MaxTokens);

    // Case 2: Model mismatch from upstream -> HTTP 502 model_mismatch, usage STILL recorded!
    let usage_mismatch = Arc::new(RecordingUsage::default());
    let completer_mismatch = Arc::new(RecordingCompleter::new(vec![], |_| {
        Ok(ModelCompletionOutput {
            model: "unexpected-model".to_string(),
            provider: "mock".to_string(),
            stop_reason: StopReason::Completed,
            items: vec![TurnItem::ToolCall {
                call_id: "c1".to_string(),
                tool: CodeToolCall::Finish(FinishPayload {
                    summary: "done".to_string(),
                    verification: "ok".to_string(),
                    changed_files: vec![],
                }),
            }],
            usage: TokenUsage {
                input_tokens: 111,
                output_tokens: 22,
                reasoning_tokens: None,
                cached_input_tokens: None,
                total_tokens: Some(133),
            },
            request_id: "req-mismatch-1".to_string(),
        })
    }));

    let (client2, _) = build_gateway_pair(
        completer_mismatch,
        usage_mismatch.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        512 * 1024,
    );
    let err2 = client2
        .query(&req)
        .await
        .expect_err("model mismatch must fail closed");
    assert!(matches!(err2, AfcError::ModelMismatch { .. }));
    assert_eq!(usage_mismatch.entries().len(), 1);
    assert_eq!(usage_mismatch.entries()[0].2.input_tokens, 111);
}

#[tokio::test]
async fn gateway_preflight_budget_overflow_and_server_413_rejection() {
    let usage = Arc::new(RecordingUsage::default());
    let completer = Arc::new(RecordingCompleter::new(vec![], |_| {
        panic!("completer must not run when budget is exceeded")
    }));

    // Client-side pre-flight rejects request exceeding 256 bytes BEFORE sending over transport.
    let (tight_client, counting) = build_gateway_pair(
        completer.clone(),
        usage.clone(),
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default(),
        256,
    );
    let req = sample_request("model-alpha", None, None);
    assert!(!tight_client.context_fits(&req));
    let err = tight_client
        .query(&req)
        .await
        .expect_err("client must reject budget overflow pre-flight");
    assert!(matches!(err, AfcError::BudgetExceeded { .. }));
    assert_eq!(
        counting.count(),
        0,
        "no HTTP request should be sent on overflow"
    );

    // Server-side independently enforces its own max_request_bytes -> HTTP 413 budget_exceeded.
    let (client_large, counting_server) = build_gateway_pair(
        completer,
        usage,
        "valid-token",
        "acme/run-42",
        TurnHandlerConfig::default().with_max_request_bytes(256),
        512 * 1024,
    );
    let err = client_large
        .query(&req)
        .await
        .expect_err("server must reject oversized body with 413");
    assert!(matches!(err, AfcError::BudgetExceeded { .. }));
    assert_eq!(counting_server.count(), 1);
}

#[tokio::test]
async fn handler_emits_structured_error_codes_not_blanket_503() {
    let auth = StaticAuth {
        expected_token: "valid-token".to_string(),
        authority: CallerAuthority {
            tenant_id: "t".to_string(),
            actor_id: "u".to_string(),
            attributes: BTreeMap::new(),
        },
    };
    let resolver = StaticCharterResolver {
        allowed_session: "custom-id-1".to_string(),
        charter: sample_charter(),
    };
    let completer = RecordingCompleter::new(vec![], |_| {
        Err(AfcError::Transport {
            retryable: true,
            message: "upstream rate limit".to_string(),
        })
    });
    let handler = TurnHandler::with_config(
        auth,
        resolver,
        completer,
        Arc::new(RecordingUsage::default()),
        TurnHandlerConfig::default().with_session_id_policy(SessionIdPolicy::non_empty_ascii(64)),
    );

    // 405 method_not_allowed
    let mut get_req = HttpRequest::post_json(
        "https://gateway.acme.example/turn",
        vec![],
        Duration::from_secs(5),
    );
    get_req.method = "GET".to_string();
    let r405 = handler.handle(&get_req).await;
    assert_eq!(r405.status, 405);
    let b405: GatewayErrorBody = serde_json::from_slice(&r405.body).unwrap();
    assert_eq!(b405.contract_version, CONTRACT_VERSION);
    assert_eq!(b405.error_code, "method_not_allowed");

    // 404 session_unavailable
    let body_404 = serde_json::to_vec(&json!({
        "contract_version": CONTRACT_VERSION,
        "session_id": "missing-session",
        "model": "model-alpha",
        "channels": { "protocol": "code protocol" },
        "items": [{ "type": "text", "role": "user", "content": "hi" }],
        "max_output_tokens": 512
    }))
    .unwrap();
    let req_404 = HttpRequest::post_json(
        "https://gateway.acme.example/turn",
        body_404,
        Duration::from_secs(5),
    )
    .with_bearer_token("valid-token");
    let r404 = handler.handle(&req_404).await;
    assert_eq!(r404.status, 404);
    let b404: GatewayErrorBody = serde_json::from_slice(&r404.body).unwrap();
    assert_eq!(b404.error_code, "session_unavailable");
    assert!(!b404.retryable);

    // 503 transport_retryable with retryable=true
    let body_503 = serde_json::to_vec(&json!({
        "contract_version": CONTRACT_VERSION,
        "session_id": "custom-id-1",
        "model": "model-alpha",
        "channels": { "protocol": "code protocol" },
        "items": [{ "type": "text", "role": "user", "content": "hi" }],
        "max_output_tokens": 512
    }))
    .unwrap();
    let req_503 = HttpRequest::post_json(
        "https://gateway.acme.example/turn",
        body_503,
        Duration::from_secs(5),
    )
    .with_bearer_token("valid-token");
    let r503 = handler.handle(&req_503).await;
    assert_eq!(r503.status, 503);
    let b503: GatewayErrorBody = serde_json::from_slice(&r503.body).unwrap();
    assert_eq!(b503.error_code, "transport_retryable");
    assert!(b503.retryable);
}

#[tokio::test]
async fn gateway_turn_request_id_stays_identical_across_retries_and_observes_billing() {
    use afc_adapters::{
        GatewayTurnBilling, GatewayTurnRequest, GatewayTurnResponse, RetryModelClient, RetryPolicy,
    };
    use afc_core::CharterReceiptRef;

    let charter = sample_charter();
    let receipt = charter.receipt();

    struct RetryTransport {
        requests: Mutex<Vec<GatewayTurnRequest>>,
        call_num: AtomicUsize,
        receipt: CharterReceipt,
    }

    impl HttpTransport for RetryTransport {
        fn send(
            &self,
            request: HttpRequest,
        ) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
            let parsed: GatewayTurnRequest =
                serde_json::from_slice(&request.body).expect("valid GatewayTurnRequest");
            self.requests.lock().unwrap().push(parsed.clone());
            let idx = self.call_num.fetch_add(1, Ordering::SeqCst);
            let resp = if idx == 0 {
                HttpResponse::json(
                    503,
                    &json!({
                        "contract_version": CONTRACT_VERSION,
                        "error_code": "transport_retryable",
                        "message": "temporary upstream timeout",
                        "retryable": true
                    }),
                )
            } else {
                let body = GatewayTurnResponse {
                    contract_version: CONTRACT_VERSION.to_string(),
                    model: parsed.model,
                    confirmed_model: None,
                    provider: "mock".to_string(),
                    stop_reason: StopReason::Completed,
                    items: vec![TurnItem::ToolCall {
                        call_id: format!("c_{idx}"),
                        tool: CodeToolCall::Exec {
                            command: "ls".to_string(),
                            timeout_secs: None,
                        },
                    }],
                    usage: None,
                    request_id: format!("srv_{idx}"),
                    charter_receipt: CharterReceiptRef {
                        id: self.receipt.id.clone(),
                        revision: self.receipt.revision.clone(),
                        sha256: Some(self.receipt.sha256.clone()),
                    },
                    billing: Some(GatewayTurnBilling {
                        turn_cogs: Some(afc_adapters::MeteredAmount {
                            units: "2400".to_string(),
                            usd: "$0.0020".to_string(),
                        }),
                        run_spent: Some(afc_adapters::MeteredAmount {
                            units: "5400".to_string(),
                            usd: "$0.0045".to_string(),
                        }),
                        run_remaining: Some(afc_adapters::MeteredAmount {
                            units: "594600".to_string(),
                            usd: "$0.4955".to_string(),
                        }),
                    }),
                };
                HttpResponse::json(200, &serde_json::to_value(&body).unwrap())
            };
            Box::pin(async move { Ok(resp) })
        }
    }

    let observed_billing: Arc<Mutex<Vec<GatewayTurnBilling>>> = Arc::new(Mutex::new(Vec::new()));
    let billing_clone = Arc::clone(&observed_billing);
    let transport = Arc::new(RetryTransport {
        requests: Mutex::new(Vec::new()),
        call_num: AtomicUsize::new(0),
        receipt,
    });
    let cfg = GatewayConfig::new(
        "https://gateway.acme.example/v1/turns",
        EndpointPolicy::https_hosts(["gateway.acme.example"]),
        "tok-123",
        "sess-retry-dedup",
    )
    .with_billing_observer(Arc::new(move |b| {
        billing_clone.lock().unwrap().push(b.clone());
    }));
    let adapter = Arc::new(GatewayAdapter::with_transport(cfg, transport.clone()).unwrap());
    let retrying =
        RetryModelClient::new(adapter, RetryPolicy::new(2)).with_sleeper(|_| Box::pin(async {}));

    // Step 1: initial attempt hits 503, retry succeeds -> both attempts MUST share request_id!
    let mut req = sample_request("model-alpha", None, Some(ReasoningEffort::Low));
    retrying
        .query(&req)
        .await
        .expect("step 1 succeeds on retry");

    // Step 2: history grows -> MUST produce a new request_id!
    req.items.push(TurnItem::ToolCall {
        call_id: "c_1".to_string(),
        tool: CodeToolCall::Exec {
            command: "ls".to_string(),
            timeout_secs: None,
        },
    });
    req.items.push(TurnItem::ToolResult {
        call_id: "c_1".to_string(),
        output: json!({ "output": "README.md\n", "exit_code": 0, "timed_out": false }),
    });
    retrying.query(&req).await.expect("step 2 succeeds");

    let recorded = transport.requests.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    let step1_attempt1_id = recorded[0].request_id.as_deref().expect("request_id sent");
    let step1_attempt2_id = recorded[1].request_id.as_deref().expect("request_id sent");
    let step2_id = recorded[2].request_id.as_deref().expect("request_id sent");
    assert_eq!(
        step1_attempt1_id, step1_attempt2_id,
        "retried turn must preserve identical request_id to prevent double-billing"
    );
    assert_ne!(
        step1_attempt1_id, step2_id,
        "subsequent step must generate a distinct request_id"
    );

    let billings = observed_billing.lock().unwrap();
    assert_eq!(billings.len(), 2);
    assert_eq!(billings[0].turn_cogs.as_ref().unwrap().usd, "$0.0020");
    assert_eq!(billings[0].run_spent.as_ref().unwrap().usd, "$0.0045");

    // A separate GatewayAdapter instance sharing the same `session_id` must NOT collide on Step 1!
    let cfg_second = GatewayConfig::new(
        "https://gateway.acme.example/v1/turns",
        EndpointPolicy::https_hosts(["gateway.acme.example"]),
        "tok-123",
        "sess-retry-dedup",
    );
    let adapter_second = GatewayAdapter::with_transport(cfg_second, transport.clone()).unwrap();
    let fresh_step1 = sample_request("model-alpha", None, Some(ReasoningEffort::Low));
    let second_env: GatewayTurnRequest =
        serde_json::from_slice(&adapter_second.encode_envelope(&fresh_step1).unwrap()).unwrap();
    assert_ne!(
        second_env.request_id.as_deref(),
        Some(step1_attempt1_id),
        "separate adapter runs sharing a session_id must generate distinct turn request_ids"
    );
}

#[tokio::test]
async fn gateway_adapter_preserves_usage_via_rejected_response_on_200_validation_failure() {
    use afc_adapters::GatewayTurnResponse;
    use afc_core::CharterReceiptRef;

    let charter = sample_charter();
    let receipt = charter.receipt();

    struct Truncated200Transport {
        receipt: CharterReceipt,
    }

    impl HttpTransport for Truncated200Transport {
        fn send(
            &self,
            _request: HttpRequest,
        ) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
            let body = GatewayTurnResponse {
                contract_version: CONTRACT_VERSION.to_string(),
                model: "model-alpha".to_string(),
                confirmed_model: None,
                provider: "mock".to_string(),
                stop_reason: StopReason::MaxTokens,
                items: vec![TurnItem::AssistantText {
                    text: "truncated mid-turn".to_string(),
                    phase: None,
                }],
                usage: Some(TokenUsage {
                    input_tokens: 400,
                    output_tokens: 2048,
                    total_tokens: Some(2448),
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                }),
                request_id: "srv_trunc_200".to_string(),
                charter_receipt: CharterReceiptRef {
                    id: self.receipt.id.clone(),
                    revision: self.receipt.revision.clone(),
                    sha256: Some(self.receipt.sha256.clone()),
                },
                billing: None,
            };
            let resp = HttpResponse::json(200, &serde_json::to_value(&body).unwrap());
            Box::pin(async move { Ok(resp) })
        }
    }

    let cfg = GatewayConfig::new(
        "https://gateway.acme.example/v1/turns",
        EndpointPolicy::https_hosts(["gateway.acme.example"]),
        "tok-123",
        "sess-trunc-200",
    );
    let adapter =
        GatewayAdapter::with_transport(cfg, Arc::new(Truncated200Transport { receipt })).unwrap();
    let req = sample_request("model-alpha", None, None);
    let err = adapter
        .query(&req)
        .await
        .expect_err("truncated 200 response must fail closed");
    assert_eq!(err.error_code(), "incomplete_response");
    let AfcError::RejectedResponse { response, source } = err else {
        panic!("expected RejectedResponse preserving usage, got: {err:?}");
    };
    assert!(
        response.items.is_empty(),
        "rejected items must never be executable"
    );
    assert_eq!(response.usage.unwrap().total_tokens, Some(2448));
    assert!(matches!(*source, AfcError::IncompleteResponse { .. }));
}

#[test]
fn gateway_adapter_scales_omitted_max_output_tokens_by_effort_and_respects_overrides() {
    let default_cfg = GatewayConfig::new(
        "https://gateway.acme.example/v1/turns",
        EndpointPolicy::https_hosts(["gateway.acme.example"]),
        "tok-123",
        "sess-effort-scale",
    );
    let adapter = GatewayAdapter::new(default_cfg).unwrap();

    for (effort, expected) in [
        (None, DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS),
        (
            Some(ReasoningEffort::Low),
            DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
        ),
        (
            Some(ReasoningEffort::Medium),
            DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
        ),
        (
            Some(ReasoningEffort::High),
            DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS,
        ),
        (
            Some(ReasoningEffort::XHigh),
            DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS,
        ),
    ] {
        let mut req = sample_request("model-alpha", None, effort);
        req.max_output_tokens = None;
        let wire: Value = serde_json::from_slice(&adapter.encode_envelope(&req).unwrap()).unwrap();
        assert_eq!(wire["max_output_tokens"], expected, "effort={effort:?}");
    }

    // Explicit per-request max_output_tokens wins even on XHigh.
    let explicit_req = sample_request("model-alpha", None, Some(ReasoningEffort::XHigh));
    let wire: Value =
        serde_json::from_slice(&adapter.encode_envelope(&explicit_req).unwrap()).unwrap();
    assert_eq!(wire["max_output_tokens"], 2048);

    // Explicit config override wins when customized away from the default.
    let custom_cfg = GatewayConfig::new(
        "https://gateway.acme.example/v1/turns",
        EndpointPolicy::https_hosts(["gateway.acme.example"]),
        "tok-123",
        "sess-effort-custom",
    )
    .with_default_max_output_tokens(4096);
    let custom_adapter = GatewayAdapter::new(custom_cfg).unwrap();
    let mut high_req = sample_request("model-alpha", None, Some(ReasoningEffort::High));
    high_req.max_output_tokens = None;
    let wire: Value =
        serde_json::from_slice(&custom_adapter.encode_envelope(&high_req).unwrap()).unwrap();
    assert_eq!(wire["max_output_tokens"], 4096);

    // Handler default limit must admit the highest effort-scaled gateway request.
    assert!(
        TurnHandlerConfig::default().max_output_tokens_limit
            >= gateway_max_output_tokens_for_effort(Some(ReasoningEffort::XHigh))
    );
}
