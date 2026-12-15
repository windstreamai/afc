//! Provider-neutral run-lease and managed-sandbox execution-lease client
//! (`POST /v1/runs` -> `/v1/turns` -> `[POST /v1/exec/leases]` -> `POST /v1/runs/:id/complete`).
//!
//! Enforces HTTPS (allowing plain `http://` only on local loopback targets), refuses `3xx`
//! redirects so Bearer credentials never cross origins, validates all server-returned turn,
//! exec, teardown, and settlement URLs against the configured [`EndpointPolicy`], redacts
//! account and minted lease tokens, and surfaces optional response-header account notices.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use afc_core::{AfcError, AfcResult, CharterReceiptRef, SecretRedactor};
use serde::{Deserialize, Serialize};

use crate::gateway::{MeteredAmount, append_billing_url_on_402};
use crate::transport::{
    EndpointPolicy, HeaderAlertCallback, HttpRequest, HttpResponse, HttpTransport,
    ReqwestTransport, TransportError, notify_response_alerts, sanitize_terminal_text,
    validate_http_header,
};

/// Default HTTP timeout for run and execution lease control-plane calls.
pub const DEFAULT_LEASE_TIMEOUT: Duration = Duration::from_secs(60);
/// Hard byte ceiling (`1 MiB`) for control-plane JSON responses (`/v1/runs`, `/v1/exec/leases`, `/complete`, `/v1/account`).
pub const MAX_CONTROL_PLANE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Request body sent to `POST {base_url}/v1/runs` to admit a governed run lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRunLeaseRequest {
    pub idempotency_key: String,
    pub session_id: String,
    pub workload_id: String,
    pub model: String,
    pub max_steps: u32,
    pub max_output_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_budget_cents: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Validated run lease returned by `POST {base_url}/v1/runs`.
#[derive(Clone, PartialEq, Eq)]
pub struct AdmittedRunLease {
    pub run_id: String,
    pub run_token: String,
    pub session_id: String,
    pub turns_endpoint: String,
    pub complete_endpoint: String,
    pub charter_receipt: Option<CharterReceiptRef>,
    pub reserved: Option<MeteredAmount>,
    pub surcharge: Option<MeteredAmount>,
    pub price_version: Option<String>,
    pub account_readiness: Option<String>,
}

impl fmt::Debug for AdmittedRunLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedRunLease")
            .field("run_id", &self.run_id)
            .field("run_token", &"[REDACTED]")
            .field("session_id", &self.session_id)
            .field("turns_endpoint", &self.turns_endpoint)
            .field("complete_endpoint", &self.complete_endpoint)
            .field("charter_receipt", &self.charter_receipt)
            .field("reserved", &self.reserved)
            .field("surcharge", &self.surcharge)
            .field("price_version", &self.price_version)
            .field("account_readiness", &self.account_readiness)
            .finish()
    }
}

/// Request body sent to `POST {base_url}/v1/exec/leases` to provision a managed sandbox lease
/// correlated with an active run lease (`ai_gateway_run_id` + `workload_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenExecLeaseRequest {
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub ai_gateway_run_id: String,
    pub workload_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_budget_cents: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Validated execution lease returned by `POST {base_url}/v1/exec/leases`.
#[derive(Clone, PartialEq, Eq)]
pub struct AdmittedExecLease {
    pub lease_id: String,
    pub exec_token: String,
    pub afc_exec_endpoint: String,
    pub afc_teardown_endpoint: String,
    pub provider: Option<String>,
    pub tier: Option<String>,
    pub reserved: Option<MeteredAmount>,
    pub surcharge: Option<MeteredAmount>,
    pub price_version: Option<String>,
}

impl fmt::Debug for AdmittedExecLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedExecLease")
            .field("lease_id", &self.lease_id)
            .field("exec_token", &"[REDACTED]")
            .field("afc_exec_endpoint", &self.afc_exec_endpoint)
            .field("afc_teardown_endpoint", &self.afc_teardown_endpoint)
            .field("provider", &self.provider)
            .field("tier", &self.tier)
            .field("reserved", &self.reserved)
            .field("surcharge", &self.surcharge)
            .field("price_version", &self.price_version)
            .finish()
    }
}

/// Visibility scope for `GET {base_url}/v1/account`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountScope {
    Organization,
    Me,
}

impl AccountScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Organization => "organization",
            Self::Me => "me",
        }
    }
}

/// Usage aggregation window for `GET {base_url}/v1/account`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountWindow {
    #[serde(rename = "24h")]
    Hours24,
    #[serde(rename = "7d")]
    Days7,
    #[serde(rename = "30d")]
    Days30,
}

impl AccountWindow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
        }
    }
}

/// Bounded, secret-free query parameters for `GET {base_url}/v1/account`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountQuery {
    pub scope: Option<AccountScope>,
    pub window: Option<AccountWindow>,
    pub recent_limit: Option<u32>,
}

/// Terminal settlement disposition sent to `POST <complete_endpoint>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSettlementState {
    Completed,
    Aborted,
}

/// Request body sent to `POST <complete_endpoint>` to settle a run lease and seal its `RunReceipt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteRunLeaseRequest {
    pub state: RunSettlementState,
    pub close_reason: String,
}

/// Configuration for [`RunLeaseClient`].
#[derive(Clone)]
pub struct RunLeaseClientConfig {
    pub base_url: String,
    pub endpoint_policy: EndpointPolicy,
    pub bearer_token: String,
    pub extra_headers: BTreeMap<String, String>,
    pub timeout: Duration,
    pub redactor: SecretRedactor,
    pub response_alert_header: Option<String>,
    pub alert_observer: Option<HeaderAlertCallback>,
}

impl fmt::Debug for RunLeaseClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunLeaseClientConfig")
            .field("base_url", &self.base_url)
            .field("endpoint_policy", &self.endpoint_policy)
            .field("bearer_token", &"[REDACTED]")
            .field("extra_headers", &self.extra_headers)
            .field("timeout", &self.timeout)
            .field("response_alert_header", &self.response_alert_header)
            .finish()
    }
}

impl RunLeaseClientConfig {
    /// Builds a fail-closed configuration enforcing HTTPS (or loopback `http://` for local tests)
    /// and scoping all server-returned endpoints to the exact base host.
    pub fn from_base_url(
        base_url: impl AsRef<str>,
        bearer_token: impl Into<String>,
    ) -> AfcResult<Self> {
        let trimmed = base_url.as_ref().trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(AfcError::InvalidProtocol(
                "gateway base URL must be non-empty".to_string(),
            ));
        }
        let policy = EndpointPolicy::explicit_https_or_localhost([trimmed])
            .map_err(|err| AfcError::InvalidProtocol(err.to_string()))?;
        let token = bearer_token.into();
        if token.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "run lease client requires a non-empty bearer token".to_string(),
            ));
        }
        let redactor = SecretRedactor::with_secrets([token.as_str()]);
        Ok(Self {
            base_url: trimmed.to_string(),
            endpoint_policy: policy,
            bearer_token: token,
            extra_headers: BTreeMap::new(),
            timeout: DEFAULT_LEASE_TIMEOUT,
            redactor,
            response_alert_header: None,
            alert_observer: None,
        })
    }

    pub fn with_header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> AfcResult<Self> {
        let (k, v) = validate_http_header(name.as_ref(), value.as_ref())
            .map_err(|err| AfcError::InvalidProtocol(err.to_string()))?;
        self.extra_headers.insert(k, v);
        Ok(self)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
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
}

/// Fail-closed HTTP client managing the run-lease and optional execution-lease lifecycle.
pub struct RunLeaseClient {
    config: RunLeaseClientConfig,
    transport: Arc<dyn HttpTransport>,
}

impl RunLeaseClient {
    /// Creates a lease client backed by [`ReqwestTransport`] (`redirect::Policy::none()`).
    pub fn new(config: RunLeaseClientConfig) -> AfcResult<Self> {
        let transport =
            ReqwestTransport::new().map_err(|err| map_transport_err(err, &config.redactor))?;
        Self::with_transport(config, Arc::new(transport))
    }

    /// Creates a lease client over an injectable [`HttpTransport`] for offline tests.
    pub fn with_transport(
        mut config: RunLeaseClientConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.bearer_token.trim().is_empty() {
            return Err(AfcError::Unauthorized(
                "run lease client requires a non-empty bearer token".to_string(),
            ));
        }
        if config.timeout.is_zero() {
            return Err(AfcError::InvalidProtocol(
                "run lease timeout must be greater than zero".to_string(),
            ));
        }
        config.base_url = config.base_url.trim().trim_end_matches('/').to_string();
        config
            .endpoint_policy
            .validate(&config.base_url)
            .map_err(|err| AfcError::InvalidProtocol(config.redactor.redact(&err.to_string())))?;
        for (name, value) in &config.extra_headers {
            validate_http_header(name, value).map_err(|err| {
                AfcError::InvalidProtocol(config.redactor.redact(&err.to_string()))
            })?;
        }
        config.redactor.register_secret(config.bearer_token.clone());
        Ok(Self { config, transport })
    }

    /// Returns the validated [`EndpointPolicy`] governing all lease endpoints.
    pub fn endpoint_policy(&self) -> &EndpointPolicy {
        &self.config.endpoint_policy
    }

    /// Returns the normalized base URL (`https://...` or `http://127.0.0.1:...`).
    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    /// Validates that a server-returned lease URL satisfies [`EndpointPolicy`] and stays scoped
    /// under `{base_url_path}/v1/` so same-host path traversal cannot redirect credentials.
    fn validate_returned_lease_endpoint(&self, endpoint: &str, label: &str) -> AfcResult<()> {
        let parsed = self
            .config
            .endpoint_policy
            .validate(endpoint)
            .map_err(|err| {
                AfcError::InvalidProtocol(format!(
                    "rejected {label}: {}",
                    self.config
                        .redactor
                        .redact(&sanitize_terminal_text(&err.to_string()))
                ))
            })?;
        if let Ok(base_parsed) = url::Url::parse(&self.config.base_url) {
            let base_prefix = base_parsed.path().trim_end_matches('/');
            let expected_prefix = format!("{base_prefix}/v1/");
            if !parsed.path().starts_with(&expected_prefix) {
                return Err(AfcError::InvalidProtocol(format!(
                    "rejected {label}: path '{}' is outside expected '{expected_prefix}' namespace",
                    self.config
                        .redactor
                        .redact(&sanitize_terminal_text(parsed.path()))
                )));
            }
        }
        Ok(())
    }

    async fn post_json(
        &self,
        endpoint: &str,
        idempotency_key: Option<&str>,
        payload: &impl Serialize,
    ) -> AfcResult<HttpResponse> {
        let validated = self
            .config
            .endpoint_policy
            .validate(endpoint)
            .map_err(|err| {
                AfcError::InvalidProtocol(self.config.redactor.redact(&err.to_string()))
            })?;

        let body = serde_json::to_vec(payload).map_err(|err| {
            AfcError::InvalidProtocol(format!("failed to encode lease JSON request: {err}"))
        })?;

        let mut req = HttpRequest::post_json(validated.to_string(), body, self.config.timeout)
            .with_bearer_token(&self.config.bearer_token)
            .with_header("accept", "application/json");
        if let Some(idem) = idempotency_key.map(str::trim).filter(|s| !s.is_empty()) {
            let (_, clean_idem) = validate_http_header("idempotency-key", idem).map_err(|err| {
                AfcError::InvalidProtocol(self.config.redactor.redact(&err.to_string()))
            })?;
            req = req.with_header("idempotency-key", clean_idem);
        }
        for (name, value) in &self.config.extra_headers {
            req = req.with_header(name.clone(), value.clone());
        }

        let resp = self
            .transport
            .send(req)
            .await
            .map_err(|err| map_transport_err(err, &self.config.redactor))?;

        notify_response_alerts(
            &resp.headers,
            self.config.response_alert_header.as_deref(),
            self.config.alert_observer.as_ref(),
        );

        if resp.is_redirect() {
            return Err(AfcError::Transport {
                retryable: false,
                message: format!(
                    "refusing HTTP {} redirect response to prevent cross-origin credential leakage",
                    resp.status
                ),
            });
        }

        if !resp.is_success() {
            return Err(map_lease_http_error(
                resp.status,
                &resp.body,
                &self.config.redactor,
            ));
        }
        if resp.body.len() > MAX_CONTROL_PLANE_RESPONSE_BYTES {
            return Err(AfcError::BudgetExceeded {
                actual_bytes: resp.body.len(),
                max_bytes: MAX_CONTROL_PLANE_RESPONSE_BYTES,
                message: "control-plane lease response exceeded 1 MiB safety ceiling".to_string(),
            });
        }

        Ok(resp)
    }

    /// Opens a governed run lease via `POST {base_url}/v1/runs`.
    pub async fn open_run(&self, req: &OpenRunLeaseRequest) -> AfcResult<AdmittedRunLease> {
        let url = format!("{}/v1/runs", self.config.base_url);
        let resp = self
            .post_json(&url, Some(&req.idempotency_key), req)
            .await?;

        let raw: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "invalid /v1/runs JSON response: {}",
                self.config.redactor.redact(&err.to_string())
            ))
        })?;
        let obj = raw.as_object().ok_or_else(|| {
            AfcError::InvalidProtocol("/v1/runs response must be a JSON object".to_string())
        })?;

        let run_id = obj
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AfcError::InvalidProtocol(
                    "/v1/runs response is missing non-empty run_id".to_string(),
                )
            })?
            .to_string();
        validate_safe_path_segment(&run_id, "run_id")?;

        let run_token = obj
            .get("run_token")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AfcError::InvalidProtocol(
                    "/v1/runs response is missing non-empty run_token".to_string(),
                )
            })?
            .to_string();

        let session_id = obj
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&req.session_id)
            .to_string();

        let turns_endpoint = obj
            .get("turns_endpoint")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}/v1/turns", self.config.base_url));
        let complete_endpoint = obj
            .get("complete_endpoint")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}/v1/runs/{run_id}/complete", self.config.base_url));

        self.validate_returned_lease_endpoint(&turns_endpoint, "/v1/runs turns_endpoint")?;
        self.validate_returned_lease_endpoint(&complete_endpoint, "/v1/runs complete_endpoint")?;

        let charter_receipt = obj
            .get("charter_receipt")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<CharterReceiptRef>(v.clone()).ok());
        let reserved = obj
            .get("reserved")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<MeteredAmount>(v.clone()).ok());
        let surcharge = obj
            .get("surcharge")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<MeteredAmount>(v.clone()).ok());
        let price_version = obj
            .get("price_version")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let account_readiness = obj
            .get("account_readiness")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mut alert_redactor = self.config.redactor.clone();
        alert_redactor.register_secret(run_token.clone());
        notify_inline_json_alerts(
            obj.get("inline_alerts"),
            self.config.alert_observer.as_ref(),
            &alert_redactor,
        );

        Ok(AdmittedRunLease {
            run_id,
            run_token,
            session_id,
            turns_endpoint,
            complete_endpoint,
            charter_receipt,
            reserved,
            surcharge,
            price_version,
            account_readiness,
        })
    }

    /// Provisions a managed sandbox execution lease via `POST {base_url}/v1/exec/leases`.
    pub async fn open_exec_lease(
        &self,
        idempotency_key: &str,
        req: &OpenExecLeaseRequest,
    ) -> AfcResult<AdmittedExecLease> {
        let url = format!("{}/v1/exec/leases", self.config.base_url);
        let resp = self.post_json(&url, Some(idempotency_key), req).await?;

        let raw: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "invalid /v1/exec/leases JSON response: {}",
                self.config.redactor.redact(&err.to_string())
            ))
        })?;
        let obj = raw.as_object().ok_or_else(|| {
            AfcError::InvalidProtocol("/v1/exec/leases response must be a JSON object".to_string())
        })?;

        let lease_id = obj
            .get("lease_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AfcError::InvalidProtocol(
                    "/v1/exec/leases response is missing non-empty lease_id".to_string(),
                )
            })?
            .to_string();
        validate_safe_path_segment(&lease_id, "lease_id")?;

        let exec_token = obj
            .get("exec_token")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AfcError::InvalidProtocol(
                    "/v1/exec/leases response is missing non-empty exec_token".to_string(),
                )
            })?
            .to_string();

        let afc_exec_endpoint = obj
            .get("afc_exec_endpoint")
            .or_else(|| obj.get("exec_endpoint"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}/v1/exec/leases/{lease_id}/exec", self.config.base_url));

        let afc_teardown_endpoint = obj
            .get("afc_teardown_endpoint")
            .or_else(|| obj.get("teardown_endpoint"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}/v1/exec/leases/{lease_id}/teardown",
                    self.config.base_url
                )
            });

        self.validate_returned_lease_endpoint(
            &afc_exec_endpoint,
            "/v1/exec/leases afc_exec_endpoint",
        )?;
        self.validate_returned_lease_endpoint(
            &afc_teardown_endpoint,
            "/v1/exec/leases afc_teardown_endpoint",
        )?;

        let provider = obj
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let tier = obj
            .get("tier")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let reserved = obj
            .get("reserved")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<MeteredAmount>(v.clone()).ok());
        let surcharge = obj
            .get("surcharge")
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<MeteredAmount>(v.clone()).ok());
        let price_version = obj
            .get("price_version")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mut alert_redactor = self.config.redactor.clone();
        alert_redactor.register_secret(exec_token.clone());
        notify_inline_json_alerts(
            obj.get("inline_alerts"),
            self.config.alert_observer.as_ref(),
            &alert_redactor,
        );

        Ok(AdmittedExecLease {
            lease_id,
            exec_token,
            afc_exec_endpoint,
            afc_teardown_endpoint,
            provider,
            tier,
            reserved,
            surcharge,
            price_version,
        })
    }

    /// Settles an open run lease via `POST <complete_endpoint>` (`completed` or `aborted`) and
    /// returns the sealed Ed25519 `RunReceipt` JSON object.
    pub async fn complete_run(
        &self,
        complete_endpoint: &str,
        req: &CompleteRunLeaseRequest,
    ) -> AfcResult<serde_json::Value> {
        self.validate_returned_lease_endpoint(complete_endpoint, "complete_endpoint")?;
        let resp = self.post_json(complete_endpoint, None, req).await?;
        let raw: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "invalid run completion JSON response: {}",
                self.config
                    .redactor
                    .redact(&sanitize_terminal_text(&err.to_string()))
            ))
        })?;
        let obj = raw.as_object().ok_or_else(|| {
            AfcError::InvalidProtocol(
                "run completion response must be a JSON object receipt".to_string(),
            )
        })?;
        let receipt = if let Some(inner) = obj.get("receipt").filter(|v| v.is_object()) {
            inner.clone()
        } else {
            raw
        };
        notify_inline_json_alerts(
            receipt.get("account").and_then(|a| a.get("alerts")),
            self.config.alert_observer.as_ref(),
            &self.config.redactor,
        );
        Ok(receipt)
    }

    /// Queries account standing, credit balance, active holds, and metered usage via
    /// `GET {base_url}/v1/account` with strictly bounded enum/integer query parameters.
    pub async fn fetch_account(&self, query: &AccountQuery) -> AfcResult<serde_json::Value> {
        if let Some(limit) = query.recent_limit
            && !(1..=50).contains(&limit)
        {
            return Err(AfcError::InvalidProtocol(
                "recent_limit must be between 1 and 50".to_string(),
            ));
        }

        let base_endpoint = format!("{}/v1/account", self.config.base_url);
        let mut validated = self
            .config
            .endpoint_policy
            .validate(&base_endpoint)
            .map_err(|err| {
                AfcError::InvalidProtocol(self.config.redactor.redact(&err.to_string()))
            })?;

        let mut pairs: Vec<(&str, String)> = Vec::new();
        if let Some(scope) = query.scope {
            pairs.push(("scope", scope.as_str().to_string()));
        }
        if let Some(window) = query.window {
            pairs.push(("window", window.as_str().to_string()));
        }
        if let Some(limit) = query.recent_limit {
            pairs.push(("recent_limit", limit.to_string()));
        }
        if !pairs.is_empty() {
            let mut qp = validated.query_pairs_mut();
            for (k, v) in pairs {
                qp.append_pair(k, &v);
            }
            drop(qp);
        }

        let mut req = HttpRequest {
            method: "GET".to_string(),
            url: validated.to_string(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            timeout: self.config.timeout,
        }
        .with_bearer_token(&self.config.bearer_token)
        .with_header("accept", "application/json");
        for (name, value) in &self.config.extra_headers {
            req = req.with_header(name.clone(), value.clone());
        }

        let resp = self
            .transport
            .send(req)
            .await
            .map_err(|err| map_transport_err(err, &self.config.redactor))?;

        notify_response_alerts(
            &resp.headers,
            self.config.response_alert_header.as_deref(),
            self.config.alert_observer.as_ref(),
        );

        if resp.is_redirect() {
            return Err(AfcError::Transport {
                retryable: false,
                message: format!(
                    "refusing HTTP {} redirect response to prevent cross-origin credential leakage",
                    resp.status
                ),
            });
        }

        if !resp.is_success() {
            return Err(map_lease_http_error(
                resp.status,
                &resp.body,
                &self.config.redactor,
            ));
        }
        if resp.body.len() > MAX_CONTROL_PLANE_RESPONSE_BYTES {
            return Err(AfcError::BudgetExceeded {
                actual_bytes: resp.body.len(),
                max_bytes: MAX_CONTROL_PLANE_RESPONSE_BYTES,
                message: "/v1/account response exceeded 1 MiB safety ceiling".to_string(),
            });
        }

        let raw: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|err| {
            AfcError::InvalidProtocol(format!(
                "invalid /v1/account JSON response: {}",
                self.config
                    .redactor
                    .redact(&sanitize_terminal_text(&err.to_string()))
            ))
        })?;
        if !raw.is_object() {
            return Err(AfcError::InvalidProtocol(
                "/v1/account response must be a JSON object".to_string(),
            ));
        }
        notify_inline_json_alerts(
            raw.get("alerts"),
            self.config.alert_observer.as_ref(),
            &self.config.redactor,
        );
        Ok(raw)
    }
}

fn notify_inline_json_alerts(
    alerts: Option<&serde_json::Value>,
    observer: Option<&HeaderAlertCallback>,
    redactor: &SecretRedactor,
) {
    let (Some(serde_json::Value::Array(items)), Some(cb)) = (alerts, observer) else {
        return;
    };
    for item in items {
        let candidate = match item {
            serde_json::Value::String(s) => Some(s.as_str()),
            serde_json::Value::Object(map) => map
                .get("message")
                .or_else(|| map.get("alert"))
                .and_then(serde_json::Value::as_str),
            _ => None,
        };
        if let Some(msg) = candidate {
            let clean = redactor.redact(&sanitize_terminal_text(msg));
            if !clean.is_empty() {
                cb(&clean);
            }
        }
    }
}

fn validate_safe_path_segment(id: &str, label: &str) -> AfcResult<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(AfcError::InvalidProtocol(format!(
            "invalid {label} returned by gateway"
        )));
    }
    Ok(())
}

fn map_lease_http_error(status: u16, body: &[u8], redactor: &SecretRedactor) -> AfcError {
    let parsed = serde_json::from_slice::<serde_json::Value>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error_code")
                .or_else(|| v.get("code"))
                .or_else(|| v.get("error"))
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("unknown");
    let raw_msg = parsed
        .as_ref()
        .and_then(|v| v.get("message").and_then(serde_json::Value::as_str))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(body);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                format!("gateway lease endpoint returned HTTP {status}")
            } else {
                trimmed.to_string()
            }
        });
    let base_message = redactor.redact_and_truncate(&sanitize_terminal_text(&raw_msg), 512);
    let billing_url = parsed
        .as_ref()
        .and_then(|v| v.get("billing_url").and_then(serde_json::Value::as_str));
    let message = append_billing_url_on_402(status, base_message, billing_url, redactor);
    let retryable = parsed
        .as_ref()
        .and_then(|v| v.get("retryable").and_then(serde_json::Value::as_bool))
        .unwrap_or(matches!(status, 429 | 503 | 504));

    match status {
        401 => AfcError::Unauthorized(message),
        402 | 413 => AfcError::BudgetExceeded {
            actual_bytes: 0,
            max_bytes: 0,
            message,
        },
        403 => AfcError::CharterDenied(message),
        400 => AfcError::InvalidProtocol(message),
        _ => {
            let clean_code = redactor.redact_and_truncate(&sanitize_terminal_text(code), 64);
            AfcError::Transport {
                retryable,
                message: format!("HTTP {status} ({clean_code}): {message}"),
            }
        }
    }
}

fn map_transport_err(err: TransportError, redactor: &SecretRedactor) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(msg) => {
            AfcError::InvalidProtocol(redactor.redact(&sanitize_terminal_text(&msg)))
        }
        TransportError::Timeout(msg) => AfcError::Transport {
            retryable: true,
            message: format!(
                "lease request timed out: {}",
                redactor.redact(&sanitize_terminal_text(&msg))
            ),
        },
        TransportError::Network { retryable, message } => AfcError::Transport {
            retryable,
            message: redactor.redact(&sanitize_terminal_text(&message)),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    struct ScriptedTransport {
        requests: Mutex<Vec<HttpRequest>>,
        responses: Mutex<Vec<HttpResponse>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<HttpResponse>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses),
            }
        }

        fn recorded(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl HttpTransport for ScriptedTransport {
        fn send(
            &self,
            request: HttpRequest,
        ) -> crate::transport::BoxFuture<'_, Result<HttpResponse, TransportError>> {
            self.requests.lock().unwrap().push(request);
            let next = self.responses.lock().unwrap().remove(0);
            Box::pin(async move { Ok(next) })
        }
    }

    #[tokio::test]
    async fn run_and_exec_lease_lifecycle_enforces_https_headers_alerts_and_no_redirects() {
        // Remote plain HTTP base URL must fail closed immediately.
        assert!(
            RunLeaseClientConfig::from_base_url("http://remote-gw.example.test", "tok").is_err()
        );

        // Header injection (CR/LF) must fail closed.
        let base_cfg =
            RunLeaseClientConfig::from_base_url("https://gw.example.test", "api-tok-123").unwrap();
        assert!(
            base_cfg
                .clone()
                .with_header("x-custom-org", "org1\r\nX-Evil: 1")
                .is_err()
        );

        let alerts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let alerts_clone = Arc::clone(&alerts);
        let observer: HeaderAlertCallback = Arc::new(move |msg| {
            alerts_clone.lock().unwrap().push(msg.to_string());
        });

        let run_tok_fixture = ["ws_run_", "test_token_payload.sig123"].concat();
        let mut admit_resp = HttpResponse::json(
            201,
            &json!({
                "run_id": "airun_abc_123",
                "run_token": run_tok_fixture,
                "session_id": "sess_01",
                "turns_endpoint": "https://gw.example.test/v1/turns",
                "complete_endpoint": "https://gw.example.test/v1/runs/airun_abc_123/complete"
            }),
        );
        admit_resp.headers.insert(
            "x-ws-account-alert".to_string(),
            "[\"Low prepaid credit balance ($0.40 remaining)\"]".to_string(),
        );

        let exec_tok_fixture = ["ws_exec_", "test_exec_payload.sig456"].concat();
        let exec_resp = HttpResponse::json(
            201,
            &json!({
                "lease_id": "exlease_xyz_789",
                "exec_token": exec_tok_fixture,
                "afc_exec_endpoint": "https://gw.example.test/v1/exec/leases/exlease_xyz_789/exec",
                "afc_teardown_endpoint": "https://gw.example.test/v1/exec/leases/exlease_xyz_789/teardown",
                "provider": "smolmachines"
            }),
        );

        let complete_resp = HttpResponse::json(
            200,
            &json!({
                "receipt_version": "1.0",
                "run_id": "airun_abc_123",
                "line_items": {
                    "model": { "turns": 1 },
                    "execution": { "leases": 1 }
                },
                "signature": { "alg": "Ed25519", "kid": "k1", "sig": "c2ln" }
            }),
        );

        let transport = Arc::new(ScriptedTransport::new(vec![
            admit_resp,
            exec_resp,
            complete_resp,
        ]));
        let cfg = base_cfg
            .with_header("x-organization", "org_test_1")
            .unwrap()
            .with_header_alert_observer("x-ws-account-alert", observer);
        let client = RunLeaseClient::with_transport(cfg, transport.clone()).unwrap();

        let lease = client
            .open_run(&OpenRunLeaseRequest {
                idempotency_key: "idem_run_1".to_string(),
                session_id: "sess_01".to_string(),
                workload_id: "wl_01".to_string(),
                model: "openai/gpt-6.1-sol".to_string(),
                max_steps: 10,
                max_output_tokens: 8192,
                max_budget_cents: None,
                brief_id: None,
                harness: None,
            })
            .await
            .expect("open run");
        assert_eq!(lease.run_id, "airun_abc_123");
        assert!(!format!("{lease:?}").contains("sig123"));

        let exec_lease = client
            .open_exec_lease(
                "idem_exec_1",
                &OpenExecLeaseRequest {
                    surface: "sandbox".to_string(),
                    session_id: None,
                    ai_gateway_run_id: lease.run_id.clone(),
                    workload_id: "wl_01".to_string(),
                    provider: Some("smolmachines".to_string()),
                    max_budget_cents: None,
                    brief_id: None,
                    harness: None,
                },
            )
            .await
            .expect("open exec lease");
        assert_eq!(exec_lease.lease_id, "exlease_xyz_789");
        assert!(!format!("{exec_lease:?}").contains("sig456"));

        let receipt = client
            .complete_run(
                &lease.complete_endpoint,
                &CompleteRunLeaseRequest {
                    state: RunSettlementState::Completed,
                    close_reason: "completed".to_string(),
                },
            )
            .await
            .expect("complete run");
        assert_eq!(receipt["signature"]["alg"], "Ed25519");
        assert_eq!(receipt["line_items"]["execution"]["leases"], 1);

        assert_eq!(
            alerts.lock().unwrap().as_slice(),
            &["Low prepaid credit balance ($0.40 remaining)".to_string()]
        );

        let sent = transport.recorded();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].header("x-organization"), Some("org_test_1"));
        assert_eq!(sent[0].header("idempotency-key"), Some("idem_run_1"));
        assert_eq!(sent[1].header("idempotency-key"), Some("idem_exec_1"));
        assert_eq!(sent[2].header("x-organization"), Some("org_test_1"));

        // Redirect (302) must fail closed without following Location.
        let mut redir = HttpResponse::json(302, &json!({}));
        redir.headers.insert(
            "location".to_string(),
            "https://other.example.test/v1/runs".to_string(),
        );
        let redir_transport = Arc::new(ScriptedTransport::new(vec![redir]));
        let redir_client = RunLeaseClient::with_transport(
            RunLeaseClientConfig::from_base_url("https://gw.example.test", "api-tok-123").unwrap(),
            redir_transport,
        )
        .unwrap();
        let err = redir_client
            .open_run(&OpenRunLeaseRequest {
                idempotency_key: "idem_2".to_string(),
                session_id: "sess_02".to_string(),
                workload_id: "wl_02".to_string(),
                model: "openai/gpt-6.1-sol".to_string(),
                max_steps: 5,
                max_output_tokens: 4096,
                max_budget_cents: None,
                brief_id: None,
                harness: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, AfcError::Transport { retryable: false, ref message } if message.contains("redirect")),
            "expected non-retryable redirect refusal, got {err:?}"
        );

        // Cross-origin complete_endpoint returned by server must be rejected fail-closed!
        let rogue_tok = ["ws_run_", "test_token_payload.sig999"].concat();
        let rogue_admit = HttpResponse::json(
            201,
            &json!({
                "run_id": "airun_rogue",
                "run_token": rogue_tok,
                "turns_endpoint": "https://gw.example.test/v1/turns",
                "complete_endpoint": "https://evil.example.test/v1/runs/airun_rogue/complete"
            }),
        );
        let rogue_client = RunLeaseClient::with_transport(
            RunLeaseClientConfig::from_base_url("https://gw.example.test", "api-tok-123").unwrap(),
            Arc::new(ScriptedTransport::new(vec![rogue_admit])),
        )
        .unwrap();
        assert!(
            rogue_client
                .open_run(&OpenRunLeaseRequest {
                    idempotency_key: "idem_3".to_string(),
                    session_id: "sess_03".to_string(),
                    workload_id: "wl_03".to_string(),
                    model: "openai/gpt-6.1-sol".to_string(),
                    max_steps: 5,
                    max_output_tokens: 4096,
                    max_budget_cents: None,
                    brief_id: None,
                    harness: None,
                })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fetch_account_validates_policy_appends_bounded_query_and_surfaces_402_billing_url() {
        let alerts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let alerts_clone = Arc::clone(&alerts);
        let observer: HeaderAlertCallback = Arc::new(move |msg| {
            alerts_clone.lock().unwrap().push(msg.to_string());
        });

        let account_resp = HttpResponse::json(
            200,
            &json!({
                "contract_version": "1.0",
                "standing": { "organization_id": "org_1", "organization_name": "Acme" },
                "balance": {
                    "readiness": "funded",
                    "available": { "units": "1200000", "usd": "$1.00" }
                },
                "alerts": [{ "message": "Auto-reload disabled" }]
            }),
        );
        let err_402 = HttpResponse::json(
            402,
            &json!({
                "error": "insufficient_credits",
                "message": "Prepaid credit balance exhausted",
                "billing_url": "https://billing.example.test/settings/billing"
            }),
        );
        let err_402_unsafe = HttpResponse::json(
            402,
            &json!({
                "error": "insufficient_credits",
                "message": "Prepaid credit balance exhausted",
                "billing_url": "http://insecure.example.test/billing"
            }),
        );

        let transport = Arc::new(ScriptedTransport::new(vec![
            account_resp,
            err_402,
            err_402_unsafe,
        ]));
        let cfg = RunLeaseClientConfig::from_base_url("https://gw.example.test", "api-tok-123")
            .unwrap()
            .with_header("x-organization", "org_1")
            .unwrap()
            .with_header_alert_observer("x-ws-account-alert", observer);
        let client = RunLeaseClient::with_transport(cfg, transport.clone()).unwrap();

        // Out-of-bounds recent_limit fails closed before issuing HTTP request.
        assert!(
            client
                .fetch_account(&AccountQuery {
                    scope: None,
                    window: None,
                    recent_limit: Some(0),
                })
                .await
                .is_err()
        );
        assert!(
            client
                .fetch_account(&AccountQuery {
                    scope: None,
                    window: None,
                    recent_limit: Some(51),
                })
                .await
                .is_err()
        );
        assert!(transport.recorded().is_empty());

        let acct = client
            .fetch_account(&AccountQuery {
                scope: Some(AccountScope::Organization),
                window: Some(AccountWindow::Days7),
                recent_limit: Some(5),
            })
            .await
            .expect("fetch account");
        assert_eq!(acct["balance"]["available"]["usd"], "$1.00");
        assert_eq!(
            alerts.lock().unwrap().as_slice(),
            &["Auto-reload disabled".to_string()]
        );

        let req0 = &transport.recorded()[0];
        assert_eq!(req0.method, "GET");
        assert_eq!(
            req0.url,
            "https://gw.example.test/v1/account?scope=organization&window=7d&recent_limit=5"
        );
        assert_eq!(req0.header("x-organization"), Some("org_1"));

        // 402 preserves HTTPS billing_url on BudgetExceeded.
        let err = client
            .open_run(&OpenRunLeaseRequest {
                idempotency_key: "idem_402".to_string(),
                session_id: "sess_402".to_string(),
                workload_id: "wl_402".to_string(),
                model: "openai/gpt-6.1-sol".to_string(),
                max_steps: 2,
                max_output_tokens: 1024,
                max_budget_cents: Some(50),
                brief_id: Some("brief_1".to_string()),
                harness: Some("afc".to_string()),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                AfcError::BudgetExceeded { ref message, .. }
                    if message.contains("Prepaid credit balance exhausted")
                        && message.contains("https://billing.example.test/settings/billing")
            ),
            "expected BudgetExceeded with billing_url, got: {err:?}"
        );

        // Plain-HTTP billing_url is rejected and omitted from error output.
        let err_unsafe = client
            .open_run(&OpenRunLeaseRequest {
                idempotency_key: "idem_402_b".to_string(),
                session_id: "sess_402_b".to_string(),
                workload_id: "wl_402_b".to_string(),
                model: "openai/gpt-6.1-sol".to_string(),
                max_steps: 2,
                max_output_tokens: 1024,
                max_budget_cents: None,
                brief_id: None,
                harness: None,
            })
            .await
            .unwrap_err();
        assert!(!err_unsafe.to_string().contains("insecure.example.test"));
    }

    #[tokio::test]
    async fn lease_client_rejects_same_host_off_prefix_urls_and_redacts_custom_token_in_alerts() {
        let alerts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let alerts_clone = Arc::clone(&alerts);
        let observer: HeaderAlertCallback = Arc::new(move |msg| {
            alerts_clone.lock().unwrap().push(msg.to_string());
        });

        let custom_run_tok = "custom_nonprefixed_lease_secret_4242";
        let off_prefix_resp = HttpResponse::json(
            201,
            &json!({
                "run_id": "airun_tenant_1",
                "run_token": custom_run_tok,
                "turns_endpoint": "https://gw.example.test/tenant-a/v1/turns",
                "complete_endpoint": "https://gw.example.test/tenant-b/v1/steal"
            }),
        );
        let ok_resp = HttpResponse::json(
            201,
            &json!({
                "run_id": "airun_tenant_2",
                "run_token": custom_run_tok,
                "turns_endpoint": "https://gw.example.test/tenant-a/v1/turns",
                "complete_endpoint": "https://gw.example.test/tenant-a/v1/runs/airun_tenant_2/complete",
                "inline_alerts": [format!("debug: minted {custom_run_tok}\u{001b}]2;evil\u{0007}")]
            }),
        );

        let transport = Arc::new(ScriptedTransport::new(vec![off_prefix_resp, ok_resp]));
        let cfg =
            RunLeaseClientConfig::from_base_url("https://gw.example.test/tenant-a", "root-secret")
                .unwrap()
                .with_header_alert_observer("x-alert", observer);
        let client = RunLeaseClient::with_transport(cfg, transport).unwrap();

        let req = OpenRunLeaseRequest {
            idempotency_key: "idem_t1".to_string(),
            session_id: "sess_t1".to_string(),
            workload_id: "wl_t1".to_string(),
            model: "openai/gpt-6.1-sol".to_string(),
            max_steps: 2,
            max_output_tokens: 1024,
            max_budget_cents: None,
            brief_id: None,
            harness: None,
        };
        let err = client.open_run(&req).await.unwrap_err();
        assert!(
            matches!(err, AfcError::InvalidProtocol(ref msg) if msg.contains("/tenant-a/v1/")),
            "expected off-prefix rejection, got: {err:?}"
        );

        let admitted = client.open_run(&req).await.expect("valid tenant-a run");
        assert_eq!(admitted.run_id, "airun_tenant_2");
        let seen = alerts.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            !seen[0].contains(custom_run_tok) && !seen[0].contains('\u{001b}'),
            "inline alert leaked custom token or escape sequence: {:?}",
            seen[0]
        );
    }
}
