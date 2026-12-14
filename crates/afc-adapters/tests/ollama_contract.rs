use afc_adapters::{decode_ollama_response, encode_ollama_request};
use afc_core::{
    AfcError, CodeToolCall, PromptChannels, ReasoningEffort, Role, ToolChoicePolicy, TurnItem,
    TurnRequest,
};
use serde_json::json;
use std::collections::BTreeMap;

fn request() -> TurnRequest {
    TurnRequest {
        model: "local-model".into(),
        channels: PromptChannels::new(Some("charter".into()), "protocol", Some("project".into())),
        items: vec![TurnItem::Text {
            role: Role::User,
            content: "work".into(),
        }],
        max_output_tokens: None,
        reasoning_effort: None,
        tool_choice: None,
        metadata: BTreeMap::new(),
    }
}

fn response() -> serde_json::Value {
    json!({
        "model": "local-model", "done": true, "done_reason": "stop",
        "message": {
            "role": "assistant", "content": "",
            "tool_calls": [{"function": {"name": "exec", "arguments": {"command": "pwd"}}}]
        },
        "prompt_eval_count": 10, "eval_count": 5
    })
}

#[test]
fn native_encoding_preserves_channels_and_limits_tools() {
    let mut req = request();
    req.tool_choice = Some(ToolChoicePolicy::FinishOnly);
    let wire = encode_ollama_request(&req, 20).unwrap();
    assert_eq!(
        wire["messages"][0],
        json!({"role":"system","content":"charter"})
    );
    assert_eq!(wire["messages"][1]["content"], "protocol");
    assert_eq!(wire["messages"][2]["content"], "project");
    assert_eq!(wire["stream"], false);
    assert_eq!(wire["options"]["num_predict"], 20);
    assert_eq!(wire["tools"].as_array().unwrap().len(), 1);
    assert_eq!(wire["tools"][0]["function"]["name"], "finish");
    req.reasoning_effort = Some(ReasoningEffort::High);
    assert!(matches!(
        encode_ollama_request(&req, 20),
        Err(AfcError::UnsupportedReasoningEffort { .. })
    ));
    req.reasoning_effort = Some(ReasoningEffort::XHigh);
    assert!(matches!(
        encode_ollama_request(&req, 20),
        Err(AfcError::UnsupportedReasoningEffort {
            effort: ReasoningEffort::XHigh,
            ..
        })
    ));
}

#[test]
fn decode_and_replay_tool_results() {
    let decoded = decode_ollama_response(&response(), "local-model").unwrap();
    assert_eq!(decoded.usage.unwrap().effective_total(), 15);
    let call = decoded.items.into_iter().next().unwrap();
    let call_id = match &call {
        TurnItem::ToolCall {
            call_id,
            tool: CodeToolCall::Exec { .. },
        } => call_id.clone(),
        _ => panic!("expected exec"),
    };
    let mut req = request();
    req.items.push(call);
    req.items.push(TurnItem::ToolResult {
        call_id,
        output: json!({"stdout":"ok"}),
    });
    let wire = encode_ollama_request(&req, 20).unwrap();
    assert_eq!(wire["messages"][5]["tool_name"], "exec");
    assert_eq!(wire["messages"][5]["content"], "{\"stdout\":\"ok\"}");
}

#[test]
fn rejects_bad_or_incomplete_responses() {
    let mut bad = response();
    bad["model"] = json!("other");
    assert_eq!(
        decode_ollama_response(&bad, "local-model")
            .unwrap_err()
            .error_code(),
        "model_mismatch"
    );
    let mut bad = response();
    bad["done_reason"] = json!("length");
    assert_eq!(
        decode_ollama_response(&bad, "local-model")
            .unwrap_err()
            .error_code(),
        "incomplete_response"
    );
    let mut bad = response();
    bad["message"]["tool_calls"] = json!([]);
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad["message"]["tool_calls"][0]["function"]["name"] = json!("other");
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad["message"]["tool_calls"][0]["function"]["arguments"]["extra"] = json!(true);
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad["message"]["tool_calls"] = json!([{"function":{"name":"finish","arguments":{"summary":"done","verification":"tested"}}},{"function":{"name":"exec","arguments":{"command":"pwd"}}}]);
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad["message"]["tool_calls"][0]["function"]["arguments"] = json!(["pwd"]);
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad["error"] = json!("failed");
    assert!(decode_ollama_response(&bad, "local-model").is_err());
    let mut bad = response();
    bad.as_object_mut().unwrap().remove("model");
    assert!(decode_ollama_response(&bad, "<missing>").is_err());
}

#[test]
fn replay_keeps_native_state_and_calls_in_the_same_message() {
    let mut raw = response();
    raw["message"]["thinking"] = json!("native-state");
    raw["message"]["content"] = json!("checking");
    let decoded = decode_ollama_response(&raw, "local-model").unwrap();
    let mut req = request();
    let TurnItem::ToolCall { call_id, .. } = decoded.items.last().unwrap() else {
        panic!("expected exec")
    };
    let call_id = call_id.clone();
    req.items.extend(decoded.items);
    req.items.push(TurnItem::ToolResult {
        call_id,
        output: json!({"stdout": "ok"}),
    });
    req.items.push(TurnItem::OpaqueReasoning {
        provider: "openai".into(),
        id: None,
        summary: vec![],
        opaque_state: Some("foreign-state".into()),
    });
    let wire = encode_ollama_request(&req, 20).unwrap();
    let assistant = &wire["messages"][4];
    assert_eq!(assistant["content"], "checking");
    assert_eq!(assistant["thinking"], "native-state");
    assert_eq!(
        assistant["tool_calls"][0]["function"],
        raw["message"]["tool_calls"][0]["function"]
    );
    assert_eq!(wire["messages"][5]["role"], "tool");
    assert!(!wire.to_string().contains("foreign-state"));
    let lm = afc_adapters::encode_lmstudio_request(&req, 20).unwrap();
    assert!(!lm.to_string().contains("native-state"));
}
