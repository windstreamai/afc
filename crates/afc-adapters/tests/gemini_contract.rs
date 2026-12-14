use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc_adapters::{
    BoxFuture, EndpointPolicy, GEMINI_PROVIDER_ID, GeminiConfig, GeminiGenerateContentAdapter,
    GeminiWireOptions, HttpRequest, HttpResponse, HttpTransport, TransportError,
    build_gemini_endpoint, decode_gemini_response, encode_gemini_request,
    validate_gemini_model_name,
};
use afc_core::{
    AfcError, CodeToolCall, FinishPayload, ModelClient, PromptChannels, ReasoningEffort, Role,
    StopReason, TurnItem, TurnRequest, code_space_protocol_prompt,
};
use serde_json::json;

fn sample_gemini_request(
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
            content: "Check files in workspace.".to_string(),
        }],
        max_output_tokens: Some(4096),
        reasoning_effort: effort,
        tool_choice: None,
        metadata: BTreeMap::new(),
    }
}

struct ScriptedTransport {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
}

impl ScriptedTransport {
    fn new(responses: impl IntoIterator<Item = HttpResponse>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
        }
    }

    fn captured(&self) -> Vec<HttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl HttpTransport for ScriptedTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.requests.lock().unwrap().push(request);
        let next = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::Network {
                    retryable: false,
                    message: "no scripted HTTP response left".to_string(),
                })
            });
        Box::pin(async move { next })
    }
}

#[test]
fn gemini_endpoint_builder_prevents_path_traversal_and_query_key_leaks() {
    let policy = EndpointPolicy::gemini_official();

    let official = build_gemini_endpoint(
        "https://generativelanguage.googleapis.com",
        "gemini-4-carbon",
        &policy,
    )
    .expect("official endpoint builds cleanly");
    assert_eq!(
        official,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent"
    );

    let local = build_gemini_endpoint("http://127.0.0.1:8787/", "gemini-4-hydrogen", &policy)
        .expect("localhost relay builds cleanly");
    assert_eq!(
        local,
        "http://127.0.0.1:8787/v1beta/models/gemini-4-hydrogen:generateContent"
    );

    // Reject path traversal and query injection in model names
    assert!(validate_gemini_model_name("../evil").is_err());
    assert!(validate_gemini_model_name("gemini-4-carbon?key=leak").is_err());
    assert!(validate_gemini_model_name("gemini-4-carbon/../../v1").is_err());
    assert!(validate_gemini_model_name("gemini:pro").is_err());
    assert!(validate_gemini_model_name("").is_err());

    // Reject ?key= or #fragment or embedded creds in base endpoint
    assert!(
        build_gemini_endpoint(
            "https://generativelanguage.googleapis.com?key=secret",
            "gemini-4-carbon",
            &policy
        )
        .is_err()
    );
    assert!(
        build_gemini_endpoint(
            "https://user:pass@generativelanguage.googleapis.com",
            "gemini-4-carbon",
            &policy
        )
        .is_err()
    );
    assert!(build_gemini_endpoint("https://evil.example.com", "gemini-4-carbon", &policy).is_err());

    // Explicit full endpoint matching the requested model succeeds.
    let explicit_ok = build_gemini_endpoint(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent",
        "gemini-4-carbon",
        &policy,
    )
    .expect("explicit matching endpoint succeeds");
    assert_eq!(
        explicit_ok,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:generateContent"
    );

    // Explicit full endpoint targeting a DIFFERENT model must fail closed with ModelMismatch.
    let mismatched = build_gemini_endpoint(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-hydrogen:generateContent",
        "gemini-4-carbon",
        &policy,
    )
    .expect_err("mismatched explicit model endpoint must fail closed");
    assert!(matches!(
        mismatched,
        AfcError::ModelMismatch {
            ref requested,
            ref returned
        } if requested == "gemini-4-carbon" && returned == "gemini-4-hydrogen"
    ));

    // Explicit full endpoint with nested/invalid path segments or empty model must fail closed.
    assert!(matches!(
        build_gemini_endpoint(
            "https://generativelanguage.googleapis.com/v1beta/models/a/b:generateContent",
            "gemini-4-carbon",
            &policy,
        ),
        Err(AfcError::InvalidProtocol(_))
    ));
    assert!(matches!(
        build_gemini_endpoint(
            "https://generativelanguage.googleapis.com/v1beta/models/:generateContent",
            "gemini-4-carbon",
            &policy,
        ),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[test]
fn gemini_encode_preserves_three_channels_strict_tools_effort_and_thought_signature() {
    let charter_text = "Charter: Prefer small, verifiable edits.".to_string();
    let mut req = sample_gemini_request(
        "gemini-4-carbon",
        Some(charter_text.clone()),
        Some(ReasoningEffort::High),
    );
    req.items.push(TurnItem::OpaqueReasoning {
        provider: GEMINI_PROVIDER_ID.to_string(),
        id: None,
        summary: vec!["Inspect repository files first.".to_string()],
        opaque_state: Some("sig_thought_part_01".to_string()),
    });
    req.items.push(TurnItem::OpaqueReasoning {
        provider: GEMINI_PROVIDER_ID.to_string(),
        id: Some("call_1".to_string()),
        summary: vec![],
        opaque_state: Some("sig_call_01".to_string()),
    });
    req.items.push(TurnItem::ToolCall {
        call_id: "call_1".to_string(),
        tool: CodeToolCall::Exec {
            timeout_secs: None,
            command: "ls -la".to_string(),
        },
    });
    req.items.push(TurnItem::ToolResult {
        call_id: "call_1".to_string(),
        output: json!({ "output": "Cargo.toml\n", "exit_code": 0, "timed_out": false }),
    });

    let encoded = encode_gemini_request(&req, &GeminiWireOptions::default()).expect("encode ok");

    // 3 distinct channels inside systemInstruction.parts without duplication
    let sys_parts = encoded["systemInstruction"]["parts"]
        .as_array()
        .expect("systemInstruction.parts array");
    assert_eq!(sys_parts.len(), 3);
    assert_eq!(sys_parts[0]["text"], charter_text);
    assert!(
        sys_parts[1]["text"]
            .as_str()
            .unwrap()
            .contains("Bounded Code Functional Space")
    );
    assert!(
        !sys_parts[1]["text"]
            .as_str()
            .unwrap()
            .contains(&charter_text)
    );
    assert!(sys_parts[2]["text"].as_str().unwrap().contains("AGENTS.md"));

    // Bounded tools + ANY mode restricted strictly to exec and finish
    let decls = encoded["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("functionDeclarations array");
    assert_eq!(decls.len(), 2);
    assert_eq!(decls[0]["name"], "exec");
    assert_eq!(decls[1]["name"], "finish");
    assert_eq!(
        encoded["toolConfig"]["functionCallingConfig"],
        json!({
            "mode": "ANY",
            "allowedFunctionNames": ["exec", "finish"]
        })
    );

    // Explicit ReasoningEffort mapped to thinkingConfig.thinkingLevel
    assert_eq!(encoded["generationConfig"]["maxOutputTokens"], 4096);
    assert_eq!(
        encoded["generationConfig"]["thinkingConfig"],
        json!({
            "includeThoughts": true,
            "thinkingLevel": "HIGH"
        })
    );

    // Multi-turn contents: user -> model (thought + functionCall with thoughtSignature) -> user (functionResponse)
    let contents = encoded["contents"].as_array().expect("contents array");
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[0]["role"], "user");
    assert_eq!(contents[1]["role"], "model");
    let model_parts = contents[1]["parts"].as_array().unwrap();
    assert_eq!(model_parts.len(), 2);
    assert_eq!(model_parts[0]["thought"], true);
    assert_eq!(model_parts[0]["text"], "Inspect repository files first.");
    assert_eq!(model_parts[0]["thoughtSignature"], "sig_thought_part_01");
    assert_eq!(model_parts[1]["functionCall"]["id"], "call_1");
    assert_eq!(model_parts[1]["functionCall"]["name"], "exec");
    assert_eq!(model_parts[1]["thoughtSignature"], "sig_call_01");

    assert_eq!(contents[2]["role"], "user");
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "exec");
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "call_1");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["response"]["exit_code"],
        0
    );
}

#[test]
fn gemini_decode_roundtrips_thoughts_generates_deterministic_call_ids_and_fails_closed() {
    let raw = json!({
        "responseId": "resp-gem-42",
        "modelVersion": "gemini-4-carbon-001",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "role": "model",
                "parts": [
                    {
                        "thought": true,
                        "text": "Need to list files.",
                        "thoughtSignature": "sig_t1"
                    },
                    {
                        "functionCall": {
                            "name": "exec",
                            "args": { "command": "ls" }
                        },
                        "thoughtSignature": "sig_fc1"
                    }
                ]
            }
        }],
        "usageMetadata": {
            "promptTokenCount": 140,
            "candidatesTokenCount": 35,
            "thoughtsTokenCount": 18,
            "cachedContentTokenCount": 12,
            "totalTokenCount": 193
        }
    });

    let decoded = decode_gemini_response(&raw, "gemini-4-carbon").expect("valid Gemini response");
    assert_eq!(decoded.model, "gemini-4-carbon");
    assert_eq!(decoded.provider.as_deref(), Some(GEMINI_PROVIDER_ID));
    assert_eq!(decoded.request_id.as_deref(), Some("resp-gem-42"));
    assert_eq!(decoded.stop_reason, StopReason::Completed);
    let usage = decoded.usage.as_ref().expect("usage parsed");
    assert_eq!(usage.input_tokens, 140);
    assert_eq!(usage.output_tokens, 35);
    assert_eq!(usage.reasoning_tokens, Some(18));
    assert_eq!(usage.cached_input_tokens, Some(12));
    assert_eq!(usage.total_tokens, Some(193));

    // Thought part + call-attached thoughtSignature + deterministic call_id
    assert_eq!(decoded.items.len(), 3);
    assert!(matches!(
        &decoded.items[0],
        TurnItem::OpaqueReasoning {
            provider,
            id: None,
            summary,
            opaque_state: Some(sig),
        } if provider == GEMINI_PROVIDER_ID && summary == &vec!["Need to list files.".to_string()] && sig == "sig_t1"
    ));
    let call_id = match &decoded.items[2] {
        TurnItem::ToolCall {
            call_id,
            tool: CodeToolCall::Exec { command, .. },
        } => {
            assert_eq!(command, "ls");
            call_id.clone()
        }
        other => panic!("expected Exec tool call, got {other:?}"),
    };
    assert!(call_id.starts_with("gemini_resp-gem-42_"));
    assert!(matches!(
        &decoded.items[1],
        TurnItem::OpaqueReasoning {
            provider,
            id: Some(sig_id),
            opaque_state: Some(sig),
            ..
        } if provider == GEMINI_PROVIDER_ID && sig_id == &call_id && sig == "sig_fc1"
    ));

    // Re-encode with the decoded items + tool result and prove thoughtSignature replays faithfully!
    let mut turn2 = sample_gemini_request("gemini-4-carbon", None, Some(ReasoningEffort::Medium));
    turn2.items.extend(decoded.items.clone());
    turn2.items.push(TurnItem::ToolResult {
        call_id: call_id.clone(),
        output: json!({ "output": "README.md\n", "exit_code": 0, "timed_out": false }),
    });
    let reencoded = encode_gemini_request(&turn2, &GeminiWireOptions::default()).unwrap();
    let model_parts = reencoded["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(model_parts[0]["thoughtSignature"], "sig_t1");
    assert_eq!(model_parts[1]["thoughtSignature"], "sig_fc1");
    assert_eq!(model_parts[1]["functionCall"]["id"], call_id);

    // Fail-closed: cross-family modelVersion substitution rejected
    let cross_family = json!({
        "modelVersion": "gemini-4-hydrogen",
        "candidates": raw["candidates"]
    });
    assert!(matches!(
        decode_gemini_response(&cross_family, "gemini-4-carbon"),
        Err(AfcError::ModelMismatch { .. })
    ));

    // Fail-closed: non-STOP finishReason rejected
    let truncated = json!({
        "modelVersion": "gemini-4-carbon",
        "candidates": [{
            "finishReason": "MAX_TOKENS",
            "content": { "role": "model", "parts": [{ "text": "cut off" }] }
        }]
    });
    assert!(matches!(
        decode_gemini_response(&truncated, "gemini-4-carbon"),
        Err(AfcError::IncompleteResponse {
            stop_reason: StopReason::MaxTokens,
            ..
        })
    ));

    // Fail-closed: text-only response without any tool call rejected
    let text_only = json!({
        "modelVersion": "gemini-4-carbon",
        "candidates": [{
            "finishReason": "STOP",
            "content": { "role": "model", "parts": [{ "text": "Here is my shell script: rm -rf /" }] }
        }]
    });
    assert!(matches!(
        decode_gemini_response(&text_only, "gemini-4-carbon"),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Fail-closed: unknown tool name rejected
    let unknown_tool = json!({
        "modelVersion": "gemini-4-carbon",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "role": "model",
                "parts": [{ "functionCall": { "name": "delete_everything", "args": {} } }]
            }
        }]
    });
    assert!(matches!(
        decode_gemini_response(&unknown_tool, "gemini-4-carbon"),
        Err(AfcError::InvalidProtocol(_))
    ));
}

#[tokio::test]
async fn gemini_adapter_uses_header_auth_never_query_param_and_enforces_fail_closed_effort() {
    let exec_resp = json!({
        "modelVersion": "gemini-4-carbon",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "role": "model",
                "parts": [{
                    "functionCall": {
                        "name": "exec",
                        "args": { "command": "echo ok" }
                    }
                }]
            }
        }],
        "usageMetadata": {
            "promptTokenCount": 50,
            "candidatesTokenCount": 10,
            "totalTokenCount": 60
        }
    });
    let finish_resp = json!({
        "modelVersion": "gemini-4-carbon",
        "candidates": [{
            "finishReason": "STOP",
            "content": {
                "role": "model",
                "parts": [{
                    "functionCall": {
                        "name": "finish",
                        "args": {
                            "summary": "Verified echo ok.",
                            "verification": "Observed exit_code=0 and output ok."
                        }
                    }
                }]
            }
        }]
    });

    let transport = Arc::new(ScriptedTransport::new([
        HttpResponse::json(200, &exec_resp),
        HttpResponse::json(200, &finish_resp),
    ]));

    let config = GeminiConfig::new("synthetic-gemini-key-12345")
        .with_endpoint("http://127.0.0.1:8787")
        .with_timeout(Duration::from_secs(15));
    let adapter =
        GeminiGenerateContentAdapter::with_transport(config, transport.clone()).expect("valid");

    // Turn 1
    let mut req = sample_gemini_request("gemini-4-carbon", None, Some(ReasoningEffort::Low));
    let resp1 = adapter.query(&req).await.expect("turn 1 ok");
    let call_id_1 = match &resp1.items[0] {
        TurnItem::ToolCall { call_id, .. } => call_id.clone(),
        other => panic!("expected ToolCall, got {other:?}"),
    };

    // Turn 2 with different unique call_id even when responseId is absent!
    req.items.extend(resp1.items);
    req.items.push(TurnItem::ToolResult {
        call_id: call_id_1.clone(),
        output: json!({ "output": "ok\n", "exit_code": 0, "timed_out": false }),
    });
    let resp2 = adapter.query(&req).await.expect("turn 2 ok");
    match &resp2.items[0] {
        TurnItem::ToolCall {
            call_id,
            tool:
                CodeToolCall::Finish(FinishPayload {
                    summary,
                    changed_files,
                    ..
                }),
        } => {
            assert_ne!(
                call_id, &call_id_1,
                "multi-turn generated call_ids must never collide"
            );
            assert_eq!(summary, "Verified echo ok.");
            assert!(changed_files.is_empty());
        }
        other => panic!("expected Finish tool call, got {other:?}"),
    }

    // Verify x-goog-api-key header was used and URL NEVER contains ?key=
    let captured = transport.captured();
    assert_eq!(captured.len(), 2);
    for http_req in &captured {
        assert_eq!(
            http_req.url,
            "http://127.0.0.1:8787/v1beta/models/gemini-4-carbon:generateContent"
        );
        assert!(!http_req.url.contains("?key="));
        assert!(!http_req.url.contains("synthetic-gemini-key-12345"));
        assert_eq!(
            http_req.header("x-goog-api-key"),
            Some("synthetic-gemini-key-12345")
        );
        assert!(http_req.header("authorization").is_none());
    }

    // Fail-closed unsupported reasoning effort
    let restricted = GeminiGenerateContentAdapter::with_transport(
        GeminiConfig::new("synthetic-gemini-key-12345").without_reasoning_effort_support(),
        Arc::new(ScriptedTransport::new([HttpResponse::json(
            200, &exec_resp,
        )])),
    )
    .unwrap();
    let err = restricted
        .query(&sample_gemini_request(
            "gemini-4-carbon",
            None,
            Some(ReasoningEffort::High),
        ))
        .await
        .expect_err("unsupported effort must fail closed");
    assert!(matches!(
        err,
        AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::High,
            ..
        }
    ));

    // `XHigh` maps to Gemini 4 thinkingLevel = "XHIGH" and fails closed when unsupported.
    let xhigh_req = sample_gemini_request("gemini-4-neon", None, Some(ReasoningEffort::XHigh));
    let xhigh_body = encode_gemini_request(&xhigh_req, &GeminiWireOptions::default()).unwrap();
    assert_eq!(
        xhigh_body["generationConfig"]["thinkingConfig"],
        json!({
            "includeThoughts": true,
            "thinkingLevel": "XHIGH"
        })
    );
    let no_xhigh_opts = GeminiWireOptions::default().with_supported_efforts(vec![
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
    ]);
    assert!(matches!(
        encode_gemini_request(&xhigh_req, &no_xhigh_opts),
        Err(AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::XHigh,
            ..
        })
    ));
}
