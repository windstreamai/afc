use afc_adapters::{
    AnthropicWireOptions, GeminiWireOptions, OpenAiWireOptions, decode_anthropic_response,
    decode_gemini_response, decode_responses_response, encode_anthropic_request,
    encode_gemini_request, encode_responses_request,
};
use afc_core::{CodeToolCall, PromptChannels, Role, TurnItem, TurnRequest};
use serde_json::{Value, json};

#[test]
fn timeout_schemas_and_roundtrips_all_providers() {
    for provider in ["openai", "gemini", "anthropic"] {
        for timeout in [
            None,
            Some(Value::Null),
            Some(json!(300)),
            Some(json!(0)),
            Some(json!(-1)),
            Some(json!(1.5)),
            Some(json!("300")),
            Some(json!(true)),
            Some(json!([])),
        ] {
            let mut args = json!({"command": "pwd"});
            if let Some(value) = &timeout {
                args["timeout_secs"] = value.clone();
            }
            let valid = timeout
                .as_ref()
                .is_none_or(|v| v.is_null() || v == &json!(300));
            let decoded = match provider {
                "openai" => decode_responses_response(
                    &json!({"model":"test", "status":"completed", "output":[{"type":"function_call", "call_id":"e1", "name":"exec", "arguments":args.to_string()}]}),
                    "test",
                ),
                "gemini" => decode_gemini_response(
                    &json!({"modelVersion":"test", "candidates":[{"finishReason":"STOP", "content":{"role":"model", "parts":[{"functionCall":{"name":"exec", "args":args}}]}}]}),
                    "test",
                ),
                _ => decode_anthropic_response(
                    &json!({"model":"test", "stop_reason":"tool_use", "content":[{"type":"tool_use", "id":"e1", "name":"exec", "input":args}]}),
                    "test",
                ),
            };
            if !valid {
                assert!(decoded.is_err(), "{provider}: {timeout:?}");
                continue;
            }
            let decoded = decoded.unwrap();
            let (call_id, tool) = decoded
                .items
                .iter()
                .find_map(|item| match item {
                    TurnItem::ToolCall { call_id, tool } => Some((call_id.clone(), tool)),
                    _ => None,
                })
                .unwrap();
            let expected = if timeout == Some(json!(300)) {
                Some(300)
            } else {
                None
            };
            assert_eq!(
                tool,
                &CodeToolCall::Exec {
                    command: "pwd".into(),
                    timeout_secs: expected
                }
            );
            let mut request = TurnRequest {
                model: "test".into(),
                channels: PromptChannels::without_charter("protocol", None),
                items: vec![TurnItem::Text {
                    role: Role::User,
                    content: "task".into(),
                }],
                max_output_tokens: Some(100),
                reasoning_effort: None,
                tool_choice: None,
                metadata: Default::default(),
            };
            request.items.extend(decoded.items);
            request.items.push(TurnItem::ToolResult {call_id, output: json!({"output":"ok", "exit_code":0, "timed_out":false, "meter":{"step":1}})});
            let body = match provider {
                "openai" => {
                    encode_responses_request(&request, &OpenAiWireOptions::default()).unwrap()
                }
                "gemini" => encode_gemini_request(&request, &GeminiWireOptions::default()).unwrap(),
                _ => encode_anthropic_request(&request, &AnthropicWireOptions::default()).unwrap(),
            };
            let (schema, replay) = match provider {
                "openai" => {
                    let call = body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|v| v["type"] == "function_call")
                        .unwrap();
                    (
                        body["tools"][0]["parameters"].clone(),
                        serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(),
                    )
                }
                "gemini" => (
                    body["tools"][0]["functionDeclarations"][0]["parameters"].clone(),
                    body["contents"][1]["parts"][0]["functionCall"]["args"].clone(),
                ),
                _ => (
                    body["tools"][0]["input_schema"].clone(),
                    body["messages"][1]["content"][0]["input"].clone(),
                ),
            };
            assert_eq!(replay["command"], "pwd");
            assert_eq!(replay["timeout_secs"], json!(expected));
            if provider == "openai" {
                assert_eq!(schema["required"], json!(["command", "timeout_secs"]));
                assert_eq!(
                    schema["properties"]["timeout_secs"]["type"],
                    json!(["integer", "null"])
                );
                assert_eq!(schema["additionalProperties"], false);
                assert!(replay.get("timeout_secs").is_some());
            } else {
                assert_eq!(schema["required"], json!(["command"]));
                assert_eq!(
                    schema["properties"]["timeout_secs"]["type"],
                    if provider == "gemini" {
                        "INTEGER"
                    } else {
                        "integer"
                    }
                );
                if provider == "anthropic" {
                    assert_eq!(schema["properties"]["timeout_secs"]["minimum"], 1);
                }
                if expected.is_none() {
                    assert!(replay.get("timeout_secs").is_none());
                }
            }
        }
    }
}

#[test]
fn fixture_preserves_optional_timeout() {
    for (turn, timeout_secs) in [
        (afc_adapters::FixtureTurn::exec("e1", "pwd"), None),
        (
            afc_adapters::FixtureTurn::exec_with_timeout("e1", "pwd", 300),
            Some(300),
        ),
    ] {
        let afc_adapters::FixtureTurn::Response(response) = turn else {
            panic!("expected response")
        };
        assert!(
            matches!(&response.items[0], TurnItem::ToolCall { tool: CodeToolCall::Exec { timeout_secs: actual, .. }, .. } if *actual == timeout_secs)
        );
    }
}
