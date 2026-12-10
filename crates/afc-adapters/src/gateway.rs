//! Generic HTTP gateway protocol and fail-closed [`ModelClient`] adapter.
//!
//! Designed with zero proprietary coupling: endpoint allowlists, session identity
//! validation, model names, token limits, and UTF-8 request byte budgets are all
//! caller-configurable. Three-channel prompt separation (`PromptChannels`) and
//! explicit `ReasoningEffort` flow intact across the wire without demoting
//! `system` messages or duplicating charters.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use afc_charter::{CharterAuthorityMode, CharterReceipt};
use afc_core::{
    AfcError, AfcResult, CONTRACT_VERSION, CharterReceiptRef, ModelClient, PromptChannels,
    ReasoningEffort, StopReason, TokenUsage, ToolChoicePolicy, TurnItem, TurnRequest, TurnResponse,
    async_trait, finish_tool_json_schema, models_match, parse_turn_output, validate_turn_request,
};
use serde::{Deserialize, Serialize};

use crate::transport::{
    EndpointPolicy, HeaderAlertCallback, HttpRequest, HttpTransport, ReqwestTransport,
    TransportError, notify_response_alerts, validate_http_header,
};

/// Default request envelope UTF-8 byte ceiling (configurable via [`GatewayConfig`]).
pub const DEFAULT_GATEWAY_MAX_REQUEST_BYTES: usize = 512 * 1024;
/// Default max output tokens requested when `TurnRequest::max_output_tokens` is omitted.
pub const DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS: u32 = 8_192;
/// Default gateway HTTP timeout.
pub const DEFAULT_GATEWAY_TIMEOUT: Duration = Duration::from_secs(120);

/// Configurable validation policy for caller/session identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdPolicy {
    pub min_len: usize,
    pub max_len: usize,
    pub required_prefix: Option<String>,
}

impl Default for SessionIdPolicy {
    fn default() -> Self {
        Self::non_empty_ascii(128)
    }
}

impl SessionIdPolicy {
    /// Accepts any non-empty printable ASCII identifier (`[A-Za-z0-9_.:/-]`) up to `max_len`.
    pub fn non_empty_ascii(max_len: usize) -> Self {
        Self {
            min_len: 1,
            max_len: max_len.max(1),
            required_prefix: None,
        }
    }

    /// Requires a deployment-specified prefix (for example `"run-"` or `"ws-"`).
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.required_prefix = Some(prefix.into());
        self
    }

    pub fn validate(&self, session_id: &str) -> AfcResult<()> {
        let len = session_id.len();
        if len < self.min_len || len > self.max_len {
            return Err(AfcError::InvalidProtocol(format!(
                "session_id length {len} outside permitted bounds {}..={}",
                self.min_len, self.max_len
            )));
        }
        if !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
        {
            return Err(AfcError::InvalidProtocol(format!(
                "session_id '{session_id}' contains disallowed characters"
            )));
        }
        if let Some(prefix) = &self.required_prefix
            && !session_id.starts_with(prefix)
        {
            return Err(AfcError::InvalidProtocol(format!(
                "session_id '{session_id}' must start with '{prefix}'"
            )));
        }
        Ok(())
    }
}

/// Wire request body exchanged between [`GatewayAdapter`] and [`crate::handler::TurnHandler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayTurnRequest {
    pub contract_version: String,
    pub session_id: String,
    pub model: String,
    pub channels: PromptChannels,
    pub items: Vec<TurnItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,
    pub max_output_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoicePolicy>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// Wire response body returned on HTTP 200 by [`crate::handler::TurnHandler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayTurnResponse {
    pub contract_version: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_model: Option<String>,
    pub provider: String,
    pub stop_reason: StopReason,
    pub items: Vec<TurnItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub request_id: String,
    pub charter_receipt: CharterReceiptRef,
}

/// Structured JSON error payload returned by [`crate::handler::TurnHandler`] on non-2xx statuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayErrorBody {
    pub contract_version: String,
    pub error_code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

/// Configuration for [`GatewayAdapter`].
#[derive(Clone)]
pub struct GatewayConfig {
    pub endpoint: String,
    pub endpoint_policy: EndpointPolicy,
    pub bearer_token: String,
    pub session_id: String,
    pub session_id_policy: SessionIdPolicy,
    pub default_max_output_tokens: u32,
    pub max_request_bytes: usize,
    pub timeout: Duration,
    pub authority_mode: CharterAuthorityMode,
    pub supported_efforts: Vec<ReasoningEffort>,
    pub require_charter_sha256: bool,
    pub extra_headers: BTreeMap<String, String>,
    pub response_alert_header: Option<String>,
    pub alert_observer: Option<HeaderAlertCallback>,
    pub finish_only_as_tools_list: bool,
}

impl std::fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("endpoint", &self.endpoint)
            .field("endpoint_policy", &self.endpoint_policy)
            .field("bearer_token", &"[REDACTED]")
            .field("session_id", &self.session_id)
            .field("session_id_policy", &self.session_id_policy)
            .field("default_max_output_tokens", &self.default_max_output_tokens)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("timeout", &self.timeout)
            .field("authority_mode", &self.authority_mode)
            .field("supported_efforts", &self.supported_efforts)
            .field("require_charter_sha256", &self.require_charter_sha256)
            .field("extra_headers", &self.extra_headers)
            .field("response_alert_header", &self.response_alert_header)
            .field("finish_only_as_tools_list", &self.finish_only_as_tools_list)
            .finish()
    }
}

impl GatewayConfig {
    /// Creates a new gateway configuration with explicit endpoint allowlist policy,
    /// bearer credential, and caller-defined session identifier.
    pub fn new(
        endpoint: impl Into<String>,
        endpoint_policy: EndpointPolicy,
        bearer_token: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            endpoint_policy,
            bearer_token: bearer_token.into(),
            session_id: session_id.into(),
            session_id_policy: SessionIdPolicy::default(),
            default_max_output_tokens: DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
            max_request_bytes: DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
            timeout: DEFAULT_GATEWAY_TIMEOUT,
            authority_mode: CharterAuthorityMode::ServerResolved,
            supported_efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
            require_charter_sha256: true,
            extra_headers: BTreeMap::new(),
            response_alert_header: None,
            alert_observer: None,
            finish_only_as_tools_list: false,
        }
    }

    pub fn with_session_id_policy(mut self, policy: SessionIdPolicy) -> Self {
        self.session_id_policy = policy;
        self
    }

    pub fn with_default_max_output_tokens(mut self, tokens: u32) -> Self {
        self.default_max_output_tokens = tokens;
        self
    }

    pub fn with_max_request_bytes(mut self, max_bytes: usize) -> Self {
        self.max_request_bytes = max_bytes;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_authority_mode(mut self, mode: CharterAuthorityMode) -> Self {
        self.authority_mode = mode;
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

    pub fn with_require_charter_sha256(mut self, required: bool) -> Self {
        self.require_charter_sha256 = required;
        self
    }

    pub fn with_header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> AfcResult<Self> {
        let (k, v) =
            validate_http_header(name.as_ref(), value.as_ref()).map_err(map_transport_error)?;
        self.extra_headers.insert(k, v);
        Ok(self)
    }

    pub fn with_header_alert_observer(
        mut self,
        header_name: impl Into<String>,
        observer: HeaderAlertCallback,
    ) -> Self {
        self.response_alert_header = Some(header_name.into());
        self.alert_observer = Some(observer);
        self
    }

    pub fn with_finish_only_as_tools_list(mut self, enabled: bool) -> Self {
        self.finish_only_as_tools_list = enabled;
        self
    }
}

/// Generic, fail-closed HTTP gateway client implementing [`ModelClient`].
pub struct GatewayAdapter {
    config: GatewayConfig,
    validated_endpoint: String,
    transport: Arc<dyn HttpTransport>,
}

impl GatewayAdapter {
    /// Creates a gateway client backed by [`ReqwestTransport`] (redirects disabled, no retries).
    pub fn new(config: GatewayConfig) -> AfcResult<Self> {
        let transport = ReqwestTransport::new().map_err(map_transport_error)?;
        Self::with_transport(config, Arc::new(transport))
    }

    /// Creates a gateway client with an injected [`HttpTransport`] (ideal for offline tests).
    pub fn with_transport(
        config: GatewayConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.bearer_token.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "gateway adapter requires a non-empty bearer token".to_string(),
            ));
        }
        config.session_id_policy.validate(&config.session_id)?;
        if config.default_max_output_tokens == 0 {
            return Err(AfcError::InvalidProtocol(
                "default_max_output_tokens must be greater than 0".to_string(),
            ));
        }
        if config.max_request_bytes == 0 {
            return Err(AfcError::InvalidProtocol(
                "max_request_bytes must be greater than 0".to_string(),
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
        for (name, value) in &config.extra_headers {
            validate_http_header(name, value).map_err(map_transport_error)?;
        }

        Ok(Self {
            config,
            validated_endpoint: parsed.to_string(),
            transport,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.validated_endpoint
    }

    pub fn max_request_bytes(&self) -> usize {
        self.config.max_request_bytes
    }

    /// Encodes a canonical [`TurnRequest`] into the gateway wire JSON bytes without sending.
    pub fn encode_envelope(&self, request: &TurnRequest) -> AfcResult<Vec<u8>> {
        validate_turn_request(request)?;

        match self.config.authority_mode {
            CharterAuthorityMode::ServerResolved => {
                if request.channels.charter.is_some() {
                    return Err(AfcError::InvalidProtocol(
                        "client must omit channels.charter in ServerResolved mode so the gateway injects the authoritative charter without duplication"
                            .to_string(),
                    ));
                }
            }
            CharterAuthorityMode::ClientBundled => {
                if request.channels.charter.is_none() {
                    return Err(AfcError::InvalidProtocol(
                        "channels.charter is required in ClientBundled mode".to_string(),
                    ));
                }
            }
        }

        let max_output_tokens = request
            .max_output_tokens
            .unwrap_or(self.config.default_max_output_tokens);
        if max_output_tokens == 0 {
            return Err(AfcError::InvalidProtocol(
                "max_output_tokens must be greater than 0".to_string(),
            ));
        }

        let (tools, tool_choice) = if self.config.finish_only_as_tools_list
            && request.tool_choice == Some(ToolChoicePolicy::FinishOnly)
        {
            (Some(vec![finish_tool_json_schema()]), None)
        } else {
            (None, request.tool_choice)
        };

        let wire = GatewayTurnRequest {
            contract_version: CONTRACT_VERSION.to_string(),
            session_id: self.config.session_id.clone(),
            model: request.model.clone(),
            channels: request.channels.clone(),
            items: request.items.clone(),
            tools,
            max_output_tokens,
            reasoning_effort: request.reasoning_effort,
            tool_choice,
            metadata: request.metadata.clone(),
        };

        serde_json::to_vec(&wire).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to serialize gateway request: {err}"))
        })
    }
}

#[async_trait]
impl ModelClient for GatewayAdapter {
    fn context_fits(&self, request: &TurnRequest) -> bool {
        self.encode_envelope(request)
            .is_ok_and(|bytes| bytes.len() <= self.config.max_request_bytes)
    }

    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        if let Some(effort) = request.reasoning_effort
            && !self.config.supported_efforts.contains(&effort)
        {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: "gateway".to_string(),
                reason: "gateway adapter is configured without support for this reasoning effort"
                    .to_string(),
            });
        }

        let body = self.encode_envelope(request)?;
        if body.len() > self.config.max_request_bytes {
            return Err(AfcError::BudgetExceeded {
                actual_bytes: body.len(),
                max_bytes: self.config.max_request_bytes,
                message: "gateway request exceeds configured UTF-8 byte budget; no request sent"
                    .to_string(),
            });
        }

        let mut http_req =
            HttpRequest::post_json(&self.validated_endpoint, body, self.config.timeout)
                .with_bearer_token(&self.config.bearer_token);
        for (name, value) in &self.config.extra_headers {
            http_req = http_req.with_header(name.clone(), value.clone());
        }

        let response = self
            .transport
            .send(http_req)
            .await
            .map_err(map_transport_error)?;

        notify_response_alerts(
            &response.headers,
            self.config.response_alert_header.as_deref(),
            self.config.alert_observer.as_ref(),
        );

        if response.is_redirect() {
            return Err(AfcError::Transport {
                retryable: false,
                message: format!(
                    "refusing HTTP {} redirect response from gateway to prevent cross-origin credential leakage",
                    response.status
                ),
            });
        }

        if !response.is_success() {
            return Err(map_gateway_http_error(
                response.status,
                &response.body,
                request,
            ));
        }

        let wire: GatewayTurnResponse = serde_json::from_slice(&response.body).map_err(|err| {
            AfcError::InvalidProtocol(format!("gateway returned invalid JSON response: {err}"))
        })?;

        if wire.contract_version != CONTRACT_VERSION {
            return Err(AfcError::InvalidProtocol(format!(
                "gateway contract_version mismatch: expected '{CONTRACT_VERSION}', got '{}'",
                wire.contract_version
            )));
        }

        if !models_match(&request.model, &wire.model) {
            return Err(AfcError::ModelMismatch {
                requested: request.model.clone(),
                returned: wire.model,
            });
        }

        let effective_model = if let Some(confirmed) = wire
            .confirmed_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !models_match(&request.model, confirmed) {
                return Err(AfcError::ModelMismatch {
                    requested: request.model.clone(),
                    returned: confirmed.to_string(),
                });
            }
            confirmed.to_string()
        } else {
            wire.model
        };

        if !wire.stop_reason.is_completed() {
            return Err(AfcError::IncompleteResponse {
                stop_reason: wire.stop_reason,
                message: "gateway reported a non-completed stop_reason; refusing execution"
                    .to_string(),
            });
        }

        if wire.charter_receipt.id.trim().is_empty()
            || wire.charter_receipt.revision.trim().is_empty()
        {
            return Err(AfcError::InvalidProtocol(
                "gateway response is missing governing charter id or revision".to_string(),
            ));
        }

        if self.config.require_charter_sha256 {
            let valid = wire
                .charter_receipt
                .sha256
                .as_deref()
                .is_some_and(CharterReceipt::is_valid_sha256_hex);
            if !valid {
                return Err(AfcError::InvalidProtocol(
                    "gateway response is missing a valid SHA-256 charter receipt digest"
                        .to_string(),
                ));
            }
        }

        parse_turn_output(&wire.items)?;

        Ok(TurnResponse {
            model: effective_model,
            items: wire.items,
            stop_reason: wire.stop_reason,
            usage: wire.usage,
            request_id: Some(wire.request_id),
            charter_receipt: Some(wire.charter_receipt),
            provider: Some(wire.provider),
        })
    }
}

fn map_gateway_http_error(status: u16, body: &[u8], request: &TurnRequest) -> AfcError {
    let parsed = serde_json::from_slice::<GatewayErrorBody>(body).ok();
    let code = parsed
        .as_ref()
        .map(|b| b.error_code.as_str())
        .unwrap_or("unknown");
    let message = parsed
        .as_ref()
        .map(|b| b.message.clone())
        .unwrap_or_else(|| format!("gateway returned HTTP {status}"));
    let retryable = parsed
        .as_ref()
        .map(|b| b.retryable)
        .unwrap_or(status == 429 || status == 503);

    match (status, code) {
        (401, _) => AfcError::Unauthorized(message),
        (403, _) => AfcError::CharterDenied(message),
        (400, "unsupported_reasoning_effort") => AfcError::UnsupportedReasoningEffort {
            effort: request.reasoning_effort.unwrap_or(ReasoningEffort::Medium),
            adapter: "gateway".to_string(),
            reason: message,
        },
        (400, _) => AfcError::InvalidProtocol(message),
        (413, _) => AfcError::BudgetExceeded {
            actual_bytes: 0,
            max_bytes: 0,
            message,
        },
        (502, "model_mismatch") => AfcError::ModelMismatch {
            requested: request.model.clone(),
            returned: message,
        },
        (502, "incomplete_response") => AfcError::IncompleteResponse {
            stop_reason: StopReason::Incomplete,
            message,
        },
        _ => AfcError::Transport {
            retryable,
            message: format!("HTTP {status} ({code}): {message}"),
        },
    }
}

fn map_transport_error(err: TransportError) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => AfcError::InvalidProtocol(msg),
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: true,
            message: format!("gateway request timed out: {msg}"),
        },
        TransportError::Network { retryable, message } => {
            AfcError::Transport { retryable, message }
        }
    }
}
