//! Provider-neutral remote command execution adapter (`afc.exec.v1`, RFC 0002 Model 3).
//!
//! [`ExecGateway`] implements [`afc_core::CommandExecutor`] over an injectable
//! [`HttpTransport`] and strict [`EndpointPolicy`], keeping model credentials,
//! charter authority, approval gates, and audit logs on the controller while delegating
//! shell execution to any remote sandbox service or router speaking `afc.exec.v1`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use afc_core::{
    AfcError, AfcResult, CommandExecutor, DEFAULT_EXEC_TIMEOUT, DEFAULT_MAX_EXEC_TIMEOUT,
    DEFAULT_MAX_OUTPUT_BYTES, Observation, SecretRedactor, async_trait,
};
use serde::{Deserialize, Serialize};

use crate::gateway::append_billing_url_on_402;
use crate::transport::{
    EndpointPolicy, HeaderAlertCallback, HttpRequest, HttpTransport, ReqwestTransport,
    TransportError, notify_response_alerts, sanitize_terminal_text, validate_http_header,
};

/// Wire contract identifier for remote command execution (`afc.exec.v1`).
pub const EXEC_CONTRACT_VERSION: &str = "afc.exec.v1";

/// Extra HTTP transport grace period added above the remote command timeout so the
/// server can return a structured `{ timed_out: true }` response cleanly.
pub const DEFAULT_EXEC_HTTP_GRACE: Duration = Duration::from_secs(5);

/// Wire request body sent via `POST {endpoint}` to a remote execution service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecGatewayRequest {
    pub contract_version: String,
    pub command: String,
    pub cwd: String,
    pub timeout_ms: u64,
}

/// Wire response body returned on HTTP 200 by a remote execution service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecGatewayResponse {
    pub contract_version: String,
    pub output: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

/// Optional JSON body returned by a remote teardown endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecTeardownResponse {
    pub destroyed: bool,
}

/// Configuration for [`ExecGateway`].
#[derive(Clone)]
pub struct ExecGatewayConfig {
    /// Execution endpoint URL (`POST {endpoint}` speaking `afc.exec.v1`).
    pub endpoint: String,
    /// Strict URL allowlist applied to `endpoint` and optional `teardown_endpoint`.
    pub endpoint_policy: EndpointPolicy,
    /// Workspace path forwarded in `ExecGatewayRequest::cwd`.
    pub cwd: String,
    /// Optional bearer token sent ONLY via `Authorization: Bearer <token>` header
    /// and automatically registered with `redactor`.
    pub bearer_token: Option<String>,
    /// Optional lifecycle teardown endpoint invoked on normal exit, errors, and abort.
    pub teardown_endpoint: Option<String>,
    /// HTTP method used for `teardown_endpoint` (`POST` or `DELETE`; defaults to `POST`).
    pub teardown_method: String,
    /// Default command timeout when the model omits `timeout_secs`.
    pub timeout: Duration,
    /// Operator ceiling for model-requested timeouts.
    pub max_timeout: Duration,
    /// Grace duration added above command timeout for the outer HTTP request.
    pub http_overhead_grace: Duration,
    /// Bounded timeout for the teardown HTTP call.
    pub teardown_timeout: Duration,
    /// Maximum UTF-8 byte length for redacted `Observation::output`.
    pub max_output_bytes: usize,
    /// Active-secret and pattern redactor applied to command output.
    pub redactor: SecretRedactor,
    /// Optional custom outbound HTTP headers (e.g. organization context headers).
    pub extra_headers: BTreeMap<String, String>,
    /// Optional response alert header name monitored on exec and teardown responses.
    pub response_alert_header: Option<String>,
    /// Optional callback invoked for each sanitized alert extracted from `response_alert_header`.
    pub alert_observer: Option<HeaderAlertCallback>,
}

impl ExecGatewayConfig {
    /// Builds a configuration requiring an explicit endpoint, [`EndpointPolicy`], and workspace `cwd`.
    pub fn new(
        endpoint: impl Into<String>,
        endpoint_policy: EndpointPolicy,
        cwd: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            endpoint_policy,
            cwd: cwd.into(),
            bearer_token: None,
            teardown_endpoint: None,
            teardown_method: "POST".to_string(),
            timeout: DEFAULT_EXEC_TIMEOUT,
            max_timeout: DEFAULT_MAX_EXEC_TIMEOUT,
            http_overhead_grace: DEFAULT_EXEC_HTTP_GRACE,
            teardown_timeout: Duration::from_secs(10),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            redactor: SecretRedactor::new(),
            extra_headers: BTreeMap::new(),
            response_alert_header: None,
            alert_observer: None,
        }
    }

    /// Configures a header-only `Authorization: Bearer <token>` credential.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        if !token.trim().is_empty() {
            self.bearer_token = Some(token);
        }
        self
    }

    /// Configures an idempotent `POST` teardown endpoint.
    pub fn with_teardown_post(mut self, endpoint: impl Into<String>) -> Self {
        self.teardown_endpoint = Some(endpoint.into());
        self.teardown_method = "POST".to_string();
        self
    }

    /// Configures an idempotent `DELETE` teardown endpoint.
    pub fn with_teardown_delete(mut self, endpoint: impl Into<String>) -> Self {
        self.teardown_endpoint = Some(endpoint.into());
        self.teardown_method = "DELETE".to_string();
        self
    }

    /// Sets the default command timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the operator ceiling for model-requested timeouts.
    pub fn with_max_timeout(mut self, max_timeout: Duration) -> Self {
        self.max_timeout = max_timeout;
        self
    }

    /// Sets the maximum UTF-8 byte budget for captured output.
    pub fn with_max_output_bytes(mut self, max_bytes: usize) -> Self {
        self.max_output_bytes = max_bytes;
        self
    }

    /// Replaces the redactor used to scrub remote observations.
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Adds a validated outbound HTTP header sent on every exec and teardown request.
    pub fn with_header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> AfcResult<Self> {
        let (k, v) =
            validate_http_header(name.as_ref(), value.as_ref()).map_err(map_transport_error)?;
        self.extra_headers.insert(k, v);
        Ok(self)
    }

    /// Registers an observer callback for sanitized response alert headers.
    pub fn with_header_alert_observer(
        mut self,
        header_name: impl Into<String>,
        observer: HeaderAlertCallback,
    ) -> Self {
        self.response_alert_header = Some(header_name.into());
        self.alert_observer = Some(observer);
        self
    }
}

impl fmt::Debug for ExecGatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecGatewayConfig")
            .field("endpoint", &self.endpoint)
            .field("endpoint_policy", &self.endpoint_policy)
            .field("cwd", &self.cwd)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("teardown_endpoint", &self.teardown_endpoint)
            .field("teardown_method", &self.teardown_method)
            .field("timeout", &self.timeout)
            .field("max_timeout", &self.max_timeout)
            .field("http_overhead_grace", &self.http_overhead_grace)
            .field("teardown_timeout", &self.teardown_timeout)
            .field("max_output_bytes", &self.max_output_bytes)
            .finish()
    }
}

/// Fail-closed HTTP [`CommandExecutor`] speaking `afc.exec.v1`.
pub struct ExecGateway {
    config: ExecGatewayConfig,
    redactor: SecretRedactor,
    transport: Arc<dyn HttpTransport>,
    torn_down: AtomicBool,
}

impl ExecGateway {
    /// Creates an `ExecGateway` backed by [`ReqwestTransport`], validating endpoints up front.
    pub fn new(config: ExecGatewayConfig) -> AfcResult<Self> {
        let transport = ReqwestTransport::new().map_err(map_transport_error)?;
        Self::with_transport(config, Arc::new(transport))
    }

    /// Creates an `ExecGateway` with an injectable [`HttpTransport`] (for offline contract tests).
    pub fn with_transport(
        mut config: ExecGatewayConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        let validated_ep = config
            .endpoint_policy
            .validate(&config.endpoint)
            .map_err(map_transport_error)?;
        config.endpoint = validated_ep.to_string();
        if let Some(teardown_ep) = &config.teardown_endpoint {
            let validated_td = config
                .endpoint_policy
                .validate(teardown_ep)
                .map_err(map_transport_error)?;
            if !matches!(config.teardown_method.as_str(), "POST" | "DELETE") {
                return Err(AfcError::InvalidProtocol(format!(
                    "unsupported exec teardown HTTP method '{}'; expected POST or DELETE",
                    config.teardown_method
                )));
            }
            config.teardown_endpoint = Some(validated_td.to_string());
        }
        if config.cwd.trim().is_empty() {
            return Err(AfcError::InvalidProtocol(
                "exec gateway cwd must be non-empty".to_string(),
            ));
        }
        for (name, value) in &config.extra_headers {
            validate_http_header(name, value).map_err(map_transport_error)?;
        }

        let mut redactor = config.redactor.clone();
        if let Some(token) = &config.bearer_token {
            redactor.register_secret(token.clone());
        }

        Ok(Self {
            config,
            redactor,
            transport,
            torn_down: AtomicBool::new(false),
        })
    }

    /// Returns a reference to the validated configuration.
    pub fn config(&self) -> &ExecGatewayConfig {
        &self.config
    }

    fn effective_timeout(&self, timeout_secs: Option<u64>) -> Duration {
        match timeout_secs {
            None => self.config.timeout,
            Some(secs) => {
                Duration::from_secs(secs.clamp(1, self.config.max_timeout.as_secs().max(1)))
                    .min(self.config.max_timeout)
            }
        }
    }
}

#[async_trait]
impl CommandExecutor for ExecGateway {
    async fn execute(&self, command: &str) -> AfcResult<Observation> {
        self.execute_with_timeout(command, None).await
    }

    async fn execute_with_timeout(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
    ) -> AfcResult<Observation> {
        if self.torn_down.load(Ordering::SeqCst) {
            return Err(AfcError::Execution(
                "cannot execute command after exec gateway teardown".to_string(),
            ));
        }
        if command.contains('\0') {
            return Ok(Observation {
                output: "command rejected: NUL byte (\\0) is not permitted in shell command arguments; use escape sequences (e.g. \\x00) instead".to_string(),
                exit_code: 1,
                timed_out: false,
            });
        }
        if command.trim().is_empty() {
            return Err(AfcError::InvalidProtocol(
                "cannot execute an empty command".to_string(),
            ));
        }

        let cmd_timeout = self.effective_timeout(timeout_secs);
        let timeout_ms = u64::try_from(cmd_timeout.as_millis()).unwrap_or(u64::MAX);
        let http_timeout = cmd_timeout.saturating_add(self.config.http_overhead_grace);

        let wire_req = ExecGatewayRequest {
            contract_version: EXEC_CONTRACT_VERSION.to_string(),
            command: command.to_string(),
            cwd: self.config.cwd.clone(),
            timeout_ms,
        };
        let body = serde_json::to_vec(&wire_req).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to encode exec request: {err}"))
        })?;

        let mut req = HttpRequest::post_json(&self.config.endpoint, body, http_timeout);
        if let Some(token) = &self.config.bearer_token {
            req = req.with_bearer_token(token);
        }
        for (name, value) in &self.config.extra_headers {
            req = req.with_header(name.clone(), value.clone());
        }

        let resp = self
            .transport
            .send(req)
            .await
            .map_err(|err| map_transport_error_redacted(err, &self.redactor))?;

        notify_response_alerts(
            &resp.headers,
            self.config.response_alert_header.as_deref(),
            self.config.alert_observer.as_ref(),
        );

        if resp.is_redirect() {
            return Err(AfcError::Transport {
                retryable: false,
                message: format!(
                    "refusing HTTP {} redirect response from exec gateway to prevent cross-origin credential leakage",
                    resp.status
                ),
            });
        }

        if !(200..300).contains(&resp.status) {
            if matches!(resp.status, 402 | 413) {
                let parsed = serde_json::from_slice::<serde_json::Value>(&resp.body).ok();
                let raw_msg = parsed
                    .as_ref()
                    .and_then(|v| v.get("message").and_then(serde_json::Value::as_str))
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        let text = String::from_utf8_lossy(&resp.body);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            format!("exec gateway returned HTTP {}", resp.status)
                        } else {
                            trimmed.to_string()
                        }
                    });
                let base_msg = self
                    .redactor
                    .redact_and_truncate(&sanitize_terminal_text(&raw_msg), 512);
                let billing_url = parsed
                    .as_ref()
                    .and_then(|v| v.get("billing_url").and_then(serde_json::Value::as_str));
                let message =
                    append_billing_url_on_402(resp.status, base_msg, billing_url, &self.redactor);
                return Err(AfcError::BudgetExceeded {
                    actual_bytes: 0,
                    max_bytes: 0,
                    message,
                });
            }
            let snippet = self.redactor.redact_and_truncate(
                &sanitize_terminal_text(&String::from_utf8_lossy(&resp.body)),
                512,
            );
            if matches!(resp.status, 401 | 403) {
                return Err(AfcError::Unauthorized(format!(
                    "exec gateway returned HTTP {}: {snippet}",
                    resp.status
                )));
            }
            return Err(AfcError::Execution(format!(
                "exec gateway returned HTTP {}: {snippet}",
                resp.status
            )));
        }

        let parsed: ExecGatewayResponse = serde_json::from_slice(&resp.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "invalid exec gateway response JSON: {}",
                self.redactor.redact(&err.to_string())
            ))
        })?;

        if parsed.contract_version != EXEC_CONTRACT_VERSION {
            let redacted_version = self
                .redactor
                .redact_and_truncate(&parsed.contract_version, 128);
            return Err(AfcError::InvalidProtocol(format!(
                "unexpected exec gateway contract_version '{redacted_version}'; expected '{EXEC_CONTRACT_VERSION}'"
            )));
        }

        let output = self
            .redactor
            .redact_and_truncate(&parsed.output, self.config.max_output_bytes);

        Ok(Observation {
            output,
            exit_code: parsed.exit_code,
            timed_out: parsed.timed_out,
        })
    }

    async fn teardown(&self) -> AfcResult<()> {
        let Some(teardown_ep) = &self.config.teardown_endpoint else {
            return Ok(());
        };
        if self.torn_down.load(Ordering::SeqCst) {
            return Ok(());
        }

        let mut headers = BTreeMap::new();
        if self.config.teardown_method == "POST" {
            headers.insert("content-type".to_string(), "application/json".to_string());
        }
        let body = if self.config.teardown_method == "POST" {
            b"{\"close_reason\":\"client_teardown\"}".to_vec()
        } else {
            Vec::new()
        };
        let mut req = HttpRequest {
            method: self.config.teardown_method.clone(),
            url: teardown_ep.clone(),
            headers,
            body,
            timeout: self.config.teardown_timeout,
        };
        if let Some(token) = &self.config.bearer_token {
            req = req.with_bearer_token(token);
        }
        for (name, value) in &self.config.extra_headers {
            req = req.with_header(name.clone(), value.clone());
        }

        let resp = self
            .transport
            .send(req)
            .await
            .map_err(|err| map_transport_error_redacted(err, &self.redactor))?;

        notify_response_alerts(
            &resp.headers,
            self.config.response_alert_header.as_deref(),
            self.config.alert_observer.as_ref(),
        );

        if resp.is_redirect() {
            return Err(AfcError::Transport {
                retryable: false,
                message: format!(
                    "refusing HTTP {} redirect response from exec teardown to prevent cross-origin credential leakage",
                    resp.status
                ),
            });
        }

        if !(200..300).contains(&resp.status) {
            let snippet = self
                .redactor
                .redact_and_truncate(&String::from_utf8_lossy(&resp.body), 512);
            if matches!(resp.status, 401 | 403) {
                return Err(AfcError::Unauthorized(format!(
                    "exec teardown returned HTTP {}: {snippet}",
                    resp.status
                )));
            }
            return Err(AfcError::Execution(format!(
                "exec teardown returned HTTP {}: {snippet}",
                resp.status
            )));
        }

        if !resp.body.is_empty()
            && let Ok(parsed) = serde_json::from_slice::<ExecTeardownResponse>(&resp.body)
            && !parsed.destroyed
        {
            return Err(AfcError::Execution(
                "exec teardown endpoint reported destroyed=false".to_string(),
            ));
        }

        self.torn_down.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn map_transport_error(err: TransportError) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => AfcError::InvalidProtocol(msg),
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: false,
            message: format!("exec gateway request timed out: {msg}"),
        },
        TransportError::Network { retryable, message } => {
            AfcError::Transport { retryable, message }
        }
    }
}

fn map_transport_error_redacted(err: TransportError, redactor: &SecretRedactor) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => AfcError::InvalidProtocol(redactor.redact(&msg)),
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: false,
            message: format!("exec gateway request timed out: {}", redactor.redact(&msg)),
        },
        TransportError::Network { retryable, message } => AfcError::Transport {
            retryable,
            message: redactor.redact(&message),
        },
    }
}
