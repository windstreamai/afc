//! Anthropic Messages wire translation and fail-closed HTTP client.
use crate::transport::{
    EndpointPolicy, HttpRequest, HttpTransport, ReqwestTransport, TransportError,
};
use afc_core::{
    AfcError, AfcResult, FINISH_TOOL_NAME, ModelClient, ReasoningEffort, Role, StopReason,
    TokenUsage, ToolChoicePolicy, TurnItem, TurnRequest, TurnResponse, async_trait,
    exec_tool_json_schema, finish_tool_json_schema, validate_turn_request,
};
use serde_json::{Value, json};
use std::time::Duration;
pub const ANTHROPIC_PROVIDER_ID: &str = "anthropic";
pub const DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS: u32 = 16_384;
pub const DEFAULT_ANTHROPIC_TIMEOUT: Duration = Duration::from_secs(120);
#[derive(Debug, Clone)]
pub struct AnthropicWireOptions {
    pub default_max_output_tokens: u32,
    pub supported_efforts: Vec<ReasoningEffort>,
    pub strict_model_version: bool,
}
impl Default for AnthropicWireOptions {
    fn default() -> Self {
        Self {
            default_max_output_tokens: DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS,
            supported_efforts: ReasoningEffort::ALL.to_vec(),
            strict_model_version: false,
        }
    }
}
/// Configuration for [`AnthropicMessagesAdapter`].
#[derive(Clone)]
pub struct AnthropicConfig {
    pub endpoint: String,
    pub endpoint_policy: EndpointPolicy,
    pub api_key: String,
    pub default_max_output_tokens: u32,
    pub timeout: Duration,
    pub strict_model_version: bool,
    pub supported_efforts: Vec<ReasoningEffort>,
}

impl AnthropicConfig {
    /// Creates a default fail-closed configuration targeting the official Anthropic Messages endpoint.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            endpoint: DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT.to_string(),
            endpoint_policy: EndpointPolicy::anthropic_official(),
            api_key: api_key.into(),
            default_max_output_tokens: DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS,
            timeout: DEFAULT_ANTHROPIC_TIMEOUT,
            strict_model_version: false,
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

    pub fn with_strict_model_version(mut self, strict: bool) -> Self {
        self.strict_model_version = strict;
        self
    }

    pub fn wire_options(&self) -> AnthropicWireOptions {
        AnthropicWireOptions {
            strict_model_version: self.strict_model_version,
            default_max_output_tokens: self.default_max_output_tokens,
            supported_efforts: self.supported_efforts.clone(),
        }
    }
}

pub(crate) fn model_uses_legacy_budget_thinking(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("claude-3-")
        || lower.contains("-4-5")
        || lower.contains("-4.5")
        || lower.contains("-4-1")
        || lower.contains("-4.1")
        || lower.contains("-4-0")
        || lower.contains("-4.0")
}

pub(crate) fn model_supports_effort(model: &str, effort: ReasoningEffort) -> bool {
    if effort != ReasoningEffort::XHigh {
        return true;
    }
    let lower = model.to_ascii_lowercase();
    let is_4_6 = lower.contains("-4-6") || lower.contains("-4.6");
    !model_uses_legacy_budget_thinking(model) && !is_4_6
}

/// Apply the Messages API extended-thinking/tool-choice compatibility rule.
///
/// Modern Claude models (4.7+, 5.x, and default) support `xhigh` via adaptive thinking
/// with `output_config.effort`; 4.6 adaptive models reject `xhigh`; legacy
/// 3.x/4.0/4.1/4.5 models use `enabled` + `budget_tokens` and also reject `xhigh`.
pub(crate) fn apply_thinking(
    body: &mut Value,
    effort: Option<ReasoningEffort>,
    supported: &[ReasoningEffort],
) -> AfcResult<()> {
    if let Some(effort) = effort {
        if !supported.contains(&effort) {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: ANTHROPIC_PROVIDER_ID.into(),
                reason: "configured effort is unsupported".into(),
            });
        }
        let model = body["model"].as_str().unwrap_or_default();
        if !model_supports_effort(model, effort) {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: ANTHROPIC_PROVIDER_ID.into(),
                reason: format!(
                    "Anthropic model '{model}' does not support '{effort}' reasoning effort"
                ),
            });
        }
        if model_uses_legacy_budget_thinking(model) {
            let budget = match effort {
                ReasoningEffort::Low => 1024u32,
                ReasoningEffort::Medium => 4096,
                ReasoningEffort::High => 8192,
                ReasoningEffort::XHigh => unreachable!("rejected by model_supports_effort"),
            };
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
            body["max_tokens"] = json!(
                body["max_tokens"]
                    .as_u64()
                    .unwrap_or(16384)
                    .max(u64::from(budget + 4096))
            );
        } else {
            body["thinking"] = json!({"type": "adaptive"});
            body["output_config"] = json!({"effort": effort.as_str()});
        }
        body["tool_choice"] = json!({"type": "auto"});
    }
    Ok(())
}
/// Preserve prompt channels as separate system blocks and merge adjacent roles.
pub fn encode_anthropic_request(
    request: &TurnRequest,
    options: &AnthropicWireOptions,
) -> AfcResult<Value> {
    validate_turn_request(request)?;
    let max = request
        .max_output_tokens
        .unwrap_or(options.default_max_output_tokens);
    if max == 0 {
        return Err(invalid());
    }
    let mut system = vec![];
    if let Some(text) = &request.channels.charter {
        system.push(json!({"type":"text","text":text}));
    }
    system.push(json!({"type":"text","text":request.channels.protocol}));
    if let Some(text) = &request.channels.project_context {
        system.push(json!({"type":"text","text":text}));
    }
    let mut messages: Vec<Value> = vec![];
    for item in &request.items {
        let (role, block) = match item {
            TurnItem::Text { role, content } => (
                match role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::System => return Err(invalid()),
                },
                json!({"type":"text","text":content}),
            ),
            TurnItem::AssistantText { text, .. } => {
                ("assistant", json!({"type":"text","text":text}))
            }
            TurnItem::ToolCall { call_id, tool } => {
                let (name, input) = match tool {
                    afc_core::CodeToolCall::Exec {
                        command,
                        timeout_secs,
                    } => {
                        let mut args = json!({ "command": command });
                        if let Some(secs) = timeout_secs {
                            args["timeout_secs"] = json!(secs);
                        }
                        ("exec", args)
                    }
                    afc_core::CodeToolCall::Finish(p) => (
                        "finish",
                        json!({"summary":p.summary,"verification":p.verification,"changed_files":p.changed_files}),
                    ),
                };
                (
                    "assistant",
                    json!({"type":"tool_use","id":call_id,"name":name,"input":input}),
                )
            }
            TurnItem::ToolResult { call_id, output } => (
                "user",
                json!({"type":"tool_result","tool_use_id":call_id,"content":output.to_string()}),
            ),
            TurnItem::OpaqueReasoning {
                provider,
                opaque_state,
                ..
            } => {
                if provider != ANTHROPIC_PROVIDER_ID {
                    continue;
                }
                let block: Value =
                    serde_json::from_str(opaque_state.as_deref().ok_or_else(invalid)?)
                        .map_err(|_| invalid())?;
                validate_thinking(&block)?;
                ("assistant", block)
            }
        };
        if messages.last().is_none_or(|m| m["role"] != role) {
            messages.push(json!({"role":role,"content":[]}));
        }
        messages.last_mut().unwrap()["content"]
            .as_array_mut()
            .unwrap()
            .push(block);
    }
    let finish_only = request.tool_choice == Some(ToolChoicePolicy::FinishOnly);
    let schemas: Vec<Value> = if finish_only {
        vec![finish_tool_json_schema()]
    } else {
        vec![exec_tool_json_schema(), finish_tool_json_schema()]
    };
    let tools: Vec<Value> = schemas
        .into_iter()
        .map(|t| {
            let mut schema = t["parameters"].clone();
            if t["name"] == "exec" {
                schema["required"] = json!(["command"]);
                schema["properties"]["timeout_secs"] = json!({
                    "type": "integer", "minimum": 1,
                    "description": "Optional per-command timeout in seconds (>= 1), clamped to the operator ceiling."
                });
            }
            if t["name"] == "finish" {
                schema["required"] = json!(["summary", "verification"]);
            }
            json!({"name":t["name"],"description":t["description"],"input_schema":schema})
        })
        .collect();
    let initial_tool_choice = if finish_only {
        json!({"type": "tool", "name": FINISH_TOOL_NAME})
    } else {
        json!({"type": "any"})
    };
    let mut body = json!({"model":request.model,"system":system,"messages":messages,"max_tokens":max,"tools":tools,"tool_choice":initial_tool_choice});
    apply_thinking(
        &mut body,
        request.reasoning_effort,
        &options.supported_efforts,
    )?;
    Ok(body)
}
fn invalid() -> AfcError {
    AfcError::InvalidProtocol("malformed Anthropic Messages payload".into())
}
fn validate_thinking(block: &Value) -> AfcResult<()> {
    match block["type"].as_str() {
        Some("thinking") if block["thinking"].is_string() && block["signature"].is_string() => {
            Ok(())
        }
        Some("redacted_thinking") if block["data"].is_string() => Ok(()),
        _ => Err(invalid()),
    }
}
pub(crate) fn model_matches(expected: &str, returned: &str, strict: bool) -> bool {
    expected == returned
        || (!strict
            && returned
                .strip_prefix(expected)
                .and_then(|s| s.strip_prefix('-'))
                .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())))
}
/// Decode only complete, model-confirmed bounded-tool turns.
pub fn decode_anthropic_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    decode_anthropic_response_with_options(raw, expected_model, &AnthropicWireOptions::default())
}
pub fn decode_anthropic_response_with_options(
    raw: &Value,
    expected_model: &str,
    options: &AnthropicWireOptions,
) -> AfcResult<TurnResponse> {
    let model = raw["model"].as_str().unwrap_or("<missing>");
    if !model_matches(expected_model, model, options.strict_model_version) {
        return Err(AfcError::ModelMismatch {
            requested: expected_model.into(),
            returned: model.into(),
        });
    }
    let expect_tool_use = match raw["stop_reason"].as_str() {
        Some("max_tokens") => {
            return Err(AfcError::IncompleteResponse {
                stop_reason: StopReason::MaxTokens,
                message: "Anthropic output truncated".into(),
            });
        }
        Some("refusal") => {
            return Err(AfcError::IncompleteResponse {
                stop_reason: StopReason::Refusal,
                message: "Anthropic model refused request".into(),
            });
        }
        Some("tool_use") => true,
        Some("end_turn") => false,
        other => {
            return Err(AfcError::InvalidProtocol(format!(
                "unexpected Anthropic stop_reason '{}'",
                other.unwrap_or("<missing>")
            )));
        }
    };
    // Reuse the strict bounded-tool decoder, then restore provider-native opaque blocks.
    let mut output = vec![];
    let mut thinking = vec![];
    let mut has_tool_use = false;
    for block in raw["content"].as_array().ok_or_else(invalid)? {
        output.push(match block["type"].as_str() {
            Some("tool_use") => {
                if !block["input"].is_object() { return Err(invalid()); }
                has_tool_use = true;
                json!({"type":"function_call","call_id":block["id"],"name":block["name"],"arguments":block["input"].to_string()})
            }
            Some("text") => { if !block["text"].is_string() { return Err(invalid()); } json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":block["text"]}]}) }
            Some("thinking" | "redacted_thinking") => {
                validate_thinking(block)?;
                thinking.push((output.len(), block.clone()));
                json!({"type":"reasoning"})
            }
            _ => return Err(invalid()),
        });
    }
    if expect_tool_use != has_tool_use {
        return Err(AfcError::InvalidProtocol(format!(
            "Anthropic stop_reason '{}' does not match content tool_use presence ({has_tool_use})",
            raw["stop_reason"].as_str().unwrap_or("<missing>")
        )));
    }
    if !expect_tool_use {
        if output.is_empty() {
            return Err(invalid());
        }
        let mut items = Vec::with_capacity(output.len());
        let mut thinking_iter = thinking.into_iter().peekable();
        for (idx, entry) in output.into_iter().enumerate() {
            if thinking_iter.peek().is_some_and(|(i, _)| *i == idx) {
                let (_, block) = thinking_iter.next().unwrap();
                items.push(TurnItem::OpaqueReasoning {
                    provider: ANTHROPIC_PROVIDER_ID.into(),
                    id: None,
                    summary: block["thinking"]
                        .as_str()
                        .map(String::from)
                        .into_iter()
                        .collect(),
                    opaque_state: Some(block.to_string()),
                });
            } else {
                let text = entry["content"][0]["text"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .to_string();
                items.push(TurnItem::AssistantText { text, phase: None });
            }
        }
        let usage = raw.get("usage").and_then(|u| {
            let input_tokens = u.get("input_tokens")?.as_u64()?;
            let output_tokens = u.get("output_tokens")?.as_u64()?;
            let cached_input_tokens = u.get("cache_read_input_tokens").and_then(Value::as_u64);
            Some(TokenUsage {
                input_tokens,
                output_tokens,
                reasoning_tokens: None,
                cached_input_tokens,
                total_tokens: Some(input_tokens.saturating_add(output_tokens)),
            })
        });
        let request_id = raw.get("id").and_then(Value::as_str).map(String::from);
        return Ok(TurnResponse {
            model: expected_model.to_string(),
            items,
            stop_reason: StopReason::Completed,
            usage,
            request_id,
            charter_receipt: None,
            provider: Some(ANTHROPIC_PROVIDER_ID.into()),
        });
    }
    let mut response = crate::openai::decode_responses_response(
        &json!({"model":model,"status":"completed","output":output,"id":raw["id"],"usage":{"input_tokens":raw["usage"]["input_tokens"],"output_tokens":raw["usage"]["output_tokens"],"input_tokens_details":{"cached_tokens":raw["usage"]["cache_read_input_tokens"]}}}),
        model,
    )?;
    for (index, block) in thinking {
        response.items[index] = TurnItem::OpaqueReasoning {
            provider: ANTHROPIC_PROVIDER_ID.into(),
            id: None,
            summary: block["thinking"]
                .as_str()
                .map(String::from)
                .into_iter()
                .collect(),
            opaque_state: Some(block.to_string()),
        };
    }
    // The core runner requires the requested alias after provider-side confirmation.
    response.model = expected_model.to_string();
    response.provider = Some(ANTHROPIC_PROVIDER_ID.into());
    Ok(response)
}
/// Fail-closed HTTP adapter targeting the Anthropic Messages API.
pub struct AnthropicMessagesAdapter<T: HttpTransport = ReqwestTransport> {
    config: AnthropicConfig,
    validated_endpoint: String,
    transport: T,
}

impl AnthropicMessagesAdapter<ReqwestTransport> {
    /// Creates an adapter backed by [`ReqwestTransport`] (redirects disabled, no retries).
    pub fn new(config: AnthropicConfig) -> AfcResult<Self> {
        let transport = ReqwestTransport::new().map_err(map_transport_error)?;
        Self::with_transport(config, transport)
    }
}

impl<T: HttpTransport> AnthropicMessagesAdapter<T> {
    /// Creates an adapter with an injected [`HttpTransport`] for offline testing.
    pub fn with_transport(config: AnthropicConfig, transport: T) -> AfcResult<Self> {
        if config.api_key.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "Anthropic adapter requires a non-empty API key".to_string(),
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
impl<T: HttpTransport> ModelClient for AnthropicMessagesAdapter<T> {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let payload = encode_anthropic_request(request, &self.config.wire_options())?;
        let body = serde_json::to_vec(&payload).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize Anthropic wire payload: {err}"))
        })?;

        let http_req = HttpRequest::post_json(&self.validated_endpoint, body, self.config.timeout)
            .with_header("x-api-key", &self.config.api_key)
            .with_header("anthropic-version", DEFAULT_ANTHROPIC_VERSION);

        let response = self
            .transport
            .send(http_req)
            .await
            .map_err(map_transport_error)?;

        if !response.is_success() {
            let status = response.status;
            let detail = extract_anthropic_error_detail(&response.body);
            return Err(match status {
                401 | 403 => AfcError::Unauthorized(format!(
                    "Anthropic Messages authentication failed (HTTP {status}): {detail}"
                )),
                408 | 429 | 500..=599 => AfcError::Transport {
                    retryable: true,
                    message: format!("Anthropic Messages returned HTTP {status}: {detail}"),
                },
                _ => AfcError::Transport {
                    retryable: false,
                    message: format!("Anthropic Messages returned HTTP {status}: {detail}"),
                },
            });
        }

        let raw: Value = serde_json::from_slice(&response.body).map_err(|err| {
            AfcError::InvalidProtocol(format!("Anthropic Messages returned invalid JSON: {err}"))
        })?;

        decode_anthropic_response_with_options(&raw, &request.model, &self.config.wire_options())
    }
}

fn extract_anthropic_error_detail(body: &[u8]) -> String {
    if let Ok(parsed) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return afc_core::truncate_utf8(msg, 512);
    }
    "request failed".to_string()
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
