use std::sync::{Arc, Mutex};

use afc_adapters::{
    BoxFuture, HttpRequest, HttpResponse, HttpTransport, LocalAdapter, LocalConfig, LocalRuntime,
    TransportError, WireTrace, decode_lmstudio_response, encode_lmstudio_request,
};
use afc_core::{
    AfcError, CodeToolCall, ModelClient, PromptChannels, ReasoningEffort, Role, SecretRedactor,
    StopReason, ToolChoicePolicy, TurnItem, TurnRequest,
};
use serde_json::{Value, json};

const MODEL: &str = "example/local-coder-high";

fn request() -> TurnRequest {
    TurnRequest {
        model: MODEL.into(),
        channels: PromptChannels::new(Some("charter".into()), "protocol", Some("project".into())),
        items: vec![TurnItem::Text {
            role: Role::User,
            content: "inspect files".into(),
        }],
        max_output_tokens: Some(512),
        reasoning_effort: None,
        tool_choice: None,
        metadata: Default::default(),
    }
}

fn response() -> Value {
    json!({
        "id": "response-local-1", "model": MODEL, "status": "completed",
        "output": [{"type": "function_call", "call_id": "finish-1", "name": "finish",
            "arguments": "{\"summary\":\"Inspected files\",\"verification\":\"Listed files\",\"changed_files\":[]}"}],
        "usage": {"input_tokens": 50, "output_tokens": 25, "total_tokens": 75}
    })
}

struct Transport {
    requests: Mutex<Vec<HttpRequest>>,
    response: HttpResponse,
}

impl Transport {
    fn new(raw: &Value) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(vec![]),
            response: HttpResponse::json(200, raw),
        })
    }
}

impl HttpTransport for Transport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            Ok(self.response.clone())
        })
    }
}

#[test]
fn local_wire_preserves_channels_model_and_required_tools_without_openai_reasoning() {
    let mut req = request();
    let wire = encode_lmstudio_request(&req, 1024).unwrap();
    assert_eq!(wire["model"], MODEL);
    assert_eq!(wire["instructions"], "charter");
    assert_eq!(wire["input"][0]["role"], "developer");
    assert_eq!(wire["input"][0]["content"], "protocol");
    assert_eq!(wire["input"][1]["role"], "developer");
    assert_eq!(wire["input"][1]["content"], "project");
    assert_eq!(wire["tools"][0]["name"], "exec");
    assert_eq!(wire["tools"][1]["name"], "finish");
    assert_eq!(wire["tool_choice"], "required");
    assert_eq!(wire["max_output_tokens"], 512);
    assert!(wire.get("reasoning").is_none());
    assert!(wire.get("include").is_none());
    req.items.push(TurnItem::OpaqueReasoning {
        provider: "openai".into(),
        id: Some("foreign-state".into()),
        summary: vec![],
        opaque_state: Some("foreign-encrypted-state".into()),
    });
    let wire = encode_lmstudio_request(&req, 1024).unwrap();
    assert!(!wire.to_string().contains("foreign-encrypted-state"));
    assert!(
        !wire["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["type"] == "reasoning")
    );
    req.reasoning_effort = Some(ReasoningEffort::High);
    assert!(matches!(
        encode_lmstudio_request(&req, 1024),
        Err(AfcError::UnsupportedReasoningEffort { .. })
    ));
    req.reasoning_effort = Some(ReasoningEffort::XHigh);
    assert!(matches!(
        encode_lmstudio_request(&req, 1024),
        Err(AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::XHigh,
            ..
        })
    ));
}

#[test]
fn finish_only_requires_the_single_finish_tool_with_a_string_choice() {
    let mut req = request();
    req.tool_choice = Some(ToolChoicePolicy::Any);
    let normal = encode_lmstudio_request(&req, 1024).unwrap();
    assert_eq!(normal["tool_choice"], "required");
    assert_eq!(normal["tools"][0]["name"], "exec");
    assert_eq!(normal["tools"][1]["name"], "finish");

    req.items.push(TurnItem::ToolCall {
        call_id: "exec-1".into(),
        tool: CodeToolCall::Exec {
            command: "cat probe.txt".into(),
            timeout_secs: None,
        },
    });
    let observation = json!({"exit_code": 0, "output": "probe"});
    req.items.push(TurnItem::ToolResult {
        call_id: "exec-1".into(),
        output: observation.clone(),
    });
    req.tool_choice = Some(ToolChoicePolicy::FinishOnly);
    let last = encode_lmstudio_request(&req, 1024).unwrap();
    assert_eq!(last["tool_choice"], "required");
    assert_eq!(last["tools"], json!([normal["tools"][1]]));
    assert_eq!(last["parallel_tool_calls"], false);
    let history = last["input"].as_array().unwrap();
    assert_eq!(history[history.len() - 2]["name"], "exec");
    let result = history.last().unwrap();
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], "exec-1");
    let output: Value = serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
    assert_eq!(output, observation);
}

#[test]
fn endpoint_selection_is_explicit_and_rejects_remote_plaintext_and_bad_paths() {
    for endpoint in [
        "http://localhost:1234/v1/responses",
        "http://127.0.0.1:9000/v1/responses",
        "https://studio.example.test/v1/responses",
    ] {
        assert!(
            LocalAdapter::with_transport(
                LocalConfig {
                    endpoint: endpoint.into(),
                    ..LocalConfig::new(LocalRuntime::LmStudio)
                },
                Transport::new(&response())
            )
            .is_ok()
        );
    }
    for endpoint in [
        "http://100.100.10.20:1234/v1/responses",
        "http://studio.example.test/v1/responses",
        "https://studio.example.test/v1/chat/completions",
        "https://user:pass@studio.example.test/v1/responses",
        "https://studio.example.test/v1/responses?token=secret",
        "https://studio.example.test/v1/responses#fragment",
    ] {
        assert!(
            LocalAdapter::with_transport(
                LocalConfig {
                    endpoint: endpoint.into(),
                    ..LocalConfig::new(LocalRuntime::LmStudio)
                },
                Transport::new(&response())
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn local_auth_is_optional_and_only_sends_the_explicit_token() {
    for token in [None, Some("synthetic-local-token".to_string())] {
        let transport = Transport::new(&response());
        let adapter = LocalAdapter::with_transport(
            LocalConfig {
                api_token: token.clone(),
                ..LocalConfig::new(LocalRuntime::LmStudio)
            },
            transport.clone(),
        )
        .unwrap();
        let result = adapter.query(&request()).await.unwrap();
        assert_eq!(result.provider.as_deref(), Some("lmstudio"));
        let requests = transport.requests.lock().unwrap();
        let auth = requests[0].header("authorization");
        match token {
            None => assert!(auth.is_none()),
            Some(token) => assert!(auth == Some(format!("Bearer {token}").as_str())),
        }
    }
}

#[test]
fn malformed_incomplete_and_mismatched_responses_retain_usage_without_actions() {
    let mut cases = Vec::new();
    let mut raw = response();
    raw["output"][0]["arguments"] = json!("not json");
    cases.push((raw, "invalid_protocol"));
    let mut raw = response();
    raw["model"] = json!("different-model");
    cases.push((raw, "model_mismatch"));
    let mut raw = response();
    raw["status"] = json!("incomplete");
    raw["incomplete_details"] = json!({"reason": "max_output_tokens"});
    cases.push((raw, "incomplete_response"));
    let mut raw = response();
    raw["output"] = json!([{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "```sh\ntouch never\n```"}]}]);
    cases.push((raw, "invalid_protocol"));
    let mut raw = response();
    raw["output"].as_array_mut().unwrap().push(json!({"type": "function_call", "call_id": "exec-1", "name": "exec", "arguments": "{\"command\":\"touch never\"}"}));
    cases.push((raw, "invalid_protocol"));
    let mut raw = response();
    raw["output"][0]["name"] = json!("shell");
    cases.push((raw, "invalid_protocol"));
    for (raw, code) in cases {
        let err = decode_lmstudio_response(&raw, MODEL).unwrap_err();
        assert_eq!(err.error_code(), code);
        assert!(!err.is_retryable());
        let AfcError::RejectedResponse { response, .. } = err else {
            panic!("receipt missing")
        };
        assert_eq!(response.usage.unwrap().total_tokens, Some(75));
        assert!(response.items.is_empty());
        if code == "incomplete_response" {
            assert_eq!(response.stop_reason, StopReason::MaxTokens);
        }
    }
}

#[tokio::test]
async fn opt_in_wire_trace_retains_rejected_payload_and_redacts_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.wire.jsonl");
    let secret = "synthetic-local-secret-7139";
    let trace = Arc::new(WireTrace::create(&path, "run-1", SecretRedactor::new()).unwrap());
    assert!(WireTrace::create(&path, "run-2", SecretRedactor::new()).is_err());
    let mut raw = response();
    raw["output"][0]["arguments"] = json!(format!("invalid arguments with {secret}"));
    let adapter = LocalAdapter::with_transport(
        LocalConfig {
            api_token: Some(secret.into()),
            ..LocalConfig::new(LocalRuntime::LmStudio)
        },
        Transport::new(&raw),
    )
    .unwrap()
    .with_trace(trace);
    let mut req = request();
    req.channels.project_context = Some(format!("sensitive token {secret}"));
    assert!(adapter.query(&req).await.is_err());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains(secret),
        "active secret escaped trace redaction"
    );
    assert!(!text.contains("Authorization"));
    let records: Vec<Value> = text
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|r| r["run_id"] == "run-1" && r["attempt_id"] == records[0]["attempt_id"])
    );
    assert_eq!(
        records[1]["data"]["body"]["output"][0]["arguments"],
        "invalid arguments with [REDACTED]"
    );
    assert_eq!(records[2]["data"]["error_code"], "invalid_protocol");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn responses_validate_before_filtering_and_identify_the_selected_runtime() {
    let mut req = request();
    req.items.push(TurnItem::OpaqueReasoning {
        provider: String::new(),
        id: None,
        summary: vec![],
        opaque_state: None,
    });
    assert!(encode_lmstudio_request(&req, 1024).is_err());

    let mut raw = response();
    raw["output"][0]["arguments"] = json!(r#"["done","tested",[]]"#);
    assert!(decode_lmstudio_response(&raw, MODEL).is_err());
    raw["output"] = json!([]);
    let err = decode_lmstudio_response(&raw, MODEL).unwrap_err();
    assert!(err.to_string().contains("LM Studio Responses"));
    assert!(!err.to_string().contains("OpenAI"));
}

#[test]
fn local_endpoints_cannot_cross_wire_protocols() {
    for (runtime, other) in [
        (LocalRuntime::LmStudio, LocalRuntime::Ollama),
        (LocalRuntime::Ollama, LocalRuntime::LmStudio),
    ] {
        let mut config = LocalConfig::new(runtime);
        let transport = Transport::new(&response());
        assert!(LocalAdapter::with_transport(config.clone(), transport.clone()).is_ok());
        config.endpoint = other.default_endpoint().into();
        assert!(LocalAdapter::with_transport(config, transport).is_err());
    }
}
