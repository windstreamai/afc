//! OpenAI Responses API wire translator and fail-closed [`ModelClient`] adapter.
//!
//! Pure wire translation functions ([`encode_responses_request`] and
//! [`decode_responses_response`]) keep protocol serialization completely separate
//! from HTTP transport so every invariant is verifiable 100% offline.

use std::sync::Arc;
use std::time::Duration;

use afc_core::{
    AfcError, AfcResult, AssistantPhase, CodeToolCall, EXEC_TOOL_NAME, FINISH_TOOL_NAME,
    FinishPayload, ModelClient, ReasoningEffort, Role, StopReason, TokenUsage, ToolChoicePolicy,
    TurnItem, TurnRequest, TurnResponse, async_trait, exec_tool_json_schema,
    finish_tool_json_schema, parse_turn_output, validate_turn_request,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::transport::{
    EndpointPolicy, HttpRequest, HttpTransport, ReqwestTransport, TransportError,
};

/// Default official OpenAI Responses API endpoint.
pub const DEFAULT_OPENAI_RESPONSES_ENDPOINT: &str = "https://api.openai.com/v1/responses";
/// Default max output token budget for OpenAI Responses requests.
pub const DEFAULT_OPENAI_MAX_OUTPUT_TOKENS: u32 = 8_192;
/// Default request timeout for OpenAI Responses calls.
pub const DEFAULT_OPENAI_TIMEOUT: Duration = Duration::from_secs(120);
/// Provider identifier used in [`TurnItem::OpaqueReasoning`] and [`TurnResponse::provider`].
pub const OPENAI_PROVIDER_ID: &str = "openai";

/// Pure wire encoding options for [`encode_responses_request`].
#[derive(Debug, Clone)]
pub struct OpenAiWireOptions {
    pub default_max_output_tokens: u32,
    pub supported_efforts: Vec<ReasoningEffort>,
}

impl Default for OpenAiWireOptions {
    fn default() -> Self {
        Self {
            default_max_output_tokens: DEFAULT_OPENAI_MAX_OUTPUT_TOKENS,
            supported_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        }
    }
}

/// Configuration for [`OpenAiResponsesAdapter`].
#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    pub endpoint: String,
    pub endpoint_policy: EndpointPolicy,
    pub api_key: String,
    pub default_max_output_tokens: u32,
    pub timeout: Duration,
    pub supported_efforts: Vec<ReasoningEffort>,
}

impl OpenAiConfig {
    /// Creates a default fail-closed configuration targeting the official OpenAI Responses endpoint.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            endpoint: DEFAULT_OPENAI_RESPONSES_ENDPOINT.to_string(),
            endpoint_policy: EndpointPolicy::openai_official(),
            api_key: api_key.into(),
            default_max_output_tokens: DEFAULT_OPENAI_MAX_OUTPUT_TOKENS,
            timeout: DEFAULT_OPENAI_TIMEOUT,
            supported_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_endpoint_policy(mut self, policy: EndpointPolicy) -> Self {
        self.endpoint_policy = policy;
        self
    }

    pub fn with_default_max_output_tokens(mut self, tokens: u32) -> Self {
        self.default_max_output_tokens = tokens;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_supported_efforts(mut self, efforts: Vec<ReasoningEffort>) -> Self {
        self.supported_efforts = efforts;
        self
    }

    pub fn wire_options(&self) -> OpenAiWireOptions {
        OpenAiWireOptions {
            default_max_output_tokens: self.default_max_output_tokens,
            supported_efforts: self.supported_efforts.clone(),
        }
    }
}

/// Translates a provider-neutral [`TurnRequest`] into an OpenAI Responses API JSON body.
///
/// Channel preservation:
/// - When `channels.charter` is present, it is placed in top-level `instructions`, while
///   `channels.protocol` and `channels.project_context` (if any) are placed as distinct
///   `role: "developer"` items at the start of `input` — never merged and never demoted to `user`.
/// - When `channels.charter` is `None`, `channels.protocol` is placed in `instructions`, and
///   `channels.project_context` (if any) is placed as a distinct `role: "developer"` item.
pub fn encode_responses_request(
    request: &TurnRequest,
    options: &OpenAiWireOptions,
) -> AfcResult<Value> {
    validate_turn_request(request)?;

    if let Some(effort) = request.reasoning_effort
        && !options.supported_efforts.contains(&effort)
    {
        return Err(AfcError::UnsupportedReasoningEffort {
            effort,
            adapter: OPENAI_PROVIDER_ID.to_string(),
            reason: "configured OpenAI adapter does not support this reasoning effort".to_string(),
        });
    }

    let max_output_tokens = request
        .max_output_tokens
        .unwrap_or(options.default_max_output_tokens);
    if max_output_tokens == 0 {
        return Err(AfcError::InvalidProtocol(
            "max_output_tokens must be greater than 0".to_string(),
        ));
    }

    let mut input_items: Vec<Value> = Vec::with_capacity(request.items.len() + 2);

    let instructions = if let Some(charter) = &request.channels.charter {
        input_items.push(json!({
            "type": "message",
            "role": "developer",
            "content": request.channels.protocol,
        }));
        charter.clone()
    } else {
        request.channels.protocol.clone()
    };

    if let Some(project_context) = &request.channels.project_context
        && !project_context.trim().is_empty()
    {
        input_items.push(json!({
            "type": "message",
            "role": "developer",
            "content": project_context,
        }));
    }

    for item in &request.items {
        if let Some(encoded) = encode_turn_item(item)? {
            input_items.push(encoded);
        }
    }

    let tool_choice = match request.tool_choice {
        Some(ToolChoicePolicy::FinishOnly) => json!({
            "type": "function",
            "name": FINISH_TOOL_NAME,
        }),
        None | Some(ToolChoicePolicy::Any) => json!("required"),
    };

    let mut body = json!({
        "model": request.model,
        "instructions": instructions,
        "input": input_items,
        "store": false,
        "stream": false,
        "max_output_tokens": max_output_tokens,
        "tools": [exec_tool_json_schema(), finish_tool_json_schema()],
        "tool_choice": tool_choice,
        "parallel_tool_calls": false,
        "include": ["reasoning.encrypted_content"],
    });

    if let Some(effort) = request.reasoning_effort {
        body["reasoning"] = json!({ "effort": effort.as_str() });
    }

    Ok(body)
}

fn encode_turn_item(item: &TurnItem) -> AfcResult<Option<Value>> {
    match item {
        TurnItem::Text { role, content } => {
            let wire_role = match role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::System => {
                    return Err(AfcError::InvalidProtocol(
                        "Role::System is forbidden inside TurnItem::Text; use PromptChannels"
                            .to_string(),
                    ));
                }
            };
            Ok(Some(json!({
                "type": "message",
                "role": wire_role,
                "content": content,
            })))
        }
        TurnItem::AssistantText { text, phase } => {
            let mut obj = json!({
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": text,
                }],
            });
            if let Some(p) = phase {
                obj["phase"] = json!(match p {
                    AssistantPhase::Commentary => "commentary",
                    AssistantPhase::FinalAnswer => "final_answer",
                });
            }
            Ok(Some(obj))
        }
        TurnItem::ToolCall { call_id, tool } => {
            let (name, args_value) = match tool {
                CodeToolCall::Exec {
                    command,
                    timeout_secs,
                } => (
                    EXEC_TOOL_NAME,
                    json!({ "command": command, "timeout_secs": timeout_secs }),
                ),
                CodeToolCall::Finish(payload) => (
                    FINISH_TOOL_NAME,
                    json!({
                        "summary": payload.summary,
                        "verification": payload.verification,
                        "changed_files": payload.changed_files,
                    }),
                ),
            };
            let arguments = serde_json::to_string(&args_value).map_err(|err| {
                AfcError::InvalidProtocol(format!("failed to serialize tool arguments: {err}"))
            })?;
            Ok(Some(json!({
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            })))
        }
        TurnItem::ToolResult { call_id, output } => {
            let serialized = serde_json::to_string(output).map_err(|err| {
                AfcError::InvalidProtocol(format!("failed to serialize tool output: {err}"))
            })?;
            Ok(Some(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": serialized,
            })))
        }
        TurnItem::OpaqueReasoning {
            provider,
            id,
            summary,
            opaque_state,
        } => {
            // Only replay OpenAI-scoped opaque reasoning objects to OpenAI Responses.
            if provider != OPENAI_PROVIDER_ID && provider != "openai-responses" {
                return Ok(None);
            }
            let summary_items: Vec<Value> = summary
                .iter()
                .map(|text| json!({ "type": "summary_text", "text": text }))
                .collect();
            let mut obj = json!({
                "type": "reasoning",
                "summary": summary_items,
            });
            if let Some(reasoning_id) = id {
                obj["id"] = json!(reasoning_id);
            }
            if let Some(encrypted) = opaque_state {
                obj["encrypted_content"] = json!(encrypted);
            }
            Ok(Some(obj))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecWireArgs {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishWireArgs {
    summary: String,
    verification: String,
    #[serde(default)]
    changed_files: Vec<String>,
}

/// Fail-closed decoder from an OpenAI Responses API JSON body into a canonical [`TurnResponse`].
///
/// Rejects:
/// - missing or mismatched `model` (`AfcError::ModelMismatch`),
/// - non-`"completed"` `status` (`AfcError::IncompleteResponse`),
/// - missing or empty `output` array (`AfcError::InvalidProtocol`),
/// - unknown item types, unknown tool names, or strict JSON argument violations,
/// - text-only turns or `finish` combined with any other tool call.
pub fn decode_responses_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    let returned_model =
        raw.get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| AfcError::ModelMismatch {
                requested: expected_model.to_string(),
                returned: "<missing>".to_string(),
            })?;

    if returned_model != expected_model {
        return Err(AfcError::ModelMismatch {
            requested: expected_model.to_string(),
            returned: returned_model.to_string(),
        });
    }

    let status = raw
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    if status != "completed" {
        let incomplete_reason = raw
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str);
        let stop_reason = match (status, incomplete_reason) {
            ("incomplete", Some("max_output_tokens")) => StopReason::MaxTokens,
            ("incomplete", Some("content_filter")) => StopReason::ContentFilter,
            ("incomplete", _) => StopReason::Incomplete,
            (other, _) => StopReason::Other(other.to_string()),
        };
        return Err(AfcError::IncompleteResponse {
            stop_reason,
            message: format!("OpenAI Responses status was '{status}', expected 'completed'"),
        });
    }

    let output_array = raw.get("output").and_then(Value::as_array).ok_or_else(|| {
        AfcError::InvalidProtocol("OpenAI Responses payload is missing 'output' array".into())
    })?;

    if output_array.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "OpenAI Responses payload returned an empty 'output' array".into(),
        ));
    }

    let mut items = Vec::with_capacity(output_array.len());
    for entry in output_array {
        let item_type = entry.get("type").and_then(Value::as_str).ok_or_else(|| {
            AfcError::InvalidProtocol("OpenAI output item missing string 'type'".into())
        })?;

        match item_type {
            "reasoning" => {
                let id = entry.get("id").and_then(Value::as_str).map(String::from);
                let mut summary = Vec::new();
                if let Some(arr) = entry.get("summary").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(text) = s.get("text").and_then(Value::as_str) {
                            summary.push(text.to_string());
                        }
                    }
                }
                let opaque_state = entry
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(String::from);
                items.push(TurnItem::OpaqueReasoning {
                    provider: OPENAI_PROVIDER_ID.to_string(),
                    id,
                    summary,
                    opaque_state,
                });
            }
            "message" => {
                let role = entry
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if role != "assistant" {
                    return Err(AfcError::InvalidProtocol(format!(
                        "unexpected OpenAI output message role '{role}'"
                    )));
                }
                let phase = match entry.get("phase").and_then(Value::as_str) {
                    Some("commentary") => Some(AssistantPhase::Commentary),
                    Some("final_answer") => Some(AssistantPhase::FinalAnswer),
                    None => None,
                    Some(other) => {
                        return Err(AfcError::InvalidProtocol(format!(
                            "unexpected OpenAI assistant phase '{other}'"
                        )));
                    }
                };
                let content = entry
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        AfcError::InvalidProtocol(
                            "OpenAI output message missing 'content' array".into(),
                        )
                    })?;
                let mut parts = Vec::new();
                for block in content {
                    let block_type = block
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match block_type {
                        "output_text" => {
                            let text =
                                block.get("text").and_then(Value::as_str).ok_or_else(|| {
                                    AfcError::InvalidProtocol(
                                        "OpenAI output_text block missing string 'text'".into(),
                                    )
                                })?;
                            parts.push(text.to_string());
                        }
                        "refusal" => {
                            let reason = block
                                .get("refusal")
                                .and_then(Value::as_str)
                                .unwrap_or("model refused request");
                            return Err(AfcError::IncompleteResponse {
                                stop_reason: StopReason::Refusal,
                                message: reason.to_string(),
                            });
                        }
                        other => {
                            return Err(AfcError::InvalidProtocol(format!(
                                "unsupported OpenAI message content block type '{other}'"
                            )));
                        }
                    }
                }
                items.push(TurnItem::AssistantText {
                    text: parts.join("\n"),
                    phase,
                });
            }
            "function_call" => {
                let call_id = entry
                    .get("call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AfcError::InvalidProtocol("OpenAI function_call missing 'call_id'".into())
                    })?;
                let name = entry.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AfcError::InvalidProtocol("OpenAI function_call missing 'name'".into())
                })?;
                let raw_args = entry
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AfcError::InvalidProtocol(
                            "OpenAI function_call missing JSON string 'arguments'".into(),
                        )
                    })?;

                let tool = match name {
                    EXEC_TOOL_NAME => {
                        let parsed: ExecWireArgs =
                            serde_json::from_str(raw_args).map_err(|err| {
                                AfcError::InvalidProtocol(format!(
                                    "invalid strict JSON arguments for 'exec': {err}"
                                ))
                            })?;
                        CodeToolCall::Exec {
                            command: parsed.command,
                            timeout_secs: parsed.timeout_secs,
                        }
                    }
                    FINISH_TOOL_NAME => {
                        let parsed: FinishWireArgs =
                            serde_json::from_str(raw_args).map_err(|err| {
                                AfcError::InvalidProtocol(format!(
                                    "invalid strict JSON arguments for 'finish': {err}"
                                ))
                            })?;
                        CodeToolCall::Finish(FinishPayload {
                            summary: parsed.summary,
                            verification: parsed.verification,
                            changed_files: parsed.changed_files,
                        })
                    }
                    other => {
                        return Err(AfcError::InvalidProtocol(format!(
                            "tool '{other}' is outside the bounded code space (expected exec or finish)"
                        )));
                    }
                };

                items.push(TurnItem::ToolCall {
                    call_id: call_id.to_string(),
                    tool,
                });
            }
            other => {
                return Err(AfcError::InvalidProtocol(format!(
                    "unsupported OpenAI Responses output item type '{other}'"
                )));
            }
        }
    }

    // Fail-closed core protocol validation (call_id uniqueness, non-empty exec/finish,
    // finish-sole-call invariant, no text-only turn).
    parse_turn_output(&items)?;

    let usage = raw.get("usage").and_then(decode_usage);
    let request_id = raw.get("id").and_then(Value::as_str).map(String::from);

    Ok(TurnResponse {
        model: returned_model.to_string(),
        items,
        stop_reason: StopReason::Completed,
        usage,
        request_id,
        charter_receipt: None,
        provider: Some(OPENAI_PROVIDER_ID.to_string()),
    })
}

pub(crate) fn decode_usage(value: &Value) -> Option<TokenUsage> {
    let input_tokens = value.get("input_tokens")?.as_u64()?;
    let output_tokens = value.get("output_tokens")?.as_u64()?;
    let reasoning_tokens = value
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    let cached_input_tokens = value
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64);
    let total_tokens = value.get("total_tokens").and_then(Value::as_u64);
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cached_input_tokens,
        total_tokens,
    })
}

/// Fail-closed HTTP adapter targeting the OpenAI Responses API.
pub struct OpenAiResponsesAdapter {
    config: OpenAiConfig,
    validated_endpoint: String,
    transport: Arc<dyn HttpTransport>,
}

impl OpenAiResponsesAdapter {
    /// Creates an adapter backed by [`ReqwestTransport`] (redirects disabled, no retries).
    pub fn new(config: OpenAiConfig) -> AfcResult<Self> {
        let transport = ReqwestTransport::new().map_err(map_transport_error)?;
        Self::with_transport(config, Arc::new(transport))
    }

    /// Creates an adapter with an injected [`HttpTransport`] for offline testing.
    pub fn with_transport(
        config: OpenAiConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.api_key.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "OpenAI adapter requires a non-empty API key".to_string(),
            ));
        }
        if config.default_max_output_tokens == 0 {
            return Err(AfcError::InvalidProtocol(
                "default_max_output_tokens must be greater than 0".to_string(),
            ));
        }
        if config.timeout.is_zero() {
            return Err(AfcError::InvalidProtocol(
                "timeout must be greater than zero".to_string(),
            ));
        }
        let parsed = config
            .endpoint_policy
            .validate(&config.endpoint)
            .map_err(map_transport_error)?;

        Ok(Self {
            config,
            validated_endpoint: parsed.to_string(),
            transport,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.validated_endpoint
    }
}

#[async_trait]
impl ModelClient for OpenAiResponsesAdapter {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let payload = encode_responses_request(request, &self.config.wire_options())?;
        let body = serde_json::to_vec(&payload).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize OpenAI wire payload: {err}"))
        })?;

        let http_req = HttpRequest::post_json(&self.validated_endpoint, body, self.config.timeout)
            .with_bearer_token(&self.config.api_key);

        let response = self
            .transport
            .send(http_req)
            .await
            .map_err(map_transport_error)?;

        if !response.is_success() {
            let status = response.status;
            let detail = extract_error_message(&response.body);
            return Err(match status {
                401 | 403 => AfcError::Unauthorized(format!(
                    "OpenAI Responses authentication failed (HTTP {status}): {detail}"
                )),
                429 | 500..=599 => AfcError::Transport {
                    retryable: true,
                    message: format!("OpenAI Responses returned HTTP {status}: {detail}"),
                },
                _ => AfcError::Transport {
                    retryable: false,
                    message: format!("OpenAI Responses returned HTTP {status}: {detail}"),
                },
            });
        }

        let raw: Value = serde_json::from_slice(&response.body).map_err(|err| {
            AfcError::InvalidProtocol(format!("OpenAI Responses returned invalid JSON: {err}"))
        })?;

        decode_responses_response(&raw, &request.model)
    }
}

fn map_transport_error(err: TransportError) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => AfcError::InvalidProtocol(msg),
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: true,
            message: format!("request timed out: {msg}"),
        },
        TransportError::Network { retryable, message } => {
            AfcError::Transport { retryable, message }
        }
    }
}

fn extract_error_message(body: &[u8]) -> String {
    if let Ok(val) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
    {
        return msg.to_string();
    }
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "no error details provided".to_string()
    } else {
        trimmed.chars().take(240).collect()
    }
}
