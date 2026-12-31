//! `afc-adapters`: Model adapters, pure wire translators, and framework-independent
//! gateway handler for Always Factory Coding (AFC).
//!
//! Modules:
//! - [`transport`]: Injectable [`HttpTransport`] trait, configurable [`EndpointPolicy`],
//!   and fail-closed [`ReqwestTransport`].
//! - [`fixture`]: Deterministic, scriptable [`FixtureAdapter`] for offline tests and demos.
//! - [`openai`]: Pure OpenAI Responses wire translation (`encode_responses_request`,
//!   `decode_responses_response`) and fail-closed [`OpenAiResponsesAdapter`].
//! - [`local`]: Shared local provider for LM Studio Responses and Ollama chat.
//! - [`gemini`]: Pure Google Gemini `generateContent` wire translation (`encode_gemini_request`,
//!   `decode_gemini_response`) and fail-closed [`GeminiGenerateContentAdapter`].
//! - [`gateway`]: Provider-neutral HTTP gateway wire types, configurable [`SessionIdPolicy`],
//!   byte-budgeted pre-flight `context_fits`, and fail-closed [`GatewayAdapter`].
//! - [`handler`]: Framework-independent [`TurnHandler`] with [`Authenticator`],
//!   [`CharterResolver`], [`ModelCompleter`], and [`UsageRecorder`] seams.

pub mod exec_gateway;
pub mod fixture;
pub mod gateway;
pub mod gemini;
pub mod handler;
pub mod lease;
pub mod lmstudio;
pub mod local;
pub mod ollama;
pub mod openai;
pub mod retry;
pub mod reviewer;
pub mod transport;
mod wire;

pub use exec_gateway::{
    DEFAULT_EXEC_HTTP_GRACE, EXEC_CONTRACT_VERSION, ExecGateway, ExecGatewayConfig,
    ExecGatewayRequest, ExecGatewayResponse, ExecTeardownResponse,
};
pub use lease::{
    AccountQuery, AccountScope, AccountWindow, AdmittedExecLease, AdmittedRunLease,
    CompleteRunLeaseRequest, DEFAULT_LEASE_TIMEOUT, OpenExecLeaseRequest, OpenRunLeaseRequest,
    RunLeaseClient, RunLeaseClientConfig, RunSettlementState,
};

pub use fixture::{FixtureAdapter, FixtureTurn};
pub use gateway::{
    DEFAULT_GATEWAY_HIGH_EFFORT_MAX_OUTPUT_TOKENS, DEFAULT_GATEWAY_MAX_OUTPUT_TOKENS,
    DEFAULT_GATEWAY_MAX_REQUEST_BYTES, DEFAULT_GATEWAY_TIMEOUT, GatewayAdapter, GatewayConfig,
    GatewayErrorBody, GatewayTurnBilling, GatewayTurnRequest, GatewayTurnResponse, MeteredAmount,
    SessionIdPolicy, TurnBillingCallback, derive_turn_request_id,
    gateway_max_output_tokens_for_effort,
};
pub use gemini::{
    DEFAULT_GEMINI_BASE_ENDPOINT, DEFAULT_GEMINI_MAX_OUTPUT_TOKENS, DEFAULT_GEMINI_TIMEOUT,
    GEMINI_PROVIDER_ID, GeminiConfig, GeminiGenerateContentAdapter, GeminiWireOptions,
    build_gemini_endpoint, decode_gemini_response, decode_gemini_response_with_options,
    encode_gemini_request, validate_gemini_model_name,
};
pub use handler::{
    Authenticator, CallerAuthority, CharterResolver, HandlerTransport, ModelCompleter,
    ModelCompletionInput, ModelCompletionOutput, TurnHandler, TurnHandlerConfig, UsageRecorder,
};
pub use lmstudio::{LMSTUDIO_PROVIDER_ID, decode_lmstudio_response, encode_lmstudio_request};
pub use local::{
    DEFAULT_LMSTUDIO_ENDPOINT, DEFAULT_OLLAMA_ENDPOINT, LocalAdapter, LocalCapabilities,
    LocalConfig, LocalProtocol, LocalRuntime, WireTrace,
};
pub use ollama::{OLLAMA_PROVIDER_ID, decode_ollama_response, encode_ollama_request};
pub use openai::{
    DEFAULT_OPENAI_MAX_OUTPUT_TOKENS, DEFAULT_OPENAI_RESPONSES_ENDPOINT, DEFAULT_OPENAI_TIMEOUT,
    OPENAI_PROVIDER_ID, OpenAiConfig, OpenAiResponsesAdapter, OpenAiWireOptions,
    decode_responses_response, encode_responses_request,
};
pub use retry::{RetryModelClient, RetryPolicy};
pub use transport::{
    BoxFuture, EndpointPolicy, HeaderAlertCallback, HttpRequest, HttpResponse, HttpTransport,
    ReqwestTransport, TransportError, notify_response_alerts, validate_http_header,
};

pub use reviewer::{
    ModelCommandReviewer, ModelReviewerConfig, ReviewerProvider, decode_review_verdict,
};

pub mod anthropic;
pub use anthropic::{
    ANTHROPIC_PROVIDER_ID, AnthropicConfig, AnthropicMessagesAdapter, AnthropicWireOptions,
    DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT, DEFAULT_ANTHROPIC_VERSION, decode_anthropic_response,
    decode_anthropic_response_with_options, encode_anthropic_request,
};
