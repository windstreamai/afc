//! Explicit LM Studio Responses integration. No cloud fallback or implicit credentials.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afc_core::{
    AfcError, AfcResult, ModelClient, SecretRedactor, StopReason, TurnItem, TurnRequest,
    TurnResponse, async_trait,
};
use serde_json::{Value, json};

use crate::openai::{
    OpenAiWireOptions, decode_responses_response, decode_usage, encode_responses_request,
};
use crate::transport::{
    EndpointPolicy, HttpRequest, HttpTransport, ReqwestTransport, TransportError,
};

pub const LMSTUDIO_PROVIDER_ID: &str = "lmstudio";
pub const DEFAULT_LMSTUDIO_ENDPOINT: &str = "http://localhost:1234/v1/responses";

/// Configuration for native function calls through LM Studio's Responses endpoint.
#[derive(Clone)]
pub struct LmStudioConfig {
    pub endpoint: String,
    /// Only an explicitly supplied LM Studio token is sent; `None` omits Authorization.
    pub api_token: Option<String>,
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

impl Default for LmStudioConfig {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_LMSTUDIO_ENDPOINT.into(),
            api_token: None,
            max_output_tokens: 8192,
            timeout: Duration::from_secs(120),
        }
    }
}

/// Opt-in diagnostic file with redacted JSON bodies and no HTTP headers.
///
/// A fresh file is required to avoid overwriting or mixing runs. Redaction removes
/// known credentials, not arbitrary private source code or task content.
pub struct WireTrace {
    file: Mutex<File>,
    redactor: SecretRedactor,
    run_id: String,
}

impl WireTrace {
    pub fn create(path: &Path, run_id: &str, redactor: SecretRedactor) -> AfcResult<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(Self {
            file: Mutex::new(options.open(path)?),
            redactor,
            run_id: run_id.into(),
        })
    }

    fn record(&self, attempt_id: &str, event: &str, data: Value) -> AfcResult<()> {
        let mut value = json!({
            "version": 1,
            "run_id": self.run_id,
            "attempt_id": attempt_id,
            "timestamp_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis(),
            "event": event,
            "data": data,
        });
        self.redactor.redact_json_value(&mut value);
        let mut bytes = serde_json::to_vec(&value)
            .map_err(|e| AfcError::InvalidProtocol(format!("cannot encode wire trace: {e}")))?;
        bytes.push(b'\n');
        let mut file = self
            .file
            .lock()
            .map_err(|_| AfcError::Execution("wire trace lock poisoned".into()))?;
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(())
    }
}

pub struct LmStudioResponsesAdapter {
    config: LmStudioConfig,
    transport: Arc<dyn HttpTransport>,
    trace: Option<Arc<WireTrace>>,
}

impl LmStudioResponsesAdapter {
    pub fn new(config: LmStudioConfig) -> AfcResult<Self> {
        Self::with_transport(
            config,
            Arc::new(ReqwestTransport::new().map_err(map_transport_error)?),
        )
    }

    pub fn with_transport(
        mut config: LmStudioConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.max_output_tokens == 0 || config.timeout.is_zero() {
            return Err(AfcError::InvalidProtocol(
                "LM Studio token limit and timeout must be positive".into(),
            ));
        }
        if config
            .api_token
            .as_ref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(AfcError::Unauthorized(
                "LM Studio token must be non-empty when supplied".into(),
            ));
        }
        let policy = EndpointPolicy::explicit_https_or_localhost([config.endpoint.as_str()])
            .map_err(map_transport_error)?
            .with_exact_path("/v1/responses");
        config.endpoint = policy
            .validate(&config.endpoint)
            .map_err(map_transport_error)?
            .to_string();
        Ok(Self {
            config,
            transport,
            trace: None,
        })
    }

    pub fn with_trace(mut self, trace: Arc<WireTrace>) -> Self {
        self.trace = Some(trace);
        self
    }

    fn trace(&self, attempt: &str, event: &str, mut data: Value) -> AfcResult<()> {
        if let Some(trace) = &self.trace {
            // Library callers need not separately register the configured HTTP token.
            SecretRedactor::with_secrets(self.config.api_token.iter()).redact_json_value(&mut data);
            trace.record(attempt, event, data)?;
        }
        Ok(())
    }
}

/// Preserve all three prompt channels and only advertise AFC's two native tools.
/// Effort support varies by loaded model and cannot currently be confirmed.
pub fn encode_lmstudio_request(request: &TurnRequest, max_output_tokens: u32) -> AfcResult<Value> {
    if let Some(effort) = request.reasoning_effort {
        return Err(AfcError::UnsupportedReasoningEffort {
            effort,
            adapter: LMSTUDIO_PROVIDER_ID.into(),
            reason: "LM Studio model effort support is not confirmed; use --effort none".into(),
        });
    }
    // Neither local nor foreign provider reasoning state has a confirmed replay format here.
    let mut local_request = request.clone();
    local_request
        .items
        .retain(|item| !matches!(item, TurnItem::OpaqueReasoning { .. }));
    let mut body = encode_responses_request(
        &local_request,
        &OpenAiWireOptions {
            default_max_output_tokens: max_output_tokens,
            supported_efforts: vec![],
        },
    )?;
    // OpenAI's encrypted reasoning replay is not an LM Studio capability.
    body.as_object_mut()
        .expect("Responses request object")
        .remove("include");
    Ok(body)
}

/// Strict decoding, retaining metadata even when no executable turn can be produced.
pub fn decode_lmstudio_response(raw: &Value, expected_model: &str) -> AfcResult<TurnResponse> {
    match decode_responses_response(raw, expected_model) {
        Ok(mut response) => {
            response.provider = Some(LMSTUDIO_PROVIDER_ID.into());
            for item in &mut response.items {
                if let TurnItem::OpaqueReasoning { provider, .. } = item {
                    *provider = LMSTUDIO_PROVIDER_ID.into();
                }
            }
            Ok(response)
        }
        Err(source) => Err(rejected_response(raw, source)),
    }
}

fn rejected_response(raw: &Value, source: AfcError) -> AfcError {
    let stop_reason = match &source {
        AfcError::IncompleteResponse { stop_reason, .. } => stop_reason.clone(),
        _ if raw.get("status").and_then(Value::as_str) == Some("completed") => {
            StopReason::Completed
        }
        _ => StopReason::Incomplete,
    };
    AfcError::RejectedResponse {
        response: Box::new(TurnResponse {
            model: raw
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("<missing>")
                .into(),
            items: vec![],
            stop_reason,
            usage: raw.get("usage").and_then(decode_usage),
            request_id: raw.get("id").and_then(Value::as_str).map(String::from),
            charter_receipt: None,
            provider: Some(LMSTUDIO_PROVIDER_ID.into()),
        }),
        source: Box::new(source),
    }
}

#[async_trait]
impl ModelClient for LmStudioResponsesAdapter {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let payload = encode_lmstudio_request(request, self.config.max_output_tokens)?;
        let body = serde_json::to_vec(&payload).map_err(|e| {
            AfcError::InvalidProtocol(format!("cannot encode LM Studio request: {e}"))
        })?;
        let attempt = uuid::Uuid::new_v4().to_string();
        self.trace(
            &attempt,
            "request",
            json!({"endpoint": self.config.endpoint, "body": payload}),
        )?;
        let mut http = HttpRequest::post_json(&self.config.endpoint, body, self.config.timeout);
        if let Some(token) = &self.config.api_token {
            http = http.with_bearer_token(token);
        }
        let response = match self.transport.send(http).await {
            Ok(response) => response,
            Err(err) => {
                self.trace(
                    &attempt,
                    "transport_error",
                    json!({"error": err.to_string()}),
                )?;
                return Err(map_transport_error(err));
            }
        };
        let raw: Result<Value, _> = serde_json::from_slice(&response.body);
        if let Err(err) = self.trace(&attempt, "response", json!({
            "status": response.status,
            "body": raw.as_ref().cloned().unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&response.body).into_owned())),
        })) {
            // A diagnostic disk failure must not discard usage from a received response.
            return Err(match raw.as_ref() { Ok(raw) => rejected_response(raw, err), Err(_) => err });
        }
        if !response.is_success() {
            let status = response.status;
            // Body is available in the opt-in trace; never echo arbitrary server payloads.
            let message = format!("LM Studio returned HTTP {status}");
            return Err(match status {
                401 | 403 => AfcError::Unauthorized(message),
                _ => AfcError::Transport {
                    retryable: matches!(status, 429 | 500..=599),
                    message,
                },
            });
        }
        let result = raw
            .as_ref()
            .map_err(|_| AfcError::InvalidProtocol("LM Studio returned invalid JSON".into()))
            .and_then(|raw| decode_lmstudio_response(raw, &request.model));
        if let Err(err) = self.trace(&attempt, "validation", match &result {
            Ok(_) => json!({"accepted": true}),
            Err(err) => json!({"accepted": false, "error_code": err.error_code(), "error": err.to_string()}),
        }) {
            return Err(match raw.as_ref() { Ok(raw) => rejected_response(raw, err), Err(_) => err });
        }
        result
    }
}

fn map_transport_error(err: TransportError) -> AfcError {
    match err {
        TransportError::InvalidEndpoint(message) => AfcError::InvalidProtocol(message),
        TransportError::Timeout(message) => AfcError::Transport {
            retryable: true,
            message,
        },
        TransportError::Network { retryable, message } => {
            AfcError::Transport { retryable, message }
        }
    }
}
