//! Native Ollama `/api/chat` wire translation.

use std::collections::HashMap;

use afc_core::{
    AfcError, AfcResult, Role, StopReason, TokenUsage, ToolChoicePolicy, TurnItem, TurnRequest,
    TurnResponse, exec_tool_json_schema, finish_tool_json_schema, parse_turn_output,
    validate_turn_request,
};
use serde_json::{Value, json};

use crate::local::{LocalRuntime, rejected_response};

/// Provider identifier for native Ollama chat.
pub const OLLAMA_PROVIDER_ID: &str = "ollama";

/// Encode a non-streaming native Ollama chat request.
pub fn encode_ollama_request(request: &TurnRequest, max_output_tokens: u32) -> AfcResult<Value> {
    validate_turn_request(request)?;
    LocalRuntime::Ollama.validate_effort(request.reasoning_effort)?;
    let limit = request.max_output_tokens.unwrap_or(max_output_tokens);
    if limit == 0 {
        return Err(AfcError::InvalidProtocol(
            "max_output_tokens must be greater than 0".into(),
        ));
    }
    let mut messages = Vec::new();
    if let Some(charter) = &request.channels.charter {
        messages.push(json!({"role":"system","content":charter}));
    }
    messages.push(json!({"role":"system","content":request.channels.protocol}));
    if let Some(context) = &request.channels.project_context {
        messages.push(json!({"role":"system","content":context}));
    }
    let mut names = HashMap::new();
    for item in &request.items {
        match item {
            TurnItem::Text { role, content } => {
                let role = match role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::System => {
                        return Err(AfcError::InvalidProtocol(
                            "use PromptChannels for system instructions".into(),
                        ));
                    }
                };
                messages.push(json!({"role": role, "content": content}));
            }
            TurnItem::AssistantText { text, .. } => {
                messages.push(json!({"role": "assistant", "content": text}));
            }
            TurnItem::ToolCall { call_id, tool } => {
                // Native chat ties results to tool names. Keep the AFC IDs off the wire.
                names.insert(call_id, tool.tool_name());
                let call = json!({"type": "function", "function": tool});
                let assistant = assistant_message(&mut messages);
                if assistant.get("tool_calls").is_none() {
                    assistant["tool_calls"] = json!([]);
                }
                assistant["tool_calls"]
                    .as_array_mut()
                    .expect("tool calls array")
                    .push(call);
            }
            TurnItem::ToolResult { call_id, output } => {
                let name = names.get(call_id).ok_or_else(|| {
                    AfcError::InvalidProtocol("tool result has no matching call".into())
                })?;
                messages.push(
                    json!({"role": "tool", "tool_name": name, "content": output.to_string()}),
                );
            }
            TurnItem::OpaqueReasoning {
                provider,
                opaque_state: Some(state),
                ..
            } if provider == OLLAMA_PROVIDER_ID => {
                assistant_message(&mut messages)["thinking"] = json!(state);
            }
            TurnItem::OpaqueReasoning { .. } => {}
        }
    }

    // Native chat has no required tool_choice. Restrict the advertised set on the
    // last step and let the runner independently enforce FinishOnly.
    let mut tools = Vec::new();
    if request.tool_choice != Some(ToolChoicePolicy::FinishOnly) {
        let mut exec = exec_tool_json_schema();
        exec["parameters"]["required"] = json!(["command"]);
        exec["parameters"]["properties"]["timeout_secs"] = json!({"type": "integer", "minimum": 1});
        tools.push(function_schema(exec));
    }
    let mut finish = finish_tool_json_schema();
    finish["parameters"]["required"] = json!(["summary", "verification"]);
    tools.push(function_schema(finish));
    Ok(json!({
        "model": request.model,
        "messages": messages,
        "stream": false,
        "options": {"num_predict": limit},
        "tools": tools,
    }))
}

// Ollama expects content, thinking and all calls from a turn in one message.
fn assistant_message(messages: &mut Vec<Value>) -> &mut Value {
    if !messages.last().is_some_and(|m| m["role"] == "assistant") {
        messages.push(json!({"role": "assistant", "content": ""}));
    }
    messages.last_mut().expect("assistant message")
}

fn function_schema(schema: Value) -> Value {
    json!({"type": "function", "function": {
        "name": schema["name"],
        "description": schema["description"],
        "parameters": schema["parameters"],
    }})
}

/// Decode native chat while retaining usage on rejected turns.
pub fn decode_ollama_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    decode_chat_response(raw, expected_model)
        .map_err(|err| rejected_response(LocalRuntime::Ollama, raw, err))
}

/// Decode and validate a native Ollama response, including its exact model identity.
fn decode_chat_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    let model = crate::wire::confirmed_model(raw, expected_model)?;
    if raw.get("error").is_some() {
        return Err(AfcError::InvalidProtocol(
            "Ollama response contains an error".into(),
        ));
    }
    let reason = raw
        .get("done_reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if raw.get("done").and_then(Value::as_bool) != Some(true) || reason != "stop" {
        return Err(AfcError::IncompleteResponse {
            stop_reason: if reason == "length" {
                StopReason::MaxTokens
            } else {
                StopReason::Incomplete
            },
            message: format!("Ollama response was not complete (done_reason: {reason})"),
        });
    }
    let message = raw
        .get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| AfcError::InvalidProtocol("Ollama response missing message".into()))?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return Err(AfcError::InvalidProtocol(
            "Ollama response message must be assistant".into(),
        ));
    }
    let mut items = Vec::new();
    if let Some(content) = message.get("content") {
        let content = content
            .as_str()
            .ok_or_else(|| AfcError::InvalidProtocol("Ollama content must be a string".into()))?;
        if !content.is_empty() {
            items.push(TurnItem::AssistantText {
                text: content.into(),
                phase: None,
            });
        }
    }
    if let Some(thinking) = message.get("thinking") {
        let state = thinking
            .as_str()
            .ok_or_else(|| AfcError::InvalidProtocol("Ollama thinking must be a string".into()))?;
        if !state.is_empty() {
            items.push(TurnItem::OpaqueReasoning {
                provider: OLLAMA_PROVIDER_ID.into(),
                id: None,
                summary: vec![],
                opaque_state: Some(state.into()),
            });
        }
    }
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .ok_or_else(|| AfcError::InvalidProtocol("Ollama response missing tool calls".into()))?;
    for call in calls {
        if let Some(kind) = call.get("type")
            && kind.as_str() != Some("function")
        {
            return Err(AfcError::InvalidProtocol(
                "unsupported Ollama tool call type".into(),
            ));
        }
        let function = call
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| AfcError::InvalidProtocol("Ollama tool call missing function".into()))?;
        let name = function.get("name").and_then(Value::as_str).unwrap_or("");
        let args = function.get("arguments").ok_or_else(|| {
            AfcError::InvalidProtocol("Ollama tool call missing arguments".into())
        })?;
        let tool = crate::wire::decode_tool(name, &args.to_string())?;
        // Ollama can omit IDs. AFC needs a unique ID for each call and result.
        let call_id = format!("ollama-{}", uuid::Uuid::new_v4());
        items.push(TurnItem::ToolCall { call_id, tool });
    }
    parse_turn_output(&items)?;
    Ok(TurnResponse {
        model: model.into(),
        items,
        stop_reason: StopReason::Completed,
        usage: decode_ollama_usage(raw),
        request_id: None,
        charter_receipt: None,
        provider: Some(OLLAMA_PROVIDER_ID.into()),
    })
}

pub(crate) fn decode_ollama_usage(raw: &Value) -> Option<TokenUsage> {
    Some(TokenUsage {
        input_tokens: raw.get("prompt_eval_count")?.as_u64()?,
        output_tokens: raw.get("eval_count")?.as_u64()?,
        reasoning_tokens: None,
        cached_input_tokens: raw.get("prompt_eval_cached_count").and_then(Value::as_u64),
        total_tokens: None,
    })
}
