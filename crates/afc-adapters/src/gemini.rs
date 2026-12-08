//! Google Gemini `generateContent` wire translator and fail-closed [`ModelClient`] adapter.
//!
//! Pure wire translation functions ([`encode_gemini_request`] and [`decode_gemini_response`])
//! keep protocol serialization separate from HTTP transport so every invariant is verifiable
//! 100% offline.
//!
//! Security and protocol invariants:
//! - Authenticates strictly via the `x-goog-api-key` HTTP header — never via `?key=` URL query
//!   parameters.
//! - Builds endpoint URLs safely as `{base}/v1beta/models/{model}:generateContent` after
//!   strictly validating model characters against path traversal or query injection, then
//!   validates the full URL with [`EndpointPolicy`].
//! - Maps all 3 [`afc_core::PromptChannels`] into separate `systemInstruction.parts` entries
//!   without duplicating charter text or demoting system channels to user messages.
//! - Declares only the bounded `code` space tools (`exec` and `finish`) with
//!   `toolConfig.functionCallingConfig = { mode: "ANY", allowedFunctionNames: ["exec", "finish"] }`.
//! - Preserves Gemini `thought` and `thoughtSignature` metadata in [`TurnItem::OpaqueReasoning`]
//!   with `provider = "gemini"` and replays it faithfully on subsequent turns.
//! - Maps [`ReasoningEffort`] explicitly via `generationConfig.thinkingConfig.thinkingLevel`
//!   (`"LOW"` / `"MEDIUM"` / `"HIGH"`) when enabled, and fails closed with
//!   [`AfcError::UnsupportedReasoningEffort`] when the adapter/options declare effort unsupported.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use afc_core::{
    AfcError, AfcResult, CodeToolCall, EXEC_TOOL_NAME, FINISH_TOOL_NAME, FinishPayload,
    ModelClient, ReasoningEffort, Role, StopReason, TokenUsage, ToolChoicePolicy, TurnItem,
    TurnRequest, TurnResponse, async_trait, parse_turn_output, validate_turn_request,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::transport::{
    EndpointPolicy, HttpRequest, HttpTransport, ReqwestTransport, TransportError,
};

/// Default official Gemini API base origin.
pub const DEFAULT_GEMINI_BASE_ENDPOINT: &str = "https://generativelanguage.googleapis.com";
/// Default max output token budget for Gemini `generateContent` requests.
pub const DEFAULT_GEMINI_MAX_OUTPUT_TOKENS: u32 = 8_192;
/// Default request timeout for Gemini `generateContent` calls.
pub const DEFAULT_GEMINI_TIMEOUT: Duration = Duration::from_secs(120);
/// Provider identifier used in [`TurnItem::OpaqueReasoning`] and [`TurnResponse::provider`].
pub const GEMINI_PROVIDER_ID: &str = "gemini";

/// Validates a Gemini model identifier against path traversal, query injection, or control chars.
///
/// Permits non-empty ASCII identifiers of `1..=128` bytes matching `[A-Za-z0-9._-]+` and
/// rejects `".."`.
pub fn validate_gemini_model_name(model: &str) -> AfcResult<()> {
    if model.is_empty() || model.len() > 128 {
        return Err(AfcError::InvalidProtocol(
            "Gemini model name must be between 1 and 128 bytes".to_string(),
        ));
    }
    if model.contains("..") {
        return Err(AfcError::InvalidProtocol(format!(
            "Gemini model name '{model}' must not contain '..'"
        )));
    }
    if !model
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(AfcError::InvalidProtocol(format!(
            "Gemini model name '{model}' contains disallowed characters; expected [A-Za-z0-9._-]+"
        )));
    }
    Ok(())
}

/// Safely constructs and policy-validates the Gemini `generateContent` URL for `model`.
///
/// Accepts either a base origin URL (e.g. `https://generativelanguage.googleapis.com` or
/// `http://127.0.0.1:8787`) or an explicit `/v1beta/models/{model}:generateContent` endpoint.
pub fn build_gemini_endpoint(
    base_endpoint: &str,
    model: &str,
    policy: &EndpointPolicy,
) -> AfcResult<String> {
    validate_gemini_model_name(model)?;

    let trimmed = base_endpoint.trim();
    let parsed_base = Url::parse(trimmed)
        .map_err(|err| AfcError::InvalidProtocol(format!("invalid Gemini base endpoint: {err}")))?;

    if !parsed_base.username().is_empty() || parsed_base.password().is_some() {
        return Err(AfcError::InvalidProtocol(
            "Gemini endpoint must not contain embedded credentials".to_string(),
        ));
    }
    if parsed_base.query().is_some() || parsed_base.fragment().is_some() {
        return Err(AfcError::InvalidProtocol(
            "Gemini endpoint must not contain query parameters or fragments; authenticate via x-goog-api-key header"
                .to_string(),
        ));
    }

    let candidate = if let Some(rest) = parsed_base.path().strip_prefix("/v1beta/models/")
        && let Some(ep_model) = rest.strip_suffix(":generateContent")
    {
        validate_gemini_model_name(ep_model)?;
        if ep_model != model {
            return Err(AfcError::ModelMismatch {
                requested: model.to_string(),
                returned: ep_model.to_string(),
            });
        }
        parsed_base.to_string()
    } else if parsed_base.path().is_empty() || parsed_base.path() == "/" {
        let mut url = parsed_base;
        url.set_path(&format!("/v1beta/models/{model}:generateContent"));
        url.to_string()
    } else {
        return Err(AfcError::InvalidProtocol(format!(
            "Gemini base endpoint path '{}' must be '/' or '/v1beta/models/<model>:generateContent'",
            parsed_base.path()
        )));
    };

    let validated = policy.validate(&candidate).map_err(map_transport_error)?;
    Ok(validated.to_string())
}

/// Pure wire encoding options for [`encode_gemini_request`].
#[derive(Debug, Clone)]
pub struct GeminiWireOptions {
    pub default_max_output_tokens: u32,
    pub supported_efforts: Vec<ReasoningEffort>,
    /// When `true`, `modelVersion` returned by Gemini must equal the requested model verbatim;
    /// when `false` (default), numeric snapshot suffixes (`{requested}-<digit>...`) are also
    /// accepted while cross-family substitutions remain rejected.
    pub strict_model_version: bool,
}

impl Default for GeminiWireOptions {
    fn default() -> Self {
        Self {
            default_max_output_tokens: DEFAULT_GEMINI_MAX_OUTPUT_TOKENS,
            supported_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
            strict_model_version: false,
        }
    }
}

impl GeminiWireOptions {
    pub fn without_reasoning_effort_support(mut self) -> Self {
        self.supported_efforts = Vec::new();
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
}

/// Configuration for [`GeminiGenerateContentAdapter`].
#[derive(Debug, Clone)]
pub struct GeminiConfig {
    pub base_endpoint: String,
    pub endpoint_policy: EndpointPolicy,
    pub api_key: String,
    pub default_max_output_tokens: u32,
    pub timeout: Duration,
    pub supported_efforts: Vec<ReasoningEffort>,
    pub strict_model_version: bool,
}

impl GeminiConfig {
    /// Creates a default fail-closed configuration targeting `https://generativelanguage.googleapis.com`.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_endpoint: DEFAULT_GEMINI_BASE_ENDPOINT.to_string(),
            endpoint_policy: EndpointPolicy::gemini_official(),
            api_key: api_key.into(),
            default_max_output_tokens: DEFAULT_GEMINI_MAX_OUTPUT_TOKENS,
            timeout: DEFAULT_GEMINI_TIMEOUT,
            supported_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
            strict_model_version: false,
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.base_endpoint = endpoint.into();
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

    pub fn without_reasoning_effort_support(mut self) -> Self {
        self.supported_efforts = Vec::new();
        self
    }

    pub fn with_strict_model_version(mut self, strict: bool) -> Self {
        self.strict_model_version = strict;
        self
    }

    pub fn wire_options(&self) -> GeminiWireOptions {
        GeminiWireOptions {
            default_max_output_tokens: self.default_max_output_tokens,
            supported_efforts: self.supported_efforts.clone(),
            strict_model_version: self.strict_model_version,
        }
    }
}

/// Translates a provider-neutral [`TurnRequest`] into a Gemini `generateContent` JSON request body.
///
/// Channel preservation:
/// - `channels.charter` (if present), `channels.protocol`, and `channels.project_context` (if
///   non-empty) are emitted as distinct entries in `systemInstruction.parts` — never merged into
///   one blob, never duplicated, and never demoted into user `contents`.
///
/// Reasoning effort:
/// - Maps `Low` -> `"LOW"`, `Medium` -> `"MEDIUM"`, `High` -> `"HIGH"` inside
///   `generationConfig.thinkingConfig = { includeThoughts: true, thinkingLevel: ... }` when the
///   effort is listed in `options.supported_efforts`.
/// - Fails closed with [`AfcError::UnsupportedReasoningEffort`] when the requested effort is not
///   supported.
pub fn encode_gemini_request(
    request: &TurnRequest,
    options: &GeminiWireOptions,
) -> AfcResult<Value> {
    validate_turn_request(request)?;
    validate_gemini_model_name(&request.model)?;

    if let Some(effort) = request.reasoning_effort
        && !options.supported_efforts.contains(&effort)
    {
        return Err(AfcError::UnsupportedReasoningEffort {
            effort,
            adapter: GEMINI_PROVIDER_ID.to_string(),
            reason: "configured Gemini adapter does not support this reasoning effort".to_string(),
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

    // 3-channel prompt separation inside systemInstruction.parts (zero charter duplication).
    let mut system_parts: Vec<Value> = Vec::with_capacity(3);
    if let Some(charter) = &request.channels.charter {
        system_parts.push(json!({ "text": charter }));
    }
    system_parts.push(json!({ "text": request.channels.protocol }));
    if let Some(project_context) = &request.channels.project_context
        && !project_context.trim().is_empty()
    {
        system_parts.push(json!({ "text": project_context }));
    }

    let contents = encode_gemini_contents(&request.items)?;

    let mut generation_config = Map::new();
    generation_config.insert("maxOutputTokens".to_string(), json!(max_output_tokens));

    if let Some(effort) = request.reasoning_effort {
        let level = match effort {
            ReasoningEffort::Low => "LOW",
            ReasoningEffort::Medium => "MEDIUM",
            ReasoningEffort::High => "HIGH",
        };
        generation_config.insert(
            "thinkingConfig".to_string(),
            json!({
                "includeThoughts": true,
                "thinkingLevel": level,
            }),
        );
    }

    let allowed_functions: Vec<&str> = match request.tool_choice {
        Some(ToolChoicePolicy::FinishOnly) => vec![FINISH_TOOL_NAME],
        None | Some(ToolChoicePolicy::Any) => vec![EXEC_TOOL_NAME, FINISH_TOOL_NAME],
    };

    Ok(json!({
        "systemInstruction": {
            "parts": system_parts,
        },
        "contents": contents,
        "tools": [{
            "functionDeclarations": [
                gemini_exec_declaration(),
                gemini_finish_declaration(),
            ],
        }],
        "toolConfig": {
            "functionCallingConfig": {
                "mode": "ANY",
                "allowedFunctionNames": allowed_functions,
            },
        },
        "generationConfig": Value::Object(generation_config),
    }))
}

fn gemini_exec_declaration() -> Value {
    json!({
        "name": EXEC_TOOL_NAME,
        "description": "Execute a Bash command in a fresh shell rooted at the workspace working directory.",
        "parameters": {
            "type": "OBJECT",
            "properties": {
                "command": {
                    "type": "STRING",
                    "description": "The non-empty Bash command to execute."
                },
                "timeout_secs": {
                    "type": "INTEGER",
                    "description": "Optional per-command timeout in seconds (>= 1), clamped to the operator ceiling."
                }
            },
            "required": ["command"]
        }
    })
}

fn gemini_finish_declaration() -> Value {
    json!({
        "name": FINISH_TOOL_NAME,
        "description": "Complete the task and submit structured summary and verification. Must be the sole tool call in its turn.",
        "parameters": {
            "type": "OBJECT",
            "properties": {
                "summary": {
                    "type": "STRING",
                    "description": "Concise summary of the changes and outcome."
                },
                "verification": {
                    "type": "STRING",
                    "description": "Concrete verification performed (commands run and observed results)."
                },
                "changed_files": {
                    "type": "ARRAY",
                    "items": { "type": "STRING" },
                    "description": "List of changed file paths relative to the working directory."
                }
            },
            "required": ["summary", "verification"]
        }
    })
}

fn encode_gemini_contents(items: &[TurnItem]) -> AfcResult<Vec<Value>> {
    let mut contents: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut call_names: HashMap<String, &'static str> = HashMap::new();
    let mut pending_call_signatures: HashMap<String, String> = HashMap::new();

    // Pre-scan call_ids that exist in items so thought signatures attached to specific
    // functionCall parts re-attach cleanly onto their corresponding functionCall part.
    let mut known_call_ids: HashMap<String, ()> = HashMap::new();
    for item in items {
        if let TurnItem::ToolCall { call_id, .. } = item {
            known_call_ids.insert(call_id.clone(), ());
        }
    }

    let push_part =
        |contents: &mut Vec<(&'static str, Vec<Value>)>, role: &'static str, part: Value| {
            if let Some((last_role, parts)) = contents.last_mut()
                && *last_role == role
            {
                parts.push(part);
            } else {
                contents.push((role, vec![part]));
            }
        };

    for item in items {
        match item {
            TurnItem::Text { role, content } => {
                let wire_role = match role {
                    Role::User => "user",
                    Role::Assistant => "model",
                    Role::System => {
                        return Err(AfcError::InvalidProtocol(
                            "Role::System is forbidden inside TurnItem::Text; use PromptChannels"
                                .to_string(),
                        ));
                    }
                };
                push_part(&mut contents, wire_role, json!({ "text": content }));
            }
            TurnItem::AssistantText { text, .. } => {
                push_part(&mut contents, "model", json!({ "text": text }));
            }
            TurnItem::OpaqueReasoning {
                provider,
                id,
                summary,
                opaque_state,
            } => {
                // Only replay Gemini-scoped opaque reasoning/thought signatures to Gemini.
                if provider != GEMINI_PROVIDER_ID {
                    continue;
                }
                if summary.is_empty()
                    && let (Some(call_id), Some(sig)) = (id, opaque_state)
                    && known_call_ids.contains_key(call_id)
                {
                    pending_call_signatures.insert(call_id.clone(), sig.clone());
                    continue;
                }

                if summary.is_empty() {
                    if let Some(sig) = opaque_state {
                        push_part(
                            &mut contents,
                            "model",
                            json!({
                                "thought": true,
                                "text": "",
                                "thoughtSignature": sig,
                            }),
                        );
                    }
                } else {
                    for (idx, text) in summary.iter().enumerate() {
                        let mut part = json!({
                            "thought": true,
                            "text": text,
                        });
                        if idx == summary.len() - 1
                            && let Some(sig) = opaque_state
                        {
                            part["thoughtSignature"] = json!(sig);
                        }
                        push_part(&mut contents, "model", part);
                    }
                }
            }
            TurnItem::ToolCall { call_id, tool } => {
                let (name, args) = match tool {
                    CodeToolCall::Exec {
                        command,
                        timeout_secs,
                    } => {
                        let mut args = json!({ "command": command });
                        if let Some(secs) = timeout_secs {
                            args["timeout_secs"] = json!(secs);
                        }
                        (EXEC_TOOL_NAME, args)
                    }
                    CodeToolCall::Finish(payload) => (
                        FINISH_TOOL_NAME,
                        json!({
                            "summary": payload.summary,
                            "verification": payload.verification,
                            "changed_files": payload.changed_files,
                        }),
                    ),
                };
                call_names.insert(call_id.clone(), name);

                let mut part = json!({
                    "functionCall": {
                        "id": call_id,
                        "name": name,
                        "args": args,
                    }
                });
                if let Some(sig) = pending_call_signatures.remove(call_id) {
                    part["thoughtSignature"] = json!(sig);
                }
                push_part(&mut contents, "model", part);
            }
            TurnItem::ToolResult { call_id, output } => {
                let name = call_names.get(call_id).copied().ok_or_else(|| {
                    AfcError::InvalidProtocol(format!(
                        "tool result for unknown call_id '{call_id}' cannot be correlated for Gemini functionResponse"
                    ))
                })?;
                let response_obj = match output {
                    Value::Object(_) => output.clone(),
                    other => json!({ "result": other }),
                };
                push_part(
                    &mut contents,
                    "user",
                    json!({
                        "functionResponse": {
                            "id": call_id,
                            "name": name,
                            "response": response_obj,
                        }
                    }),
                );
            }
        }
    }

    Ok(contents
        .into_iter()
        .map(|(role, parts)| json!({ "role": role, "parts": parts }))
        .collect())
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

/// Checks whether a returned Gemini `modelVersion` is compatible with `expected_model`
/// without allowing silent cross-family or cross-tier substitution.
fn model_version_matches(expected: &str, returned: &str, strict: bool) -> bool {
    if returned == expected {
        return true;
    }
    if strict {
        return false;
    }
    // Permit official numeric snapshot suffixes (e.g. `gemini-4-carbon-001` for `gemini-4-carbon`),
    // while rejecting cross-family/tier substitutions like `gemini-4-hydrogen` or `gemini-4-carbon-lite`.
    if let Some(rest) = returned.strip_prefix(expected)
        && let Some(suffix) = rest.strip_prefix('-')
    {
        return suffix.bytes().next().is_some_and(|b| b.is_ascii_digit());
    }
    false
}

/// Fail-closed decoder from a Gemini `generateContent` JSON body into a canonical [`TurnResponse`].
///
/// Rejects:
/// - incompatible `modelVersion` (if returned) -> [`AfcError::ModelMismatch`],
/// - missing/empty `candidates`, prompt blocks, or `finishReason != "STOP"` ->
///   [`AfcError::IncompleteResponse`] / [`AfcError::InvalidProtocol`],
/// - unknown tools, extra/invalid tool arguments, non-tool/empty outputs, or `finish` combined
///   with any other tool call -> [`AfcError::InvalidProtocol`].
pub fn decode_gemini_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    decode_gemini_response_with_options(raw, expected_model, &GeminiWireOptions::default(), None)
}

/// Same as [`decode_gemini_response`] with explicit [`GeminiWireOptions`] and an optional
/// monotonic turn salt used when Gemini omits `functionCall.id` and `responseId`.
pub fn decode_gemini_response_with_options(
    raw: &Value,
    expected_model: &str,
    options: &GeminiWireOptions,
    turn_salt: Option<u64>,
) -> AfcResult<TurnResponse> {
    validate_gemini_model_name(expected_model)?;

    let reported_model = raw.get("modelVersion").and_then(Value::as_str);
    if let Some(version) = reported_model
        && !model_version_matches(expected_model, version, options.strict_model_version)
    {
        return Err(AfcError::ModelMismatch {
            requested: expected_model.to_string(),
            returned: version.to_string(),
        });
    }

    let candidates = raw.get("candidates").and_then(Value::as_array);
    let Some(candidates) = candidates else {
        if let Some(reason) = raw
            .get("promptFeedback")
            .and_then(|f| f.get("blockReason"))
            .and_then(Value::as_str)
        {
            return Err(AfcError::IncompleteResponse {
                stop_reason: StopReason::ContentFilter,
                message: format!("Gemini blocked prompt with reason '{reason}'"),
            });
        }
        return Err(AfcError::InvalidProtocol(
            "Gemini response is missing 'candidates' array".to_string(),
        ));
    };

    let candidate = candidates.first().ok_or_else(|| {
        AfcError::InvalidProtocol("Gemini response returned an empty 'candidates' array".into())
    })?;

    let finish_reason = candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");

    if finish_reason != "STOP" {
        let stop_reason = match finish_reason {
            "MAX_TOKENS" => StopReason::MaxTokens,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
                StopReason::ContentFilter
            }
            "MALFORMED_FUNCTION_CALL" => {
                return Err(AfcError::InvalidProtocol(
                    "Gemini reported finishReason 'MALFORMED_FUNCTION_CALL'".to_string(),
                ));
            }
            other => StopReason::Other(other.to_string()),
        };
        return Err(AfcError::IncompleteResponse {
            stop_reason,
            message: format!("Gemini finishReason was '{finish_reason}', expected 'STOP'"),
        });
    }

    let parts = candidate
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AfcError::InvalidProtocol("Gemini candidate is missing 'content.parts' array".into())
        })?;

    if parts.is_empty() {
        return Err(AfcError::InvalidProtocol(
            "Gemini candidate returned an empty 'content.parts' array".into(),
        ));
    }

    let response_id = raw
        .get("responseId")
        .and_then(Value::as_str)
        .map(String::from);
    let id_prefix = build_deterministic_call_prefix(response_id.as_deref(), turn_salt);

    let mut items: Vec<TurnItem> = Vec::with_capacity(parts.len());

    for (part_idx, part) in parts.iter().enumerate() {
        let obj = part.as_object().ok_or_else(|| {
            AfcError::InvalidProtocol("Gemini content part must be a JSON object".to_string())
        })?;

        let is_thought = obj.get("thought").and_then(Value::as_bool).unwrap_or(false);
        let thought_sig = obj
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .map(String::from);

        if is_thought {
            let summary = match obj.get("text").and_then(Value::as_str) {
                Some(text) if !text.is_empty() => vec![text.to_string()],
                _ => Vec::new(),
            };
            items.push(TurnItem::OpaqueReasoning {
                provider: GEMINI_PROVIDER_ID.to_string(),
                id: None,
                summary,
                opaque_state: thought_sig,
            });
            continue;
        }

        if let Some(fc) = obj.get("functionCall") {
            let fc_obj = fc.as_object().ok_or_else(|| {
                AfcError::InvalidProtocol("Gemini 'functionCall' must be a JSON object".to_string())
            })?;
            let name = fc_obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                AfcError::InvalidProtocol("Gemini functionCall missing string 'name'".to_string())
            })?;

            let call_id = match fc_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(explicit) => explicit.to_string(),
                None => format!("{id_prefix}_{}", part_idx + 1),
            };

            let args_value = fc_obj
                .get("args")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));

            let tool = match name {
                EXEC_TOOL_NAME => {
                    let parsed: ExecWireArgs =
                        serde_json::from_value(args_value).map_err(|err| {
                            AfcError::InvalidProtocol(format!(
                                "invalid strict JSON arguments for Gemini 'exec': {err}"
                            ))
                        })?;
                    CodeToolCall::Exec {
                        command: parsed.command,
                        timeout_secs: parsed.timeout_secs,
                    }
                }
                FINISH_TOOL_NAME => {
                    let parsed: FinishWireArgs =
                        serde_json::from_value(args_value).map_err(|err| {
                            AfcError::InvalidProtocol(format!(
                                "invalid strict JSON arguments for Gemini 'finish': {err}"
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
                        "Gemini tool '{other}' is outside the bounded code space (expected exec or finish)"
                    )));
                }
            };

            if let Some(sig) = thought_sig {
                items.push(TurnItem::OpaqueReasoning {
                    provider: GEMINI_PROVIDER_ID.to_string(),
                    id: Some(call_id.clone()),
                    summary: Vec::new(),
                    opaque_state: Some(sig),
                });
            }

            items.push(TurnItem::ToolCall { call_id, tool });
            continue;
        }

        if let Some(text) = obj.get("text").and_then(Value::as_str) {
            if let Some(sig) = thought_sig {
                items.push(TurnItem::OpaqueReasoning {
                    provider: GEMINI_PROVIDER_ID.to_string(),
                    id: None,
                    summary: Vec::new(),
                    opaque_state: Some(sig),
                });
            }
            items.push(TurnItem::AssistantText {
                text: text.to_string(),
                phase: None,
            });
            continue;
        }

        return Err(AfcError::InvalidProtocol(
            "unsupported Gemini content part (expected thought, functionCall, or text)".to_string(),
        ));
    }

    // Enforce core bounded code-space invariants (at least one valid tool call,
    // unique call_ids, non-empty exec/finish fields, finish sole tool call).
    parse_turn_output(&items)?;

    let usage = raw.get("usageMetadata").and_then(decode_gemini_usage);

    // Return `expected_model` as the canonical confirmed model (or exact match) so
    // `run_code_agent`'s strict model equality check accepts validated snapshot versions
    // while cross-family mismatches were already rejected above.
    Ok(TurnResponse {
        model: expected_model.to_string(),
        items,
        stop_reason: StopReason::Completed,
        usage,
        request_id: response_id,
        charter_receipt: None,
        provider: Some(GEMINI_PROVIDER_ID.to_string()),
    })
}

fn build_deterministic_call_prefix(response_id: Option<&str>, turn_salt: Option<u64>) -> String {
    let sanitized_resp: Option<String> = response_id.map(|raw| {
        raw.bytes()
            .filter(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .take(48)
            .map(char::from)
            .collect::<String>()
    });

    match (sanitized_resp.filter(|s| !s.is_empty()), turn_salt) {
        (Some(resp), Some(salt)) => format!("gemini_{resp}_t{salt}"),
        (Some(resp), None) => format!("gemini_{resp}"),
        (None, Some(salt)) => format!("gemini_call_t{salt}"),
        (None, None) => "gemini_call".to_string(),
    }
}

fn decode_gemini_usage(value: &Value) -> Option<TokenUsage> {
    let input_tokens = value.get("promptTokenCount")?.as_u64()?;
    let output_tokens = value.get("candidatesTokenCount").and_then(Value::as_u64)?;
    let reasoning_tokens = value.get("thoughtsTokenCount").and_then(Value::as_u64);
    let cached_input_tokens = value.get("cachedContentTokenCount").and_then(Value::as_u64);
    let total_tokens = value.get("totalTokenCount").and_then(Value::as_u64);
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cached_input_tokens,
        total_tokens,
    })
}

/// Fail-closed HTTP adapter targeting Google's Gemini `generateContent` API.
pub struct GeminiGenerateContentAdapter<T: HttpTransport = ReqwestTransport> {
    config: GeminiConfig,
    transport: T,
    turn_counter: AtomicU64,
}

impl GeminiGenerateContentAdapter<ReqwestTransport> {
    /// Creates an adapter backed by [`ReqwestTransport`] (redirects disabled, no retries).
    pub fn new(config: GeminiConfig) -> AfcResult<Self> {
        let transport = ReqwestTransport::new().map_err(map_transport_error)?;
        Self::with_transport(config, transport)
    }
}

impl<T: HttpTransport> GeminiGenerateContentAdapter<T> {
    /// Creates an adapter with an injected [`HttpTransport`] for offline testing.
    pub fn with_transport(config: GeminiConfig, transport: T) -> AfcResult<Self> {
        if config.api_key.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "Gemini adapter requires a non-empty API key".to_string(),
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
        // Fail fast on malformed or disallowed base endpoints even before the first turn.
        let probe_model = Url::parse(config.base_endpoint.trim())
            .ok()
            .and_then(|u| {
                u.path()
                    .strip_prefix("/v1beta/models/")
                    .and_then(|r| r.strip_suffix(":generateContent"))
                    .map(String::from)
            })
            .unwrap_or_else(|| "model-validation-probe".to_string());
        build_gemini_endpoint(&config.base_endpoint, &probe_model, &config.endpoint_policy)?;

        Ok(Self {
            config,
            transport,
            turn_counter: AtomicU64::new(0),
        })
    }

    /// Resolves and policy-validates the concrete `generateContent` URL for `model`.
    pub fn endpoint_for_model(&self, model: &str) -> AfcResult<String> {
        build_gemini_endpoint(
            &self.config.base_endpoint,
            model,
            &self.config.endpoint_policy,
        )
    }
}

#[async_trait]
impl<T: HttpTransport + 'static> ModelClient for GeminiGenerateContentAdapter<T> {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let wire_opts = self.config.wire_options();
        let endpoint = self.endpoint_for_model(&request.model)?;
        let payload = encode_gemini_request(request, &wire_opts)?;
        let body = serde_json::to_vec(&payload).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize Gemini wire payload: {err}"))
        })?;

        // Authenticate strictly via the `x-goog-api-key` HTTP header (never `?key=`).
        let http_req = HttpRequest::post_json(&endpoint, body, self.config.timeout)
            .with_header("x-goog-api-key", &self.config.api_key);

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
                    "Gemini authentication failed (HTTP {status}): {detail}"
                )),
                429 | 500..=599 => AfcError::Transport {
                    retryable: true,
                    message: format!("Gemini returned HTTP {status}: {detail}"),
                },
                _ => AfcError::Transport {
                    retryable: false,
                    message: format!("Gemini returned HTTP {status}: {detail}"),
                },
            });
        }

        let raw: Value = serde_json::from_slice(&response.body).map_err(|err| {
            AfcError::InvalidProtocol(format!("Gemini returned invalid JSON: {err}"))
        })?;

        let turn_seq = self.turn_counter.fetch_add(1, Ordering::SeqCst) + 1;
        decode_gemini_response_with_options(&raw, &request.model, &wire_opts, Some(turn_seq))
    }
}

fn map_transport_error(err: TransportError) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => AfcError::InvalidProtocol(msg),
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: true,
            message: format!("Gemini request timed out: {msg}"),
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
