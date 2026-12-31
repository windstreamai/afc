//! Generic HTTP gateway protocol and fail-closed [`ModelClient`] adapter.
//!
//! Designed with zero proprietary coupling: endpoint allowlists, session identity
//! validation, model names, token limits, and UTF-8 request byte budgets are all
//! caller-configurable. Three-channel prompt separation (`PromptChannels`) and
//! explicit `ReasoningEffort` flow intact across the wire without demoting
//! `system` messages or duplicating charters.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afc_charter::{CharterAuthorityMode, CharterReceipt};
use afc_core::{
    AfcError, AfcResult, CONTRACT_VERSION, CharterReceiptRef, ModelClient, PromptChannels,
    ReasoningEffort, SecretRedactor, StopReason, TokenUsage, ToolChoicePolicy, TurnItem,
    TurnRequest, TurnResponse, async_trait, finish_tool_json_schema, models_match,
    parse_turn_output, validate_turn_request,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::transport::{
    EndpointPolicy, HeaderAlertCallback, HttpRequest, HttpTransport, ReqwestTransport,
    TransportError, notify_response_alerts, sanitize_terminal_text, validate_http_header,
};

/// Default request envelope UTF-8 byte ceiling (configurable via [`GatewayConfig`]).
pub const DEFAULT_GATEWAY_MAX_REQUEST_BYTES: usize = 512 * 1024;
/// Default max output tokens requested when `TurnRequest::max_output_tokens` is omitted.
pub const DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS: u32 = 16_384;
/// Effort-scaled max output tokens for `high`/`xhigh` turns (and `TurnHandlerConfig` default limit).
pub const DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS: u32 = 32_768;
/// Effort-scaled single-turn output token ceiling (`high`/`xhigh` share output budget with reasoning).
#[must_use]
pub const fn gateway_max_output_tokens_for_effort(effort: Option<ReasoningEffort>) -> u32 {
    match effort {
        Some(ReasoningEffort::High | ReasoningEffort::XHigh) => {
            DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS
        }
        _ => DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
    }
}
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

fn deserialize_units_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected string or integer units, got {other}"
        ))),
    }
}

/// Pre-formatted metered credit and currency quantity (`{ units, usd }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeteredAmount {
    #[serde(deserialize_with = "deserialize_units_string")]
    pub units: String,
    pub usd: String,
}

/// Optional in-band per-turn and cumulative run spend telemetry returned by metered gateways.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GatewayTurnBilling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_cogs: Option<MeteredAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_spent: Option<MeteredAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_remaining: Option<MeteredAmount>,
}

/// Callback invoked whenever a gateway turn response includes [`GatewayTurnBilling`].
pub type TurnBillingCallback = Arc<dyn Fn(&GatewayTurnBilling) + Send + Sync>;

const MAX_BILLING_URL_BYTES: usize = 512;
static ADAPTER_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_adapter_instance_salt() -> String {
    let seq = ADAPTER_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}-{seq:x}")
}

/// Sanitizes an optional HTTPS billing management URL from a structured `402` error body.
pub(crate) fn sanitize_billing_url(raw: Option<&str>, redactor: &SecretRedactor) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_BILLING_URL_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.host_str().is_none()
    {
        return None;
    }
    let normalized = parsed.to_string();
    let redacted = redactor.redact(&normalized);
    if redacted != normalized || redacted.len() > MAX_BILLING_URL_BYTES {
        return None;
    }
    Some(normalized)
}

pub(crate) fn append_billing_url_on_402(
    status: u16,
    message: String,
    billing_url: Option<&str>,
    redactor: &SecretRedactor,
) -> String {
    if status != 402 {
        return message;
    }
    match sanitize_billing_url(billing_url, redactor) {
        Some(url) if !message.contains(&url) => format!("{message} (manage billing: {url})"),
        _ => message,
    }
}

/// Derives a deterministic per-turn request identifier that stays identical across
/// transport-level retries of the same turn while changing on every new agent step.
pub fn derive_turn_request_id(session_id: &str, request: &TurnRequest) -> String {
    derive_turn_request_id_salted(session_id, None, request)
}

fn derive_turn_request_id_salted(
    session_id: &str,
    adapter_salt: Option<&str>,
    request: &TurnRequest,
) -> String {
    if let Some(explicit) = request
        .metadata
        .get("request_id")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 112
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        })
    {
        return if request.items.len() <= 1 {
            explicit.to_string()
        } else {
            format!("{explicit}-items-{}", request.items.len())
        };
    }

    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    if let Some(salt) = adapter_salt {
        hasher.update(salt.as_bytes());
    }
    hasher.update([0]);
    hasher.update(request.model.as_bytes());
    hasher.update([0]);
    if let Ok(envelope_bytes) = serde_json::to_vec(&(
        &request.channels,
        &request.items,
        &request.tool_choice,
        &request.reasoning_effort,
        &request.max_output_tokens,
    )) {
        hasher.update(&envelope_bytes);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("afc-turn-{hex}")
}

/// Wire request body exchanged between [`GatewayAdapter`] and [`crate::handler::TurnHandler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayTurnRequest {
    pub contract_version: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<GatewayTurnBilling>,
}

/// Structured JSON error payload returned by [`crate::handler::TurnHandler`] on non-2xx statuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayErrorBody {
    pub contract_version: String,
    pub error_code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_url: Option<String>,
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
    pub billing_observer: Option<TurnBillingCallback>,
    pub finish_only_as_tools_list: bool,
    pub send_turn_request_id: bool,
    pub redactor: SecretRedactor,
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
            .field("send_turn_request_id", &self.send_turn_request_id)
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
        let token = bearer_token.into();
        let redactor = SecretRedactor::with_secrets([token.as_str()]);
        Self {
            endpoint: endpoint.into(),
            endpoint_policy,
            bearer_token: token,
            session_id: session_id.into(),
            session_id_policy: SessionIdPolicy::default(),
            default_max_output_tokens: DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
            max_request_bytes: DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
            timeout: DEFAULT_GATEWAY_TIMEOUT,
            authority_mode: CharterAuthorityMode::ServerResolved,
            supported_efforts: ReasoningEffort::ALL.to_vec(),
            require_charter_sha256: true,
            extra_headers: BTreeMap::new(),
            response_alert_header: None,
            alert_observer: None,
            billing_observer: None,
            finish_only_as_tools_list: false,
            send_turn_request_id: true,
            redactor,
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
        let (k, v) = validate_http_header(name.as_ref(), value.as_ref())
            .map_err(|e| map_transport_error(e, &self.redactor))?;
        self.extra_headers.insert(k, v);
        Ok(self)
    }

    pub fn with_redactor(mut self, mut redactor: SecretRedactor) -> Self {
        redactor.register_secret(self.bearer_token.clone());
        self.redactor = redactor;
        self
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

    pub fn with_billing_observer(mut self, observer: TurnBillingCallback) -> Self {
        self.billing_observer = Some(observer);
        self
    }

    pub fn with_finish_only_as_tools_list(mut self, enabled: bool) -> Self {
        self.finish_only_as_tools_list = enabled;
        self
    }

    pub fn with_turn_request_id(mut self, enabled: bool) -> Self {
        self.send_turn_request_id = enabled;
        self
    }
}

/// Generic, fail-closed HTTP gateway client implementing [`ModelClient`].
pub struct GatewayAdapter {
    config: GatewayConfig,
    validated_endpoint: String,
    transport: Arc<dyn HttpTransport>,
    instance_salt: String,
}

impl GatewayAdapter {
    /// Creates a gateway client backed by [`ReqwestTransport`] (redirects disabled, no retries).
    pub fn new(config: GatewayConfig) -> AfcResult<Self> {
        let transport =
            ReqwestTransport::new().map_err(|e| map_transport_error(e, &config.redactor))?;
        Self::with_transport(config, Arc::new(transport))
    }

    /// Creates a gateway client with an injected [`HttpTransport`] (ideal for offline tests).
    pub fn with_transport(
        mut config: GatewayConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.bearer_token.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "gateway adapter requires a non-empty bearer token".to_string(),
            ));
        }
        config.redactor.register_secret(config.bearer_token.clone());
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
            .map_err(|e| map_transport_error(e, &config.redactor))?;
        for (name, value) in &config.extra_headers {
            validate_http_header(name, value)
                .map_err(|e| map_transport_error(e, &config.redactor))?;
        }

        Ok(Self {
            config,
            validated_endpoint: parsed.to_string(),
            transport,
            instance_salt: next_adapter_instance_salt(),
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

        let max_output_tokens = request.max_output_tokens.unwrap_or_else(|| {
            if self.config.default_max_output_tokens == DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS {
                gateway_max_output_tokens_for_effort(request.reasoning_effort)
            } else {
                self.config.default_max_output_tokens
            }
        });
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

        let request_id = self.config.send_turn_request_id.then(|| {
            derive_turn_request_id_salted(
                &self.config.session_id,
                Some(&self.instance_salt),
                request,
            )
        });

        let wire = GatewayTurnRequest {
            contract_version: CONTRACT_VERSION.to_string(),
            session_id: self.config.session_id.clone(),
            request_id,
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
            .map_err(|e| map_transport_error(e, &self.config.redactor))?;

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
                &self.config.redactor,
            ));
        }

        let wire: GatewayTurnResponse = serde_json::from_slice(&response.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "gateway returned invalid JSON response: {}",
                self.config
                    .redactor
                    .redact(&sanitize_terminal_text(&err.to_string()))
            ))
        })?;

        if wire.contract_version != CONTRACT_VERSION {
            return Err(AfcError::InvalidProtocol(format!(
                "gateway contract_version mismatch: expected '{CONTRACT_VERSION}', got '{}'",
                self.config
                    .redactor
                    .redact_and_truncate(&sanitize_terminal_text(&wire.contract_version), 128)
            )));
        }

        let reject_with_usage = |err: AfcError,
                                 model: String,
                                 stop_reason: StopReason,
                                 usage: Option<TokenUsage>,
                                 request_id: String,
                                 charter_receipt: CharterReceiptRef,
                                 provider: String|
         -> AfcError {
            if usage.is_some() {
                AfcError::RejectedResponse {
                    response: Box::new(TurnResponse {
                        model,
                        items: Vec::new(),
                        stop_reason,
                        usage,
                        request_id: Some(request_id),
                        charter_receipt: Some(charter_receipt),
                        provider: Some(provider),
                    }),
                    source: Box::new(err),
                }
            } else {
                err
            }
        };

        if !models_match(&request.model, &wire.model) {
            let returned = sanitize_terminal_text(&wire.model);
            return Err(reject_with_usage(
                AfcError::ModelMismatch {
                    requested: request.model.clone(),
                    returned: returned.clone(),
                },
                returned,
                wire.stop_reason,
                wire.usage,
                wire.request_id,
                wire.charter_receipt,
                wire.provider,
            ));
        }

        let effective_model = if let Some(confirmed) = wire
            .confirmed_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !models_match(&request.model, confirmed) {
                let returned = sanitize_terminal_text(confirmed);
                return Err(reject_with_usage(
                    AfcError::ModelMismatch {
                        requested: request.model.clone(),
                        returned: returned.clone(),
                    },
                    returned,
                    wire.stop_reason,
                    wire.usage,
                    wire.request_id,
                    wire.charter_receipt,
                    wire.provider,
                ));
            }
            confirmed.to_string()
        } else {
            wire.model
        };

        if !wire.stop_reason.is_completed() {
            let stop = wire.stop_reason.clone();
            return Err(reject_with_usage(
                AfcError::IncompleteResponse {
                    stop_reason: stop.clone(),
                    message: "gateway reported a non-completed stop_reason; refusing execution"
                        .to_string(),
                },
                effective_model,
                stop,
                wire.usage,
                wire.request_id,
                wire.charter_receipt,
                wire.provider,
            ));
        }

        if wire.charter_receipt.id.trim().is_empty()
            || wire.charter_receipt.revision.trim().is_empty()
        {
            return Err(reject_with_usage(
                AfcError::InvalidProtocol(
                    "gateway response is missing governing charter id or revision".to_string(),
                ),
                effective_model,
                wire.stop_reason,
                wire.usage,
                wire.request_id,
                wire.charter_receipt,
                wire.provider,
            ));
        }

        if self.config.require_charter_sha256 {
            let valid = wire
                .charter_receipt
                .sha256
                .as_deref()
                .is_some_and(CharterReceipt::is_valid_sha256_hex);
            if !valid {
                return Err(reject_with_usage(
                    AfcError::InvalidProtocol(
                        "gateway response is missing a valid SHA-256 charter receipt digest"
                            .to_string(),
                    ),
                    effective_model,
                    wire.stop_reason,
                    wire.usage,
                    wire.request_id,
                    wire.charter_receipt,
                    wire.provider,
                ));
            }
        }

        if let Err(err) = parse_turn_output(&wire.items) {
            return Err(reject_with_usage(
                err,
                effective_model,
                wire.stop_reason,
                wire.usage,
                wire.request_id,
                wire.charter_receipt,
                wire.provider,
            ));
        }

        if let (Some(billing), Some(observer)) =
            (wire.billing.as_ref(), self.config.billing_observer.as_ref())
        {
            observer(billing);
        }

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

fn map_gateway_http_error(
    status: u16,
    body: &[u8],
    request: &TurnRequest,
    redactor: &SecretRedactor,
) -> AfcError {
    let parsed = serde_json::from_slice::<GatewayErrorBody>(body).ok();
    let raw_json = if parsed.is_none() {
        serde_json::from_slice::<serde_json::Value>(body).ok()
    } else {
        None
    };
    let raw_code = parsed
        .as_ref()
        .map(|b| b.error_code.as_str())
        .or_else(|| {
            raw_json.as_ref().and_then(|v| {
                v.get("error_code")
                    .or_else(|| v.get("error"))
                    .or_else(|| v.get("code"))
                    .and_then(serde_json::Value::as_str)
            })
        })
        .unwrap_or("unknown");
    let raw_message = parsed
        .as_ref()
        .map(|b| b.message.clone())
        .or_else(|| {
            raw_json
                .as_ref()
                .and_then(|v| v.get("message").and_then(serde_json::Value::as_str))
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| format!("gateway returned HTTP {status}"));
    let base_message = redactor.redact_and_truncate(&sanitize_terminal_text(&raw_message), 512);
    let billing_url = parsed
        .as_ref()
        .and_then(|b| b.billing_url.as_deref())
        .or_else(|| {
            raw_json
                .as_ref()
                .and_then(|v| v.get("billing_url").and_then(serde_json::Value::as_str))
        });
    let message = append_billing_url_on_402(status, base_message, billing_url, redactor);
    let retryable = parsed
        .as_ref()
        .map(|b| b.retryable)
        .or_else(|| {
            raw_json
                .as_ref()
                .and_then(|v| v.get("retryable").and_then(serde_json::Value::as_bool))
        })
        .unwrap_or(status == 429 || status == 503);

    match (status, raw_code) {
        (401, _) => AfcError::Unauthorized(message),
        (403, _) => AfcError::CharterDenied(message),
        (400, "unsupported_reasoning_effort") => AfcError::UnsupportedReasoningEffort {
            effort: request.reasoning_effort.unwrap_or(ReasoningEffort::Medium),
            adapter: "gateway".to_string(),
            reason: message,
        },
        (400, _) => AfcError::InvalidProtocol(message),
        (402 | 413, _) => AfcError::BudgetExceeded {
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
        _ => {
            let clean_code = redactor.redact_and_truncate(&sanitize_terminal_text(raw_code), 64);
            AfcError::Transport {
                retryable,
                message: format!("HTTP {status} ({clean_code}): {message}"),
            }
        }
    }
}

fn map_transport_error(err: TransportError, redactor: &SecretRedactor) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => {
            AfcError::InvalidProtocol(redactor.redact(&sanitize_terminal_text(&msg)))
        }
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: true,
            message: format!(
                "gateway request timed out: {}",
                redactor.redact(&sanitize_terminal_text(&msg))
            ),
        },
        TransportError::Network { retryable, message } => AfcError::Transport {
            retryable,
            message: redactor.redact(&sanitize_terminal_text(&message)),
        },
    }
}
