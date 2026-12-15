use afc_adapters::*;
use afc_core::{
    AfcError, ModelClient, PromptChannels, ReasoningEffort, Role, StopReason, TurnItem, TurnRequest,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
fn request() -> TurnRequest {
    TurnRequest {
        model: "claude-test".into(),
        channels: PromptChannels::new(Some("charter".into()), "protocol", Some("project".into())),
        items: vec![TurnItem::Text {
            role: Role::User,
            content: "task".into(),
        }],
        reasoning_effort: None,
        max_output_tokens: Some(100),
        tool_choice: None,
        metadata: BTreeMap::new(),
    }
}
fn response() -> Value {
    json!({"model":"claude-test-20251001","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"thought","signature":"signature"},{"type":"redacted_thinking","data":"opaque"},{"type":"text","text":"working"},{"type":"tool_use","id":"e1","name":"exec","input":{"command":"pwd"}}],"usage":{"input_tokens":20,"output_tokens":10,"cache_read_input_tokens":5}})
}
#[test]
fn channels_grouping_and_opaque_roundtrip() {
    let mut r = request();
    let decoded = decode_anthropic_response(&response(), &r.model).unwrap();
    assert_eq!(decoded.model, r.model);
    assert_eq!(decoded.usage.unwrap().cached_input_tokens, Some(5));
    r.items.extend(decoded.items);
    r.items.push(TurnItem::OpaqueReasoning {
        provider: "foreign".into(),
        id: None,
        summary: vec!["never replay".into()],
        opaque_state: Some("secret".into()),
    });
    r.items.push(TurnItem::ToolResult {
        call_id: "e1".into(),
        output: json!({"ok":true}),
    });
    r.items.push(TurnItem::Text {
        role: Role::User,
        content: "continue".into(),
    });
    let body = encode_anthropic_request(&r, &AnthropicWireOptions::default()).unwrap();
    assert_eq!(
        body["system"],
        json!([{"type":"text","text":"charter"},{"type":"text","text":"protocol"},{"type":"text","text":"project"}])
    );
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(body["messages"][1]["role"], "assistant");
    for i in 0..2 {
        assert_eq!(body["messages"][1]["content"][i], response()["content"][i]);
    }
    assert_eq!(
        body["messages"][1]["content"][3]["id"],
        body["messages"][2]["content"][0]["tool_use_id"]
    );
    assert_eq!(
        body["messages"][2]["content"][0]["content"],
        "{\"ok\":true}"
    );
    assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 2);
    assert!(!body.to_string().contains("never replay"));
    assert_eq!(body["tool_choice"], json!({"type":"any"}));
    assert!(body.get("thinking").is_none());
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    for (t, name) in tools.iter().zip(["exec", "finish"]) {
        assert_eq!(t["name"], name);
        assert_eq!(t["input_schema"]["additionalProperties"], false);
    }
}
#[test]
fn thinking_efforts_and_unsupported_fail_closed() {
    for (effort, budget) in [
        (ReasoningEffort::Low, 1024),
        (ReasoningEffort::Medium, 4096),
        (ReasoningEffort::High, 8192),
    ] {
        // Modern Claude models use adaptive thinking + output_config.effort.
        let mut r = request();
        r.reasoning_effort = Some(effort);
        let mut opts = AnthropicWireOptions::default();
        let b = encode_anthropic_request(&r, &opts).unwrap();
        assert_eq!(b["tool_choice"], json!({"type":"auto"}));
        assert_eq!(b["thinking"], json!({"type":"adaptive"}));
        assert_eq!(b["output_config"], json!({"effort": effort.as_str()}));

        // Legacy 4.5 models use explicit budget_tokens.
        let mut legacy = request();
        legacy.model = "claude-haiku-4-5-20251001".into();
        legacy.reasoning_effort = Some(effort);
        let lb = encode_anthropic_request(&legacy, &opts).unwrap();
        assert_eq!(lb["tool_choice"], json!({"type":"auto"}));
        assert_eq!(
            lb["thinking"],
            json!({"type":"enabled","budget_tokens":budget})
        );
        assert!(lb["max_tokens"].as_u64().unwrap() > budget);

        opts.supported_efforts.clear();
        assert!(matches!(
            encode_anthropic_request(&r, &opts),
            Err(AfcError::UnsupportedReasoningEffort { .. })
        ));
    }

    // `xhigh` uses adaptive thinking + output_config.effort on 4.7+ and 5.x models.
    for model in ["claude-opus-4-7", "claude-sonnet-5-5", "claude-opus-5-5"] {
        let mut r = request();
        r.model = model.into();
        r.reasoning_effort = Some(ReasoningEffort::XHigh);
        let b = encode_anthropic_request(&r, &AnthropicWireOptions::default()).unwrap();
        assert_eq!(b["thinking"], json!({"type": "adaptive"}));
        assert_eq!(b["output_config"], json!({"effort": "xhigh"}));
    }

    // Pre-4.7 models (4.6 adaptive and legacy budget_tokens models) reject `xhigh` fail-closed.
    for model in [
        "claude-opus-4-6",
        "claude-sonnet-4-6-20260201",
        "claude-haiku-4-5-20251001",
        "claude-3-7-sonnet-latest",
    ] {
        let mut r = request();
        r.model = model.into();
        r.reasoning_effort = Some(ReasoningEffort::XHigh);
        assert!(
            matches!(
                encode_anthropic_request(&r, &AnthropicWireOptions::default()),
                Err(AfcError::UnsupportedReasoningEffort {
                    effort: ReasoningEffort::XHigh,
                    ..
                })
            ),
            "expected pre-4.7 model '{model}' to reject xhigh"
        );
    }

    // 4.6 models continue to support Low..High with adaptive thinking.
    let mut r46 = request();
    r46.model = "claude-sonnet-4-6".into();
    r46.reasoning_effort = Some(ReasoningEffort::High);
    let b46 = encode_anthropic_request(&r46, &AnthropicWireOptions::default()).unwrap();
    assert_eq!(b46["thinking"], json!({"type": "adaptive"}));
    assert_eq!(b46["output_config"], json!({"effort": "high"}));
}
#[test]
fn decoder_failures() {
    let mut v = response();
    v["model"] = json!("other-family");
    assert!(matches!(
        decode_anthropic_response(&v, "claude-test"),
        Err(AfcError::ModelMismatch { .. })
    ));
    let opts = AnthropicWireOptions {
        strict_model_version: true,
        ..Default::default()
    };
    assert!(matches!(
        decode_anthropic_response_with_options(&response(), "claude-test", &opts),
        Err(AfcError::ModelMismatch { .. })
    ));
    v = response();
    v["stop_reason"] = json!("max_tokens");
    assert!(matches!(
        decode_anthropic_response(&v, "claude-test"),
        Err(AfcError::IncompleteResponse {
            stop_reason: StopReason::MaxTokens,
            ..
        })
    ));
    for content in [
        json!([]),
        json!([{"type":"text","text":"done"}]),
        json!([{"type":"tool_use","id":"x","name":"shell","input":{}}]),
        json!([{"type":"tool_use","id":"x","name":"exec","input":{"command":"pwd","extra":true}}]),
    ] {
        v = response();
        v["content"] = content;
        assert!(matches!(
            decode_anthropic_response(&v, "claude-test"),
            Err(AfcError::InvalidProtocol(_))
        ));
    }
    v = response();
    v["stop_reason"] = json!("end_turn");
    assert!(matches!(
        decode_anthropic_response(&v, "claude-test"),
        Err(AfcError::InvalidProtocol(_))
    ));
}
struct Transport {
    requests: Mutex<Vec<HttpRequest>>,
    status: u16,
}
impl HttpTransport for Transport {
    fn send(&self, r: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        self.requests.lock().unwrap().push(r);
        Box::pin(async { Ok(HttpResponse::json(self.status, &response())) })
    }
}
#[tokio::test]
async fn authentication_and_http_classification() {
    for status in [200, 401, 403, 408, 429, 500, 529, 400] {
        let t = Arc::new(Transport {
            requests: Mutex::new(vec![]),
            status,
        });
        let config = AnthropicConfig::new("synthetic-anthropic-credential");
        let a = AnthropicMessagesAdapter::with_transport(config, t.clone()).unwrap();
        let result = a.query(&request()).await;
        match status {
            200 => assert!(result.is_ok()),
            401 | 403 => assert!(matches!(result, Err(AfcError::Unauthorized(_)))),
            400 => assert!(matches!(
                result,
                Err(AfcError::Transport {
                    retryable: false,
                    ..
                })
            )),
            _ => assert!(matches!(
                result,
                Err(AfcError::Transport {
                    retryable: true,
                    ..
                })
            )),
        }
        let requests = t.requests.lock().unwrap();
        assert_eq!(
            requests[0].header("x-api-key"),
            Some("synthetic-anthropic-credential")
        );
        assert_eq!(
            requests[0].header("anthropic-version"),
            Some(DEFAULT_ANTHROPIC_VERSION)
        );
        assert!(requests[0].header("authorization").is_none());
        assert_eq!(requests[0].url, DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT);
    }
}
#[test]
fn endpoint_policy() {
    let p = EndpointPolicy::anthropic_official();
    for url in [
        DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT,
        "http://localhost:8080/v1/messages",
        "https://127.0.0.1/v1/messages",
        "http://[::1]/v1/messages",
    ] {
        assert!(p.validate(url).is_ok());
    }
    for url in [
        "https://api.anthropic.com/v1/messages?key=x",
        "https://api.anthropic.com/v1/messages#x",
        "https://user:pass@api.anthropic.com/v1/messages",
        "http://api.anthropic.com/v1/messages",
        "https://evil.example/v1/messages",
        "http://localhost/v1/other",
    ] {
        assert!(p.validate(url).is_err());
    }
}

#[test]
fn decodes_end_turn_text_only_with_thinking_and_rejects_mismatches() {
    let text_only = json!({
        "id": "msg_end_turn",
        "model": "claude-test-20251001",
        "stop_reason": "end_turn",
        "content": [
            {"type": "thinking", "thinking": "", "signature": "sig_123"},
            {"type": "text", "text": "Plain review prose without finish tool."}
        ],
        "usage": {"input_tokens": 42, "output_tokens": 11, "cache_read_input_tokens": 3}
    });
    let decoded = decode_anthropic_response(&text_only, "claude-test").unwrap();
    assert_eq!(decoded.stop_reason, StopReason::Completed);
    assert_eq!(decoded.model, "claude-test");
    assert_eq!(decoded.usage.as_ref().unwrap().input_tokens, 42);
    assert_eq!(decoded.usage.as_ref().unwrap().output_tokens, 11);
    assert_eq!(decoded.items.len(), 2);
    assert!(matches!(
        &decoded.items[0],
        TurnItem::OpaqueReasoning { provider, .. } if provider == ANTHROPIC_PROVIDER_ID
    ));
    assert!(matches!(
        &decoded.items[1],
        TurnItem::AssistantText { text, .. } if text.contains("Plain review prose")
    ));

    // Contradiction: stop_reason="tool_use" with no tool_use block fails closed.
    let mut bad_tool_use = text_only.clone();
    bad_tool_use["stop_reason"] = json!("tool_use");
    assert!(matches!(
        decode_anthropic_response(&bad_tool_use, "claude-test"),
        Err(AfcError::InvalidProtocol(_))
    ));

    // Refusal maps to IncompleteResponse(Refusal).
    let mut refusal = text_only;
    refusal["stop_reason"] = json!("refusal");
    assert!(matches!(
        decode_anthropic_response(&refusal, "claude-test"),
        Err(AfcError::IncompleteResponse {
            stop_reason: StopReason::Refusal,
            ..
        })
    ));
}
