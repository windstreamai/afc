//! Framework-independent reference HTTP turn handler (`TurnHandler<A, C, M, U>`).
//!
//! Core boundary guarantees:
//! - Preserves 3-channel prompt separation (`PromptChannels`) via [`PromptComposer::inject_server_charter`];
//!   never demotes `system` messages to `user` and never duplicates charters.
//! - Carries configurable `model`, `max_output_tokens`, `session_id`, and `reasoning_effort`
//!   with fail-closed `UnsupportedReasoningEffort` rejection when a backend cannot honor effort.
//! - Validates requested models against the resolved [`CharterSpec`] (`403 charter_denied`).
//! - Records token usage BEFORE validating terminal `stop_reason`, model confirmation, or
//!   tool output so truncated or invalid model completions are still accounted for.
//! - Emits structured JSON error codes and exact HTTP statuses instead of collapsing failures
//!   into a blanket `503`.

use std::collections::BTreeMap;
use std::sync::Arc;

use afc_charter::{CharterSpec, ComposedChannels, PromptComposer};
use afc_core::{
    AfcError, AfcResult, CONTRACT_VERSION, CharterReceiptRef, FINISH_TOOL_NAME, PromptChannels,
    ReasoningEffort, StopReason, TokenUsage, ToolChoicePolicy, TurnItem, async_trait, models_match,
    parse_turn_output, validate_channels, validate_history,
};
use serde::{Deserialize, Serialize};

use crate::gateway::{
    DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS, DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
    GatewayErrorBody, GatewayTurnRequest, GatewayTurnResponse, SessionIdPolicy,
};
use crate::transport::{BoxFuture, HttpRequest, HttpResponse, HttpTransport, TransportError};

/// Authenticated caller identity returned by [`Authenticator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerAuthority {
    pub tenant_id: String,
    pub actor_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

/// Input passed from [`TurnHandler`] to [`ModelCompleter`] after authentication,
/// charter resolution, model allowlist check, and 3-channel server charter injection.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCompletionInput {
    pub model: String,
    pub channels: PromptChannels,
    pub items: Vec<TurnItem>,
    pub max_output_tokens: u32,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub tool_choice: Option<ToolChoicePolicy>,
    pub metadata: BTreeMap<String, String>,
}

/// Raw completion output returned by [`ModelCompleter`].
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCompletionOutput {
    pub model: String,
    pub provider: String,
    pub stop_reason: StopReason,
    pub items: Vec<TurnItem>,
    pub usage: TokenUsage,
    pub request_id: String,
}

/// Authenticates an inbound gateway [`HttpRequest`].
#[async_trait]
pub trait Authenticator: Send + Sync {
    async fn authenticate(&self, request: &HttpRequest) -> AfcResult<Option<CallerAuthority>>;
}

/// Resolves the authoritative [`CharterSpec`] for `(authority, session_id)`.
#[async_trait]
pub trait CharterResolver: Send + Sync {
    async fn resolve_charter(
        &self,
        authority: &CallerAuthority,
        session_id: &str,
    ) -> AfcResult<Option<CharterSpec>>;
}

/// Upstream model execution seam invoked by [`TurnHandler`].
#[async_trait]
pub trait ModelCompleter: Send + Sync {
    /// Declares whether the underlying backend can honor and confirm `effort`.
    /// Defaults to `true`; override to return `false` for backends that cannot confirm effort.
    fn supports_reasoning_effort(&self, _effort: ReasoningEffort) -> bool {
        true
    }

    async fn complete(&self, input: ModelCompletionInput) -> AfcResult<ModelCompletionOutput>;
}

/// Usage accounting seam invoked BEFORE terminal status/output validation.
#[async_trait]
pub trait UsageRecorder: Send + Sync {
    async fn record_usage(
        &self,
        authority: &CallerAuthority,
        session_id: &str,
        completion: &ModelCompletionOutput,
    ) -> AfcResult<()>;
}

#[async_trait]
impl<T: Authenticator + ?Sized> Authenticator for Arc<T> {
    async fn authenticate(&self, request: &HttpRequest) -> AfcResult<Option<CallerAuthority>> {
        (**self).authenticate(request).await
    }
}

#[async_trait]
impl<T: CharterResolver + ?Sized> CharterResolver for Arc<T> {
    async fn resolve_charter(
        &self,
        authority: &CallerAuthority,
        session_id: &str,
    ) -> AfcResult<Option<CharterSpec>> {
        (**self).resolve_charter(authority, session_id).await
    }
}

#[async_trait]
impl<T: ModelCompleter + ?Sized> ModelCompleter for Arc<T> {
    fn supports_reasoning_effort(&self, effort: ReasoningEffort) -> bool {
        (**self).supports_reasoning_effort(effort)
    }

    async fn complete(&self, input: ModelCompletionInput) -> AfcResult<ModelCompletionOutput> {
        (**self).complete(input).await
    }
}

#[async_trait]
impl<T: UsageRecorder + ?Sized> UsageRecorder for Arc<T> {
    async fn record_usage(
        &self,
        authority: &CallerAuthority,
        session_id: &str,
        completion: &ModelCompletionOutput,
    ) -> AfcResult<()> {
        (**self)
            .record_usage(authority, session_id, completion)
            .await
    }
}

/// Configurable server-side bounds for [`TurnHandler`].
#[derive(Debug, Clone)]
pub struct TurnHandlerConfig {
    pub max_request_bytes: usize,
    pub max_output_tokens_limit: u32,
    pub session_id_policy: SessionIdPolicy,
}

impl Default for TurnHandlerConfig {
    fn default() -> Self {
        Self {
            max_request_bytes: DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
            max_output_tokens_limit: DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS,
            session_id_policy: SessionIdPolicy::default(),
        }
    }
}

impl TurnHandlerConfig {
    pub fn with_max_request_bytes(mut self, max_bytes: usize) -> Self {
        self.max_request_bytes = max_bytes;
        self
    }

    pub fn with_max_output_tokens_limit(mut self, limit: u32) -> Self {
        self.max_output_tokens_limit = limit;
        self
    }

    pub fn with_session_id_policy(mut self, policy: SessionIdPolicy) -> Self {
        self.session_id_policy = policy;
        self
    }
}

/// Framework-independent HTTP handler for the bounded `code` space gateway route.
pub struct TurnHandler<A, C, M, U> {
    authenticator: A,
    charter_resolver: C,
    completer: M,
    usage_recorder: U,
    config: TurnHandlerConfig,
}

impl<A, C, M, U> TurnHandler<A, C, M, U>
where
    A: Authenticator,
    C: CharterResolver,
    M: ModelCompleter,
    U: UsageRecorder,
{
    pub fn new(authenticator: A, charter_resolver: C, completer: M, usage_recorder: U) -> Self {
        Self::with_config(
            authenticator,
            charter_resolver,
            completer,
            usage_recorder,
            TurnHandlerConfig::default(),
        )
    }

    pub fn with_config(
        authenticator: A,
        charter_resolver: C,
        completer: M,
        usage_recorder: U,
        config: TurnHandlerConfig,
    ) -> Self {
        Self {
            authenticator,
            charter_resolver,
            completer,
            usage_recorder,
            config,
        }
    }

    /// Handles a single HTTP turn request and produces a structured JSON [`HttpResponse`].
    pub async fn handle(&self, request: &HttpRequest) -> HttpResponse {
        if !request.method.eq_ignore_ascii_case("POST") {
            return structured_error(405, "method_not_allowed", "only POST is supported", false);
        }

        let authority = match self.authenticator.authenticate(request).await {
            Ok(Some(auth)) => auth,
            Ok(None) => {
                return structured_error(
                    401,
                    "unauthorized",
                    "missing or invalid caller credentials",
                    false,
                );
            }
            Err(err) => return afc_error_response(&err),
        };

        if request.body.len() > self.config.max_request_bytes {
            return structured_error(
                413,
                "budget_exceeded",
                format!(
                    "request body size {} exceeds server limit of {} bytes",
                    request.body.len(),
                    self.config.max_request_bytes
                ),
                false,
            );
        }

        let wire: GatewayTurnRequest = match serde_json::from_slice(&request.body) {
            Ok(parsed) => parsed,
            Err(err) => {
                return structured_error(
                    400,
                    "invalid_protocol",
                    format!("malformed gateway turn request: {err}"),
                    false,
                );
            }
        };

        if wire.contract_version != CONTRACT_VERSION {
            return structured_error(
                400,
                "invalid_protocol",
                format!(
                    "unsupported contract_version '{}'; expected '{CONTRACT_VERSION}'",
                    wire.contract_version
                ),
                false,
            );
        }

        if let Err(err) = self.config.session_id_policy.validate(&wire.session_id) {
            return afc_error_response(&err);
        }

        if wire.model.trim().is_empty() {
            return structured_error(400, "invalid_protocol", "model must be non-empty", false);
        }

        if wire.max_output_tokens == 0
            || wire.max_output_tokens > self.config.max_output_tokens_limit
        {
            return structured_error(
                400,
                "invalid_protocol",
                format!(
                    "max_output_tokens {} outside allowed range 1..={}",
                    wire.max_output_tokens, self.config.max_output_tokens_limit
                ),
                false,
            );
        }

        if wire.channels.charter.is_some() {
            return structured_error(
                400,
                "invalid_protocol",
                "client must not supply channels.charter; charter is resolved authoritatively by the server",
                false,
            );
        }

        if let Err(err) = validate_channels(&wire.channels) {
            return afc_error_response(&err);
        }

        if let Err(err) = validate_history(&wire.items) {
            return afc_error_response(&err);
        }

        let charter = match self
            .charter_resolver
            .resolve_charter(&authority, &wire.session_id)
            .await
        {
            Ok(Some(spec)) => spec,
            Ok(None) => {
                return structured_error(
                    404,
                    "session_unavailable",
                    format!(
                        "session '{}' is unavailable for caller '{}'",
                        wire.session_id, authority.actor_id
                    ),
                    false,
                );
            }
            Err(err) => return afc_error_response(&err),
        };

        if let Err(err) = charter.validate() {
            return structured_error(
                503,
                "charter_unavailable",
                format!("resolved charter is invalid: {err}"),
                false,
            );
        }

        if !charter.permits_model(&wire.model) {
            return structured_error(
                403,
                "charter_denied",
                format!(
                    "model '{}' is not permitted by charter '{}' revision '{}'",
                    wire.model, charter.id, charter.revision
                ),
                false,
            );
        }

        if let Some(effort) = wire.reasoning_effort
            && !self.completer.supports_reasoning_effort(effort)
        {
            return afc_error_response(&AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: "turn-handler".to_string(),
                reason: "configured upstream model completer cannot honor this reasoning effort"
                    .to_string(),
            });
        }

        // Authoritative server-side 3-channel composition: rejects any duplicate charter
        // embedded in protocol or project_context and preserves all 3 channels distinctly.
        let composed = match PromptComposer::inject_server_charter(
            ComposedChannels {
                charter: None,
                protocol: wire.channels.protocol,
                project_context: wire.channels.project_context,
                charter_receipt: None,
            },
            &charter,
        ) {
            Ok(composed) => composed,
            Err(err) => {
                return structured_error(
                    400,
                    "invalid_protocol",
                    format!("charter channel composition rejected: {err}"),
                    false,
                );
            }
        };

        let receipt = match composed.charter_receipt {
            Some(r) => r,
            None => charter.receipt(),
        };

        let authoritative_channels = PromptChannels {
            charter: composed.charter,
            protocol: composed.protocol,
            project_context: composed.project_context,
        };

        let inferred_tool_choice = wire.tool_choice.or_else(|| {
            let tools = wire.tools.as_ref()?;
            if tools.len() == 1
                && tools[0].get("name").and_then(serde_json::Value::as_str)
                    == Some(FINISH_TOOL_NAME)
            {
                Some(ToolChoicePolicy::FinishOnly)
            } else {
                None
            }
        });

        let completion_input = ModelCompletionInput {
            model: wire.model.clone(),
            channels: authoritative_channels,
            items: wire.items,
            max_output_tokens: wire.max_output_tokens,
            reasoning_effort: wire.reasoning_effort,
            tool_choice: inferred_tool_choice,
            metadata: wire.metadata,
        };

        let completion = match self.completer.complete(completion_input).await {
            Ok(out) => out,
            Err(AfcError::RejectedResponse { response, source }) => {
                // Adapter-level rejection still carries chargeable model usage.
                if let Some(usage) = response.usage {
                    let completion = ModelCompletionOutput {
                        model: response.model,
                        provider: response.provider.unwrap_or_else(|| "unknown".into()),
                        stop_reason: response.stop_reason,
                        items: vec![],
                        usage,
                        request_id: response.request_id.unwrap_or_default(),
                    };
                    if let Err(err) = self
                        .usage_recorder
                        .record_usage(&authority, &wire.session_id, &completion)
                        .await
                    {
                        return afc_error_response(&err);
                    }
                }
                return afc_error_response(&source);
            }
            Err(err) => return afc_error_response(&err),
        };

        // CRITICAL INVARIANT: record usage BEFORE validating model confirmation,
        // terminal stop_reason, or output tool calls so truncated/invalid outputs are accounted for.
        if let Err(err) = self
            .usage_recorder
            .record_usage(&authority, &wire.session_id, &completion)
            .await
        {
            return afc_error_response(&err);
        }

        if !models_match(&wire.model, &completion.model) {
            return structured_error(
                502,
                "model_mismatch",
                format!(
                    "upstream returned model '{}', expected '{}'",
                    completion.model, wire.model
                ),
                false,
            );
        }

        if !completion.stop_reason.is_completed() {
            return structured_error(
                502,
                "incomplete_response",
                format!(
                    "upstream completion stopped with {:?}, expected Completed",
                    completion.stop_reason
                ),
                false,
            );
        }

        if let Err(err) = parse_turn_output(&completion.items) {
            return structured_error(
                502,
                "invalid_protocol",
                format!("upstream completion violated code space protocol: {err}"),
                false,
            );
        }

        let confirmed_model = (completion.model != wire.model).then(|| completion.model.clone());
        let response_body = GatewayTurnResponse {
            contract_version: CONTRACT_VERSION.to_string(),
            model: wire.model,
            confirmed_model,
            provider: completion.provider,
            stop_reason: completion.stop_reason,
            items: completion.items,
            usage: Some(completion.usage),
            request_id: completion.request_id,
            charter_receipt: CharterReceiptRef {
                id: receipt.id,
                revision: receipt.revision,
                sha256: Some(receipt.sha256),
            },
            billing: None,
        };

        let value =
            serde_json::to_value(&response_body).expect("GatewayTurnResponse serialization valid");
        HttpResponse::json(200, &value)
    }
}

/// In-process [`HttpTransport`] bridge directly invoking a [`TurnHandler`].
///
/// Enables full client <-> handler wire contract tests 100% offline with zero sockets.
pub struct HandlerTransport<A, C, M, U> {
    handler: Arc<TurnHandler<A, C, M, U>>,
}

impl<A, C, M, U> HandlerTransport<A, C, M, U>
where
    A: Authenticator + 'static,
    C: CharterResolver + 'static,
    M: ModelCompleter + 'static,
    U: UsageRecorder + 'static,
{
    pub fn new(handler: Arc<TurnHandler<A, C, M, U>>) -> Self {
        Self { handler }
    }
}

impl<A, C, M, U> HttpTransport for HandlerTransport<A, C, M, U>
where
    A: Authenticator + 'static,
    C: CharterResolver + 'static,
    M: ModelCompleter + 'static,
    U: UsageRecorder + 'static,
{
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move { Ok(self.handler.handle(&request).await) })
    }
}

fn afc_error_response(err: &AfcError) -> HttpResponse {
    structured_error(
        err.http_status(),
        err.error_code(),
        err.to_string(),
        err.is_retryable(),
    )
}

fn structured_error(
    status: u16,
    error_code: &str,
    message: impl Into<String>,
    retryable: bool,
) -> HttpResponse {
    let body = GatewayErrorBody {
        contract_version: CONTRACT_VERSION.to_string(),
        error_code: error_code.to_string(),
        message: message.into(),
        retryable,
        billing_url: None,
    };
    let value = serde_json::to_value(&body).expect("GatewayErrorBody serialization valid");
    HttpResponse::json(status, &value)
}
