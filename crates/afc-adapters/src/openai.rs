//! OpenAI Responses API wire translator and fail-closed [`ModelClient`] adapter.
//!
//! Pure wire translation functions ([`encode_responses_request`] and
//! [`decode_responses_response`]) keep protocol serialization completely separate
//! from HTTP transport so every invariant is verifiable 100% offline.

use std::sync::Arc;
use std::time::Duration;

use afc_core::{
    AfcError, AfcResult, AssistantPhase, CodeToolCall, EXEC_TOOL_NAME, FINISH_TOOL_NAME,
    ModelClient, ReasoningEffort, Role, StopReason, TokenUsage, ToolChoicePolicy, TurnItem,
    TurnRequest, TurnResponse, async_trait, exec_tool_json_schema, finish_tool_json_schema,
    parse_turn_output, validate_turn_request,
};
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
            supported_efforts: ReasoningEffort::ALL.to_vec(),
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
            supported_efforts: ReasoningEffort::ALL.to_vec(),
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

pub(crate) struct ResponsesDialect {
    pub provider: &'static str,
    pub label: &'static str,
    pub encrypted_reasoning: bool,
    pub named_tool_choice: bool,
}

const OPENAI: ResponsesDialect = ResponsesDialect {
    provider: OPENAI_PROVIDER_ID,
    label: "OpenAI",
    encrypted_reasoning: true,
    named_tool_choice: true,
};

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
    encode_with_dialect(request, options, &OPENAI)
}

pub(crate) fn model_supports_effort(model: &str, effort: ReasoningEffort) -> bool {
    if effort != ReasoningEffort::XHigh {
        return true;
    }
    let m = model.trim().to_ascii_lowercase();
    let bare = m.strip_prefix("openai/").unwrap_or(&m);
    // Reject models known to predate `xhigh` (`gpt-3*`, `gpt-4*`, `o1`/`o3`/`o4`, and early
    // `gpt-5` / `gpt-5.1` variants other than `gpt-5.1-codex-max`).
    !(bare.starts_with("gpt-4")
        || bare.starts_with("gpt-3")
        || bare == "o1"
        || bare.starts_with("o1-")
        || bare == "o3"
        || bare.starts_with("o3-")
        || bare == "o4"
        || bare.starts_with("o4-")
        || bare == "gpt-5"
        || bare.starts_with("gpt-5-")
        || ((bare == "gpt-5.1" || bare.starts_with("gpt-5.1-"))
            && !bare.starts_with("gpt-5.1-codex-max")))
}

pub(crate) fn encode_with_dialect(
    request: &TurnRequest,
    options: &OpenAiWireOptions,
    dialect: &ResponsesDialect,
) -> AfcResult<Value> {
    validate_turn_request(request)?;

    if let Some(effort) = request.reasoning_effort {
        if !options.supported_efforts.contains(&effort) {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: dialect.provider.into(),
                reason: format!(
                    "configured {} adapter does not support this reasoning effort",
                    dialect.label
                ),
            });
        }
        if dialect.provider == OPENAI_PROVIDER_ID && !model_supports_effort(&request.model, effort)
        {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: dialect.provider.into(),
                reason: format!(
                    "OpenAI model '{}' does not support '{}' reasoning effort",
                    request.model, effort
                ),
            });
        }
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
        if !dialect.encrypted_reasoning && matches!(item, TurnItem::OpaqueReasoning { .. }) {
            continue;
        }
        if let Some(encoded) = encode_turn_item(item)? {
            input_items.push(encoded);
        }
    }

    // LM Studio accepts only string choices. Limit the available functions
    // on the final turn while retaining earlier exec calls in the input.
    let finish_only = request.tool_choice == Some(ToolChoicePolicy::FinishOnly);
    let tools = if finish_only && !dialect.named_tool_choice {
        vec![finish_tool_json_schema()]
    } else {
        vec![exec_tool_json_schema(), finish_tool_json_schema()]
    };
    let tool_choice = if finish_only && dialect.named_tool_choice {
        json!({"type": "function", "name": FINISH_TOOL_NAME})
    } else {
        json!("required")
    };

    let mut body = json!({
        "model": request.model,
        "instructions": instructions,
        "input": input_items,
        "store": false,
        "stream": false,
        "max_output_tokens": max_output_tokens,
        "tools": tools,
        "tool_choice": tool_choice,
        "parallel_tool_calls": false,
    });
    if dialect.encrypted_reasoning {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }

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

/// Fail-closed decoder from an OpenAI Responses API JSON body into a canonical [`TurnResponse`].
///
/// Rejects:
/// - missing or mismatched `model` (`AfcError::ModelMismatch`),
/// - non-`"completed"` `status` (`AfcError::IncompleteResponse`),
/// - missing or empty `output` array (`AfcError::InvalidProtocol`),
/// - unknown item types, unknown tool names, or strict JSON argument violations,
/// - text-only turns or `finish` combined with any other tool call.
pub fn decode_responses_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    decode_with_dialect(raw, expected_model, &OPENAI)
}

pub(crate) fn decode_with_dialect(
    raw: &Value,
    expected_model: &str,
    dialect: &ResponsesDialect,
) -> AfcResult<TurnResponse> {
    let label = dialect.label;
    let returned_model = crate::wire::confirmed_model(raw, expected_model)?;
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
            message: format!("{label} Responses status was '{status}', expected 'completed'"),
        });
    }

    let output_array = raw.get("output").and_then(Value::as_array).ok_or_else(|| {
        AfcError::InvalidProtocol(format!(
            "{label} Responses payload is missing 'output' array"
        ))
    })?;

    if output_array.is_empty() {
        return Err(AfcError::InvalidProtocol(format!(
            "{label} Responses payload returned an empty 'output' array"
        )));
    }

    let mut items = Vec::with_capacity(output_array.len());
    for entry in output_array {
        let item_type = entry.get("type").and_then(Value::as_str).ok_or_else(|| {
            AfcError::InvalidProtocol(format!("{label} output item missing string 'type'"))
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
                    provider: dialect.provider.to_string(),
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
                        "unexpected {label} output message role '{role}'"
                    )));
                }
                let phase = match entry.get("phase").and_then(Value::as_str) {
                    Some("commentary") => Some(AssistantPhase::Commentary),
                    Some("final_answer") => Some(AssistantPhase::FinalAnswer),
                    None => None,
                    Some(other) => {
                        return Err(AfcError::InvalidProtocol(format!(
                            "unexpected {label} assistant phase '{other}'"
                        )));
                    }
                };
                let content = entry
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        AfcError::InvalidProtocol(format!(
                            "{label} output message missing 'content' array"
                        ))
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
                                    AfcError::InvalidProtocol(format!(
                                        "{label} output_text block missing string 'text'"
                                    ))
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
                                "unsupported {label} message content block type '{other}'"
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
                        AfcError::InvalidProtocol(format!(
                            "{label} function_call missing 'call_id'"
                        ))
                    })?;
                let name = entry.get("name").and_then(Value::as_str).ok_or_else(|| {
                    AfcError::InvalidProtocol(format!("{label} function_call missing 'name'"))
                })?;
                let raw_args = entry
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AfcError::InvalidProtocol(format!(
                            "{label} function_call missing JSON string 'arguments'"
                        ))
                    })?;

                let tool = crate::wire::decode_tool(name, raw_args)?;
                items.push(TurnItem::ToolCall {
                    call_id: call_id.to_string(),
                    tool,
                });
            }
            other => {
                return Err(AfcError::InvalidProtocol(format!(
                    "unsupported {label} Responses output item type '{other}'"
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
        provider: Some(dialect.provider.to_string()),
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
            if status == 400
                && let Some(effort) = request.reasoning_effort
                && is_unsupported_reasoning_effort_error(&response.body)
            {
                return Err(AfcError::UnsupportedReasoningEffort {
                    effort,
                    adapter: OPENAI_PROVIDER_ID.to_string(),
                    reason: detail,
                });
            }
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

fn is_unsupported_reasoning_effort_error(body: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let Some(err) = val.get("error") else {
        return false;
    };
    let code = err.get("code").and_then(Value::as_str).unwrap_or_default();
    let param = err.get("param").and_then(Value::as_str).unwrap_or_default();
    code == "unsupported_reasoning_effort"
        || param == "reasoning.effort"
        || (code == "unsupported_value" && param == "reasoning")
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
