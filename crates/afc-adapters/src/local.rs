//! Shared local runtime selection, transport, metering and diagnostics. No cloud fallback or implicit credentials.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use afc_core::{
    AfcError, AfcResult, ModelClient, ReasoningEffort, SecretRedactor, StopReason, TurnRequest,
    TurnResponse, async_trait,
};
use serde_json::{Value, json};

use crate::lmstudio::{LMSTUDIO_PROVIDER_ID, decode_lmstudio_response, encode_lmstudio_request};
use crate::ollama::{
    OLLAMA_PROVIDER_ID, decode_ollama_response, decode_ollama_usage, encode_ollama_request,
};
use crate::openai::decode_usage;
use crate::transport::{
    EndpointPolicy, HttpRequest, HttpTransport, ReqwestTransport, TransportError,
};

pub const DEFAULT_LMSTUDIO_ENDPOINT: &str = "http://localhost:1234/v1/responses";
pub const DEFAULT_OLLAMA_ENDPOINT: &str = "http://localhost:11434/api/chat";

/// Operator-selected runtime. No automatic discovery or model substitution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalRuntime {
    LmStudio,
    Ollama,
}

/// The request and response format used by a runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalProtocol {
    Responses,
    OllamaChat,
}

/// What AFC can request on the wire. A model can still fail to produce a valid call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalCapabilities {
    pub protocol: LocalProtocol,
    /// Can explicitly require a function call, beyond narrowing the advertised tools.
    pub required_tool_choice: bool,
    pub supported_efforts: &'static [ReasoningEffort],
}

impl LocalRuntime {
    pub const ALL: [Self; 2] = [Self::LmStudio, Self::Ollama];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LmStudio => LMSTUDIO_PROVIDER_ID,
            Self::Ollama => OLLAMA_PROVIDER_ID,
        }
    }

    pub const fn token_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::LmStudio => &["LM_STUDIO_API_TOKEN"],
            Self::Ollama => &["OLLAMA_API_TOKEN"],
        }
    }

    pub const fn default_endpoint(self) -> &'static str {
        match self {
            Self::LmStudio => DEFAULT_LMSTUDIO_ENDPOINT,
            Self::Ollama => DEFAULT_OLLAMA_ENDPOINT,
        }
    }

    pub const fn capabilities(self) -> LocalCapabilities {
        match self {
            Self::LmStudio => LocalCapabilities {
                protocol: LocalProtocol::Responses,
                required_tool_choice: true,
                supported_efforts: &[],
            },
            Self::Ollama => LocalCapabilities {
                protocol: LocalProtocol::OllamaChat,
                required_tool_choice: false,
                supported_efforts: &[],
            },
        }
    }

    pub fn validate_effort(self, requested: Option<ReasoningEffort>) -> AfcResult<()> {
        if let Some(effort) = requested
            && !self.capabilities().supported_efforts.contains(&effort)
        {
            return Err(AfcError::UnsupportedReasoningEffort {
                effort,
                adapter: self.as_str().into(),
                reason: "local model effort support is not confirmed; use --effort none".into(),
            });
        }
        Ok(())
    }
}

impl std::fmt::Display for LocalRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for LocalRuntime {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|r| value.trim().eq_ignore_ascii_case(r.as_str()))
            .ok_or_else(|| "expected local runtime lmstudio or ollama".into())
    }
}

#[derive(Clone)]
pub struct LocalConfig {
    pub runtime: LocalRuntime,
    pub endpoint: String,
    /// Only an explicitly supplied runtime token is sent.
    pub api_token: Option<String>,
    pub max_output_tokens: u32,
    pub timeout: Duration,
}

impl LocalConfig {
    pub fn new(runtime: LocalRuntime) -> Self {
        Self {
            runtime,
            endpoint: runtime.default_endpoint().into(),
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

    fn record(
        &self,
        runtime: LocalRuntime,
        attempt_id: &str,
        event: &str,
        data: Value,
    ) -> AfcResult<()> {
        let mut value = json!({
            "version": 1,
            "runtime": runtime.as_str(),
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

pub struct LocalAdapter {
    config: LocalConfig,
    transport: Arc<dyn HttpTransport>,
    trace: Option<Arc<WireTrace>>,
}

impl LocalAdapter {
    pub fn new(config: LocalConfig) -> AfcResult<Self> {
        Self::with_transport(
            config,
            Arc::new(ReqwestTransport::new().map_err(map_transport_error)?),
        )
    }

    pub fn with_transport(
        mut config: LocalConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> AfcResult<Self> {
        if config.max_output_tokens == 0 || config.timeout.is_zero() {
            return Err(AfcError::InvalidProtocol(
                "local runtime token limit and timeout must be positive".into(),
            ));
        }
        if config
            .api_token
            .as_ref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(AfcError::Unauthorized(
                "local runtime token must be non-empty when supplied".into(),
            ));
        }
        let policy = EndpointPolicy::explicit_https_or_localhost([config.endpoint.as_str()])
            .map_err(map_transport_error)?
            .with_exact_path(match config.runtime.capabilities().protocol {
                LocalProtocol::Responses => "/v1/responses",
                LocalProtocol::OllamaChat => "/api/chat",
            });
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

    fn trace(&self, attempt: &str, event: &str, data: impl FnOnce() -> Value) -> AfcResult<()> {
        if let Some(trace) = &self.trace {
            let mut data = data();
            // Library callers need not separately register the configured HTTP token.
            SecretRedactor::with_secrets(self.config.api_token.iter()).redact_json_value(&mut data);
            trace.record(self.config.runtime, attempt, event, data)?;
        }
        Ok(())
    }
}

pub(crate) fn rejected_response(runtime: LocalRuntime, raw: &Value, source: AfcError) -> AfcError {
    let (completed, usage, request_id) = match runtime.capabilities().protocol {
        LocalProtocol::Responses => (
            raw["status"] == "completed",
            raw.get("usage").and_then(decode_usage),
            raw.get("id").and_then(Value::as_str).map(String::from),
        ),
        LocalProtocol::OllamaChat => (
            raw["done"] == true && raw["done_reason"] == "stop",
            decode_ollama_usage(raw),
            None,
        ),
    };
    let stop_reason = match &source {
        AfcError::IncompleteResponse { stop_reason, .. } => stop_reason.clone(),
        _ if completed => StopReason::Completed,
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
            usage,
            request_id,
            charter_receipt: None,
            provider: Some(runtime.as_str().into()),
        }),
        source: Box::new(source),
    }
}

#[async_trait]
impl ModelClient for LocalAdapter {
    async fn query(&self, request: &TurnRequest) -> AfcResult<TurnResponse> {
        let runtime = self.config.runtime;
        let payload = match runtime {
            LocalRuntime::LmStudio => {
                encode_lmstudio_request(request, self.config.max_output_tokens)
            }
            LocalRuntime::Ollama => encode_ollama_request(request, self.config.max_output_tokens),
        }?;
        let body = serde_json::to_vec(&payload).map_err(|e| {
            AfcError::InvalidProtocol(format!("cannot encode {runtime} request: {e}"))
        })?;
        let attempt = uuid::Uuid::new_v4().to_string();
        self.trace(
            &attempt,
            "request",
            || json!({"endpoint": self.config.endpoint, "body": payload}),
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
                    || json!({"error": err.to_string()}),
                )?;
                return Err(map_transport_error(err));
            }
        };
        let raw: Result<Value, _> = serde_json::from_slice(&response.body);
        // A diagnostic disk failure must not discard usage from a received response.
        let retain_usage = |err| match &raw {
            Ok(raw) => rejected_response(runtime, raw, err),
            Err(_) => err,
        };
        self.trace(&attempt, "response", || {
            let body = match &raw {
                Ok(value) => value.clone(),
                Err(_) => Value::String(String::from_utf8_lossy(&response.body).into_owned()),
            };
            json!({"status": response.status, "body": body})
        })
        .map_err(retain_usage)?;
        if !response.is_success() {
            let status = response.status;
            // Body is available in the opt-in trace; never echo arbitrary server payloads.
            let message = format!("{runtime} returned HTTP {status}");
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
            .map_err(|_| AfcError::InvalidProtocol(format!("{runtime} returned invalid JSON")))
            .and_then(|raw| match runtime {
                LocalRuntime::LmStudio => decode_lmstudio_response(raw, &request.model),
                LocalRuntime::Ollama => decode_ollama_response(raw, &request.model),
            });
        self.trace(&attempt, "validation", || match &result {
            Ok(_) => json!({"accepted": true}),
            Err(err) => json!({
                "accepted": false, "error_code": err.error_code(), "error": err.to_string()
            }),
        })
        .map_err(retain_usage)?;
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
