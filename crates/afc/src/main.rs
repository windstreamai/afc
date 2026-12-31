mod credentials;
mod progress;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afc::{
    AccountQuery, AccountScope, AccountWindow, AdmittedExecLease, AdmittedRunLease, AlwaysApprove,
    ApprovalGate, BoardPost, BoardStore, CharterAuthorityMode, CharterReceiptRef, CharterSpec,
    CodeSpaceRunner, CommandExecutor, CompleteRunLeaseRequest, DEFAULT_TEARDOWN_TIMEOUT,
    EndpointPolicy, EventSink, ExecGateway, ExecGatewayConfig, FileBoardStore, FixtureAdapter,
    FixtureTurn, GatewayAdapter, GatewayConfig, GatewayTurnBilling, GeminiConfig,
    GeminiGenerateContentAdapter, HeaderAlertCallback, JsonRunStore, LocalAdapter, LocalConfig,
    LocalRuntime, ModelClient, ModelCommandReviewer, ModelReviewerConfig, NewBoardPost,
    NoopEventSink, OpenAiConfig, OpenAiResponsesAdapter, OpenExecLeaseRequest, OpenRunLeaseRequest,
    PathClaim, PostKind, PromptApprovalGate, ReasoningEffort, RetryModelClient, RetryPolicy,
    ReviewerProvider, RunControl, RunLeaseClient, RunLeaseClientConfig, RunSettlementState,
    RunState, RunStatus, RunStore, SecretRedactor, SessionIdPolicy, ShellExecutor,
    ShellExecutorConfig, TurnBillingCallback, TurnItem, WireTrace, WrapperExecutor,
    WrapperExecutorConfig, split_shell_words, teardown_executor, validate_gemini_model_name,
};
use clap::{Parser, Subcommand, ValueEnum};
use credentials::{
    CredentialOptions, CredentialProvider, DEFAULT_KEYCHAIN_SERVICE, build_active_secret_redactor,
    resolve_provider_credential,
};
use progress::ProgressSink;

#[derive(Debug, Parser)]
#[command(
    name = "afc",
    version,
    about = "Always Factory Coding (AFC) — headless autonomous AI coding"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

const DEFAULT_FIRST_PARTY_BASE_URL: &str = "https://ai.windstream.ai";
const ORG_CONTEXT_HEADER: &str = "x-windstream-organization";
const ACCOUNT_ALERT_HEADER: &str = "x-ws-account-alert";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderArg {
    /// A bare --provider local is resolved before building a client.
    Local(Option<LocalRuntime>),
    Openai,
    Gemini,
    Anthropic,
    Gateway,
    Windstream,
}

impl std::str::FromStr for ProviderArg {
    type Err = String;
    fn from_str(raw: &str) -> Result<Self, String> {
        parse_provider_name(raw).ok_or_else(|| format!("valid providers are {VALID_PROVIDERS}"))
    }
}

impl TryFrom<ProviderArg> for CredentialProvider {
    type Error = String;
    fn try_from(value: ProviderArg) -> Result<Self, Self::Error> {
        Ok(match value {
            ProviderArg::Local(Some(runtime)) => Self::Local(runtime),
            ProviderArg::Local(None) => return Err("local runtime is required".into()),
            ProviderArg::Anthropic => Self::Anthropic,
            ProviderArg::Openai => Self::Openai,
            ProviderArg::Gemini => Self::Gemini,
            ProviderArg::Gateway => Self::Gateway,
            ProviderArg::Windstream => Self::Windstream,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum EffortArg {
    Low,
    Medium,
    High,
    #[value(name = "xhigh")]
    XHigh,
    None,
}

impl EffortArg {
    fn into_reasoning_effort(self) -> Option<ReasoningEffort> {
        match self {
            Self::Low => Some(ReasoningEffort::Low),
            Self::Medium => Some(ReasoningEffort::Medium),
            Self::High => Some(ReasoningEffort::High),
            Self::XHigh => Some(ReasoningEffort::XHigh),
            Self::None => Option::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AccountProviderArg {
    Windstream,
    Gateway,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AccountWindowArg {
    #[value(name = "24h")]
    H24,
    #[value(name = "7d")]
    D7,
    #[value(name = "30d")]
    D30,
}

impl AccountWindowArg {
    fn into_account_window(self) -> AccountWindow {
        match self {
            Self::H24 => AccountWindow::Hours24,
            Self::D7 => AccountWindow::Days7,
            Self::D30 => AccountWindow::Days30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AccountScopeArg {
    Organization,
    Me,
}

impl AccountScopeArg {
    fn into_account_scope(self) -> AccountScope {
        match self {
            Self::Organization => AccountScope::Organization,
            Self::Me => AccountScope::Me,
        }
    }
}

// Clap stores the run configuration inline; no long-lived enum instances.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
enum Commands {
    /// Run an agentic coding task.
    Run {
        /// Model slug `[provider/]model[-effort]` or `local/<runtime>/<id>`.
        #[arg(short = 'm', long)]
        model: Option<String>,
        /// Reasoning effort override.
        #[arg(long, value_enum, conflicts_with = "no_effort")]
        effort: Option<EffortArg>,
        /// Workspace directory.
        #[arg(short = 'C', long, default_value = ".")]
        cwd: PathBuf,
        /// Auto-approve shell commands.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Print 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Directory to save the run snapshot and event log.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Save redacted local wire traces as `<run_id>.wire.jsonl`.
        #[arg(long, requires = "output_dir")]
        trace_wire: bool,
        /// Enforce read-only workspace execution.
        #[arg(long, conflicts_with_all = ["allow_paths", "exec_endpoint"])]
        read_only: bool,
        /// Restrict edits to matching relative paths or globs.
        #[arg(long = "allow-path", value_name = "GLOB", conflicts_with_all = ["read_only", "exec_endpoint"])]
        allow_paths: Vec<String>,
        /// Execute in a detached Git worktree.
        #[arg(long, conflicts_with_all = ["exec_cmd", "exec_endpoint"])]
        worktree: bool,
        /// Join a shared collaboration board.
        #[arg(long, value_name = "PATH")]
        board: Option<PathBuf>,
        /// Agent handle on `--board`.
        #[arg(long = "as", value_name = "NAME")]
        agent_name: Option<String>,
        /// External sandbox CLI wrapper command.
        #[arg(long, conflicts_with_all = ["exec_endpoint", "sandbox", "sandbox_provider"])]
        exec_cmd: Option<String>,
        /// Execute commands in a managed cloud sandbox.
        #[arg(
            long,
            conflicts_with_all = ["exec_cmd", "exec_endpoint", "worktree", "read_only", "allow_paths"]
        )]
        sandbox: bool,
        /// Managed sandbox backend (implies `--sandbox`).
        #[arg(
            long,
            value_name = "PROVIDER",
            conflicts_with_all = ["exec_cmd", "exec_endpoint", "worktree", "read_only", "allow_paths"]
        )]
        sandbox_provider: Option<String>,
        /// Maximum agent turns (runaway-loop backstop).
        #[arg(long, default_value_t = afc::core::DEFAULT_MAX_STEPS, value_parser = clap::value_parser!(u32).range(1..))]
        max_steps: u32,
        /// Maximum total tokens across turns.
        #[arg(
            long = "max-tokens",
            alias = "max-total-tokens",
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        max_tokens: Option<u64>,
        /// Optional prepaid credit budget ceiling in cents for a governed run lease (>= 1).
        #[arg(
            long = "max-budget-cents",
            value_name = "CENTS",
            value_parser = clap::value_parser!(u32).range(1..),
            hide = true
        )]
        max_budget_cents: Option<u32>,
        /// Charter JSON file path.
        #[arg(long)]
        charter: Option<PathBuf>,

        /// Explicit provider (`openai`, `gemini`, `anthropic`, `windstream`, `gateway`, `local`).
        #[arg(long)]
        provider: Option<ProviderArg>,
        /// Local runtime (`lmstudio` or `ollama`).
        #[arg(long)]
        runtime: Option<LocalRuntime>,
        // --- Hidden plumbing & backwards-compatibility flags ---
        /// Legacy alias for `--effort none`.
        #[arg(long, hide = true)]
        no_effort: bool,
        /// Independent advisory auditor provider (never grants execution authority).
        #[arg(long, requires = "reviewer_model", hide = true)]
        reviewer_provider: Option<ProviderArg>,
        /// Explicit advisory auditor model.
        #[arg(long, requires = "reviewer_provider", hide = true)]
        reviewer_model: Option<String>,
        /// Auditor effort; inherits primary effort when omitted.
        #[arg(long, value_enum, requires_all = ["reviewer_provider", "reviewer_model"], hide = true)]
        reviewer_effort: Option<EffortArg>,
        /// Auditor endpoint override validated by provider policy.
        #[arg(long, requires_all = ["reviewer_provider", "reviewer_model"], hide = true)]
        reviewer_endpoint: Option<String>,
        /// Optional maximum output token limit per model turn.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..), hide = true)]
        max_output_tokens: Option<u32>,
        /// Per-turn HTTP request timeout in seconds (must be >= 1).
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..), hide = true)]
        timeout_secs: u64,
        /// Operator ceiling for model-requested exec timeouts in seconds (>= 1).
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..), hide = true)]
        max_exec_timeout_secs: u64,
        /// Delegate each approved command to a remote `afc.exec.v1` HTTP endpoint (`AFC_EXEC_ENDPOINT` / `AFC_EXEC_TOKEN`).
        #[arg(long, conflicts_with = "exec_cmd", hide = true)]
        exec_endpoint: Option<String>,
        /// Optional idempotent teardown endpoint (`POST`) invoked on exit when using `--exec-endpoint` (`AFC_EXEC_TEARDOWN_ENDPOINT` fallback).
        #[arg(long, requires = "exec_endpoint", hide = true)]
        exec_teardown_endpoint: Option<String>,
        /// Optional remote working directory forwarded in `ExecGatewayRequest::cwd` (`AFC_REMOTE_CWD` fallback).
        #[arg(
            long,
            conflicts_with_all = ["exec_cmd", "worktree", "read_only", "allow_paths"],
            hide = true
        )]
        remote_cwd: Option<String>,
        /// Additional query attempts for retryable transport errors only (1s backoff, capped at 30s).
        #[arg(long, default_value_t = 2, hide = true)]
        retries: u32,
        /// Provider endpoint override.
        #[arg(long)]
        endpoint: Option<String>,
        /// Caller/run session identifier sent in `GatewayTurnRequest` (`AFC_SESSION_ID` fallback).
        #[arg(long, hide = true)]
        session_id: Option<String>,
        /// Explicit run identifier correlated with an externally admitted run lease (`AFC_RUN_ID` fallback).
        #[arg(long, hide = true)]
        run_id: Option<String>,
        /// Optional brief identifier correlated with a governed run/sandbox lease (`AFC_BRIEF_ID` fallback).
        #[arg(long, hide = true)]
        brief_id: Option<String>,
        /// macOS Keychain service name used when env vars are unset (read-only lookup).
        #[arg(long, default_value = DEFAULT_KEYCHAIN_SERVICE, hide = true)]
        keychain_service: String,
        /// Disable macOS Keychain credential fallback (require environment variables only).
        #[arg(long, hide = true)]
        no_keychain: bool,

        /// Task prompt.
        task: String,
    },
    /// View a shared collaboration board.
    Board {
        /// Board `.jsonl` path (`AFC_BOARD` or `.afc/board.jsonl` fallback).
        #[arg(long, value_name = "PATH")]
        board: Option<PathBuf>,
        /// Filter messages relevant to `<NAME>`.
        #[arg(long = "for", value_name = "NAME")]
        for_agent: Option<String>,
        /// Return only messages with `seq > since`.
        #[arg(long)]
        since: Option<u64>,
        /// Maximum messages to show (`>= 1`).
        #[arg(long)]
        limit: Option<usize>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        #[command(subcommand)]
        action: Option<BoardCommands>,
    },
    /// Run an offline fixture smoke test.
    Demo {
        /// Directory to save the run snapshot and event log.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
    },
    /// Inspect a saved run snapshot.
    Inspect {
        /// Path to `<run_id>.json`.
        run_file: PathBuf,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
    },
    /// View account balance.
    Account {
        /// Account provider.
        #[arg(long, value_enum)]
        provider: Option<AccountProviderArg>,
        /// Gateway base URL override.
        #[arg(long)]
        endpoint: Option<String>,
        /// Throughput window.
        #[arg(long, value_enum, default_value_t = AccountWindowArg::H24)]
        window: AccountWindowArg,
        /// Visibility scope.
        #[arg(long, value_enum)]
        scope: Option<AccountScopeArg>,
        /// Number of recent activity items (`1..=50`).
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=50))]
        recent: u32,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// HTTP request timeout in seconds (>= 1).
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..), hide = true)]
        timeout_secs: u64,
        /// macOS Keychain service name used when env vars are unset (read-only lookup).
        #[arg(long, default_value = DEFAULT_KEYCHAIN_SERVICE, hide = true)]
        keychain_service: String,
        /// Disable macOS Keychain credential fallback (require environment variables only).
        #[arg(long, hide = true)]
        no_keychain: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BoardCommands {
    /// Post a message or finding.
    Post {
        /// Board `.jsonl` path (`AFC_BOARD` fallback).
        #[arg(long)]
        board: Option<PathBuf>,
        /// Author agent handle (`AFC_AGENT` fallback).
        #[arg(long = "as")]
        agent_name: Option<String>,
        /// Post kind (`note`, `brief`, `finding`, `verdict`, `blocker`, `finish`).
        #[arg(long, default_value = "note")]
        kind: String,
        /// Explicit `@recipient` mention (repeatable).
        #[arg(long = "mention")]
        mentions: Vec<String>,
        /// Associated relative file path or glob (repeatable).
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print compact confirmation.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// Message body to post.
        message: String,
    },
    /// Read board messages.
    Read {
        /// Board `.jsonl` path (`AFC_BOARD` fallback).
        #[arg(long)]
        board: Option<PathBuf>,
        /// Return only posts with `seq > since`.
        #[arg(long, default_value_t = 0)]
        since: u64,
        /// Filter posts relevant to `<NAME>`.
        #[arg(long = "for", value_name = "NAME")]
        for_agent: Option<String>,
        /// Maximum posts to return.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print compact one-line-per-post output.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
    },
    /// Claim file paths or globs.
    Claim {
        /// Board `.jsonl` path (`AFC_BOARD` fallback).
        #[arg(long)]
        board: Option<PathBuf>,
        /// Owner agent handle (`AFC_AGENT` fallback).
        #[arg(long = "as")]
        agent_name: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print compact confirmation.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// Relative file paths or globs to claim.
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
    },
    /// Release active path claims.
    Release {
        /// Board `.jsonl` path (`AFC_BOARD` fallback).
        #[arg(long)]
        board: Option<PathBuf>,
        /// Owner agent handle (`AFC_AGENT` fallback).
        #[arg(long = "as")]
        agent_name: Option<String>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print compact confirmation.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// Specific path patterns to release (omit to release all for `--as`).
        paths: Vec<String>,
    },
    /// List active path claims.
    Claims {
        /// Board `.jsonl` path (`AFC_BOARD` fallback).
        #[arg(long)]
        board: Option<PathBuf>,
        /// Emit JSON output.
        #[arg(long)]
        json: bool,
        /// Print compact one-line-per-claim output.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
    },
}

fn default_live_charter(model: &str) -> CharterSpec {
    let mut traits = BTreeMap::new();
    traits.insert(
        "verification".to_string(),
        "Verify concrete command output before calling finish.".to_string(),
    );
    CharterSpec {
        id: "afc-default-oss-charter".to_string(),
        revision: "0.1.0".to_string(),
        identity:
            "You are a disciplined software engineering assistant operating inside the AFC bounded code space."
                .to_string(),
        principles: vec![
            "Keep changes minimal, explicit, and verifiable.".to_string(),
            "Never fabricate command output or verification results.".to_string(),
            "Never expose secrets in command output, summaries, or persisted artifacts.".to_string(),
        ],
        traits,
        coding_guidance: vec![
            "Run commands only within the assigned workspace and respect operator approval."
                .to_string(),
        ],
        allowed_models: vec![model.to_string()],
        metadata: BTreeMap::new(),
    }
}

fn load_charter(path: Option<&Path>, model: &str) -> Result<CharterSpec, String> {
    let Some(path) = path else {
        return Ok(default_live_charter(model));
    };
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read charter file {}: {err}", path.display()))?;
    let spec: CharterSpec = serde_json::from_str(&text)
        .map_err(|err| format!("failed to parse charter JSON {}: {err}", path.display()))?;
    spec.validate()
        .map_err(|err| format!("invalid charter {}: {err}", path.display()))?;
    Ok(spec)
}

#[allow(clippy::too_many_arguments)]
fn build_provider_client(
    provider: ProviderArg,
    model: &str,
    api_key: &str,
    timeout: Duration,
    endpoint: Option<String>,
    gateway_session_id: Option<&str>,
    gateway_authority_mode: CharterAuthorityMode,
    max_output_tokens: Option<u32>,
    retries: u32,
    redactor: &SecretRedactor,
    quiet_or_json: bool,
    wire_trace: Option<Arc<WireTrace>>,
) -> Result<Arc<dyn ModelClient>, String> {
    build_provider_client_with_gateway_opts(
        provider,
        model,
        api_key,
        timeout,
        endpoint,
        None,
        gateway_session_id,
        gateway_authority_mode,
        false,
        None,
        None,
        None,
        max_output_tokens,
        retries,
        redactor,
        quiet_or_json,
        wire_trace,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_provider_client_with_gateway_opts(
    provider: ProviderArg,
    model: &str,
    api_key: &str,
    timeout: Duration,
    endpoint: Option<String>,
    explicit_policy: Option<EndpointPolicy>,
    gateway_session_id: Option<&str>,
    gateway_authority_mode: CharterAuthorityMode,
    finish_only_as_tools_list: bool,
    org_header: Option<&str>,
    alert_observer: Option<HeaderAlertCallback>,
    billing_observer: Option<TurnBillingCallback>,
    max_output_tokens: Option<u32>,
    retries: u32,
    redactor: &SecretRedactor,
    quiet_or_json: bool,
    wire_trace: Option<Arc<WireTrace>>,
) -> Result<Arc<dyn ModelClient>, String> {
    let base: Arc<dyn ModelClient> = match provider {
        ProviderArg::Local(runtime) => {
            let runtime = runtime.ok_or("local runtime is required")?;
            let mut config = LocalConfig::new(runtime);
            config.timeout = timeout;
            config.api_token = (!api_key.is_empty()).then(|| api_key.to_string());
            if let Some(endpoint) = endpoint {
                config.endpoint = endpoint;
            }
            if let Some(tokens) = max_output_tokens {
                config.max_output_tokens = tokens;
            }
            let mut adapter = LocalAdapter::new(config)
                .map_err(|e| format!("invalid local adapter configuration: {e}"))?;
            if let Some(trace) = wire_trace {
                adapter = adapter.with_trace(trace);
            }
            Arc::new(adapter)
        }
        ProviderArg::Anthropic => {
            let mut cfg = afc::AnthropicConfig::new(api_key).with_timeout(timeout);
            if let Some(ep) = endpoint {
                cfg = cfg.with_endpoint(ep);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            Arc::new(
                afc::AnthropicMessagesAdapter::new(cfg)
                    .map_err(|err| format!("invalid Anthropic adapter configuration: {err}"))?,
            )
        }
        ProviderArg::Openai => {
            let mut cfg = OpenAiConfig::new(api_key).with_timeout(timeout);
            if let Some(ep) = endpoint {
                cfg = cfg.with_endpoint(ep);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            Arc::new(
                OpenAiResponsesAdapter::new(cfg)
                    .map_err(|err| format!("invalid OpenAI adapter configuration: {err}"))?,
            )
        }
        ProviderArg::Gemini => {
            validate_gemini_model_name(model)
                .map_err(|err| format!("invalid Gemini model name: {err}"))?;
            let mut cfg = GeminiConfig::new(api_key).with_timeout(timeout);
            if let Some(ep) = endpoint {
                cfg = cfg.with_endpoint(ep);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            let adapter = GeminiGenerateContentAdapter::new(cfg)
                .map_err(|err| format!("invalid Gemini adapter configuration: {err}"))?;
            adapter
                .endpoint_for_model(model)
                .map_err(|err| format!("invalid Gemini endpoint configuration: {err}"))?;
            Arc::new(adapter)
        }
        ProviderArg::Gateway | ProviderArg::Windstream => {
            let ep = endpoint.ok_or_else(|| {
                "--provider gateway requires --endpoint <URL> (or AFC_ENDPOINT)".to_string()
            })?;
            let policy = match explicit_policy {
                Some(p) => p,
                None => EndpointPolicy::explicit_https_or_localhost([ep.as_str()])
                    .map_err(|err| format!("invalid gateway endpoint configuration: {err}"))?,
            };
            let sid = gateway_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("afc-run-{}", uuid::Uuid::new_v4()));
            let mut cfg = GatewayConfig::new(ep, policy, api_key, sid)
                .with_session_id_policy(SessionIdPolicy::non_empty_ascii(200))
                .with_authority_mode(gateway_authority_mode)
                .with_finish_only_as_tools_list(finish_only_as_tools_list)
                .with_timeout(timeout)
                .with_redactor(redactor.clone());
            if let Some(org) = org_header {
                cfg = cfg
                    .with_header(ORG_CONTEXT_HEADER, org)
                    .map_err(|err| format!("invalid WINDSTREAM_ORG header: {err}"))?;
            }
            if let Some(observer) = alert_observer {
                cfg = cfg.with_header_alert_observer(ACCOUNT_ALERT_HEADER, observer);
            }
            if let Some(billing_cb) = billing_observer {
                cfg = cfg.with_billing_observer(billing_cb);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            Arc::new(
                GatewayAdapter::new(cfg)
                    .map_err(|err| format!("invalid gateway adapter configuration: {err}"))?,
            )
        }
    };
    if retries > 0 {
        let mut client = RetryModelClient::new(base, RetryPolicy::new(retries));
        if !quiet_or_json {
            client = client.with_observer(redactor.clone(), |line| eprintln!("{line}"));
        }
        Ok(Arc::new(client))
    } else {
        Ok(base)
    }
}

enum GatewayTargetMode {
    DirectTurns { turns_endpoint: String },
    RunLease { base_url: String },
}

fn resolve_gateway_target_mode(
    provider: ProviderArg,
    endpoint_override: Option<String>,
    afc_gateway_url: Option<String>,
    windstream_base_url: Option<String>,
    sandbox_requested: bool,
) -> Result<Option<GatewayTargetMode>, String> {
    match provider {
        ProviderArg::Windstream => {
            let base_url = endpoint_override
                .or(windstream_base_url)
                .unwrap_or_else(|| DEFAULT_FIRST_PARTY_BASE_URL.to_string());
            Ok(Some(GatewayTargetMode::RunLease { base_url }))
        }
        ProviderArg::Gateway => {
            if sandbox_requested {
                let base_url = endpoint_override.or(afc_gateway_url).ok_or_else(|| {
                    "--sandbox with --provider gateway requires AFC_GATEWAY_URL (or --endpoint <BASE_URL>)"
                        .to_string()
                })?;
                return Ok(Some(GatewayTargetMode::RunLease { base_url }));
            }
            if let Some(ep) = endpoint_override {
                let trimmed = ep.trim().trim_end_matches('/');
                if trimmed.ends_with("/turns") {
                    Ok(Some(GatewayTargetMode::DirectTurns { turns_endpoint: ep }))
                } else {
                    Ok(Some(GatewayTargetMode::RunLease { base_url: ep }))
                }
            } else if let Some(base_url) = afc_gateway_url {
                Ok(Some(GatewayTargetMode::RunLease { base_url }))
            } else {
                Err(
                    "--provider gateway requires AFC_GATEWAY_URL or --endpoint <URL> (or AFC_ENDPOINT)"
                        .to_string(),
                )
            }
        }
        ProviderArg::Openai
        | ProviderArg::Gemini
        | ProviderArg::Anthropic
        | ProviderArg::Local(_) => {
            if sandbox_requested {
                return Err(
                    "--sandbox requires --provider windstream (or --provider gateway with AFC_GATEWAY_URL)"
                        .to_string(),
                );
            }
            Ok(None)
        }
    }
}

fn make_stderr_alert_observer(shared_redactor: Arc<Mutex<SecretRedactor>>) -> HeaderAlertCallback {
    let seen: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    Arc::new(move |msg: &str| {
        let scrubbed = shared_redactor.lock().unwrap().redact(msg);
        let trimmed = scrubbed.trim();
        if !trimmed.is_empty() && seen.lock().unwrap().insert(trimmed.to_string()) {
            eprintln!("notice: {trimmed}");
        }
    })
}

struct ManagedSandboxOpts {
    enabled: bool,
    provider: Option<String>,
}

struct RunGuardAndBoardOpts {
    read_only: bool,
    allow_paths: Vec<String>,
    worktree: bool,
    board_path: Option<PathBuf>,
    agent_name: Option<String>,
}

struct LeasePlumbingOpts {
    max_budget_cents: Option<u32>,
    run_id: Option<String>,
    brief_id: Option<String>,
    remote_cwd: Option<String>,
}

fn validate_explicit_run_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(
            "--run-id (or AFC_RUN_ID) must be 1..=128 ASCII alphanumeric, '_', or '-' characters"
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

fn format_run_lease_admission_notice(
    lease: &AdmittedRunLease,
    model: &str,
    has_explicit_budget: bool,
) -> String {
    let mut parts = vec![lease.run_id.clone(), model.trim().to_string()];
    if has_explicit_budget && let Some(res) = &lease.reserved {
        parts.push(format!("budget {}", res.usd.trim()));
    }
    format!("[run] {}", parts.join(" · "))
}

fn format_exec_lease_admission_notice(lease: &AdmittedExecLease) -> String {
    let backend = match (&lease.provider, &lease.tier) {
        (Some(p), Some(t)) => Some(format!("{p}/{t}")),
        (Some(p), None) => Some(p.clone()),
        (None, Some(t)) => Some(t.clone()),
        (None, None) => None,
    };
    match backend {
        Some(b) => format!("[sandbox] {} · {b}", lease.lease_id),
        None => format!("[sandbox] {}", lease.lease_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live(
    provider: ProviderArg,
    model: String,
    effort: Option<ReasoningEffort>,
    cwd: PathBuf,
    max_steps: u32,
    max_output_tokens: Option<u32>,
    timeout_secs: u64,
    max_exec_timeout_secs: u64,
    max_tokens: Option<u64>,
    guards_and_board: RunGuardAndBoardOpts,
    sandbox_opts: ManagedSandboxOpts,
    lease_plumbing: LeasePlumbingOpts,
    exec_cmd: Option<String>,
    exec_endpoint: Option<String>,
    exec_teardown_endpoint: Option<String>,
    retries: u32,
    endpoint: Option<String>,
    session_id: Option<String>,
    reviewer_provider: Option<ProviderArg>,
    reviewer_model: Option<String>,
    reviewer_effort: Option<EffortArg>,
    reviewer_endpoint: Option<String>,
    charter_path: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    trace_wire: bool,
    keychain_service: String,
    no_keychain: bool,
    yes: bool,
    json_output: bool,
    quiet: bool,
    task: String,
) -> Result<RunStatus, String> {
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("--model must be a non-empty model identifier".to_string());
    }
    if task.trim().is_empty() {
        return Err("task prompt must be non-empty".to_string());
    }
    if trace_wire && !matches!(provider, ProviderArg::Local(_)) {
        return Err("--trace-wire currently requires a local provider".into());
    }
    if let ProviderArg::Local(Some(runtime)) = provider {
        runtime
            .validate_effort(effort)
            .map_err(|err| err.to_string())?;
    }
    if !cwd.is_dir() {
        return Err(format!(
            "workspace directory '{}' does not exist or is not a directory",
            cwd.display()
        ));
    }

    let sandbox_provider = sandbox_opts
        .provider
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let sandbox_requested = sandbox_opts.enabled || sandbox_provider.is_some();

    let afc_gateway_url = std::env::var("AFC_GATEWAY_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let windstream_base_url = std::env::var("WINDSTREAM_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let windstream_org = std::env::var("WINDSTREAM_ORG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let gateway_target = resolve_gateway_target_mode(
        provider,
        endpoint.clone(),
        afc_gateway_url,
        windstream_base_url,
        sandbox_requested,
    )?;

    let resolved_board = match (guards_and_board.board_path, guards_and_board.agent_name) {
        (Some(path), Some(name)) => {
            let clean_name = afc::validate_agent_name(&name).map_err(|e| e.to_string())?;
            Some((path, clean_name))
        }
        (Some(_), None) => {
            return Err("--board requires --as <NAME> (or AFC_AGENT)".to_string());
        }
        (None, Some(_)) => {
            return Err("--as <NAME> requires --board <PATH> (or AFC_BOARD)".to_string());
        }
        (None, None) => None,
    };

    let cred_options = CredentialOptions {
        keychain_service,
        use_keychain: !no_keychain,
    };
    let credential_provider = CredentialProvider::try_from(provider)?;
    let resolved_cred = resolve_provider_credential(credential_provider, &cred_options)?;
    let api_key = resolved_cred.secret;
    let mut redactor = build_active_secret_redactor(&api_key);
    if let Ok(varlock_env) = std::env::var("__VARLOCK_ENV") {
        redactor.register_varlock_env(&varlock_env);
    }
    let exec_token = std::env::var("AFC_EXEC_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if let Some(token) = &exec_token {
        redactor.register_secret(token.clone());
    }
    let explicit_run_id = match lease_plumbing.run_id.as_deref() {
        Some(raw) => Some(validate_explicit_run_id(raw)?),
        None => None,
    };
    let clean_brief_id = lease_plumbing
        .brief_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let clean_remote_cwd = lease_plumbing
        .remote_cwd
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if exec_teardown_endpoint.is_some() && exec_endpoint.is_none() {
        return Err(
            "--exec-teardown-endpoint (or AFC_EXEC_TEARDOWN_ENDPOINT) requires --exec-endpoint (or AFC_EXEC_ENDPOINT)"
                .to_string(),
        );
    }
    if exec_endpoint.is_some()
        && (exec_cmd.is_some()
            || sandbox_requested
            || guards_and_board.worktree
            || guards_and_board.read_only
            || !guards_and_board.allow_paths.is_empty())
    {
        return Err(
            "--exec-endpoint (or AFC_EXEC_ENDPOINT) conflicts with --exec-cmd, --sandbox, --worktree, --read-only, and --allow-path"
                .to_string(),
        );
    }
    if clean_remote_cwd.is_some() && exec_endpoint.is_none() && !sandbox_requested {
        return Err(
            "--remote-cwd (or AFC_REMOTE_CWD) requires --exec-endpoint or --sandbox".to_string(),
        );
    }

    let local_run_id = matches!(provider, ProviderArg::Local(_)).then(|| {
        explicit_run_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    });
    let wire_trace = if trace_wire {
        let run_id = local_run_id
            .as_deref()
            .expect("local trace provider checked");
        let dir = output_dir
            .as_ref()
            .ok_or("--trace-wire requires --output-dir")?;
        Some(Arc::new(
            WireTrace::create(
                &dir.join(format!("{run_id}.wire.jsonl")),
                run_id,
                redactor.clone(),
            )
            .map_err(|e| format!("cannot create wire trace: {e}"))?,
        ))
    } else {
        None
    };

    let is_run_lease_mode = matches!(gateway_target, Some(GatewayTargetMode::RunLease { .. }));
    if lease_plumbing.max_budget_cents.is_some() && gateway_target.is_none() {
        return Err(
            "--max-budget-cents (or AFC_MAX_BUDGET_CENTS) requires --provider windstream or --provider gateway"
                .to_string(),
        );
    }
    let (authority_mode, loaded_charter) =
        if is_run_lease_mode || (provider == ProviderArg::Gateway && charter_path.is_none()) {
            let preflight_charter = match charter_path.as_deref() {
                Some(path) => {
                    let charter = load_charter(Some(path), &model)?;
                    if !charter.permits_model(&model) {
                        return Err(format!(
                            "model '{model}' is not permitted by charter '{}' revision '{}'",
                            charter.id, charter.revision
                        ));
                    }
                    Some(charter)
                }
                None => None,
            };
            (CharterAuthorityMode::ServerResolved, preflight_charter)
        } else {
            let charter = load_charter(charter_path.as_deref(), &model)?;
            if !charter.permits_model(&model) {
                return Err(format!(
                    "model '{model}' is not permitted by charter '{}' revision '{}'",
                    charter.id, charter.revision
                ));
            }
            (CharterAuthorityMode::ClientBundled, Some(charter))
        };

    let pending_reviewer = if let (Some(rev_provider), Some(rev_model)) =
        (reviewer_provider, reviewer_model)
    {
        let rev_provider_enum = match rev_provider {
            ProviderArg::Anthropic => ReviewerProvider::Anthropic,
            ProviderArg::Openai => ReviewerProvider::Openai,
            ProviderArg::Gemini => ReviewerProvider::Gemini,
            ProviderArg::Gateway | ProviderArg::Windstream | ProviderArg::Local(_) => {
                return Err(
                    "--reviewer-provider supports only direct providers (openai, gemini, or anthropic)"
                        .to_string(),
                );
            }
        };
        let credential = resolve_provider_credential(
            CredentialProvider::try_from(rev_provider)?,
            &cred_options,
        )?;
        redactor.register_secret(credential.secret.clone());
        let mut config = ModelReviewerConfig::new(rev_provider_enum, rev_model, credential.secret);
        config.effort = match reviewer_effort {
            Some(eff) => eff.into_reasoning_effort(),
            None => effort,
        };
        config.timeout = Duration::from_secs(timeout_secs);
        config.retries = RetryPolicy::new(retries);
        if let Some(endpoint) = reviewer_endpoint {
            config.endpoint = endpoint;
        }
        Some(config)
    } else {
        None
    };

    let shared_alert_redactor = Arc::new(Mutex::new(redactor.clone()));
    let alert_observer = make_stderr_alert_observer(Arc::clone(&shared_alert_redactor));
    let latest_turn_billing: Arc<Mutex<Option<GatewayTurnBilling>>> = Arc::new(Mutex::new(None));
    let turn_billing_writer = Arc::clone(&latest_turn_billing);
    let billing_observer: TurnBillingCallback = Arc::new(move |billing: &GatewayTurnBilling| {
        if let Ok(mut guard) = turn_billing_writer.lock() {
            *guard = Some(billing.clone());
        }
    });

    let timeout = Duration::from_secs(timeout_secs);
    let max_exec_timeout = Duration::from_secs(max_exec_timeout_secs);

    let mut active_lease: Option<(Arc<RunLeaseClient>, AdmittedRunLease)> = None;
    let mut leased_exec_gateway: Option<Arc<dyn CommandExecutor>> = None;

    let model_client = match gateway_target {
        Some(GatewayTargetMode::RunLease { base_url }) => {
            let mut lease_cfg = RunLeaseClientConfig::from_base_url(&base_url, api_key.clone())
                .map_err(|err| {
                    format!(
                        "invalid gateway base URL configuration: {}",
                        redactor.redact(&err.to_string())
                    )
                })?
                .with_timeout(timeout)
                .with_redactor(redactor.clone())
                .with_header_alert_observer(ACCOUNT_ALERT_HEADER, Arc::clone(&alert_observer));
            if let Some(org) = windstream_org.as_deref() {
                lease_cfg = lease_cfg
                    .with_header(ORG_CONTEXT_HEADER, org)
                    .map_err(|err| {
                        format!(
                            "invalid WINDSTREAM_ORG header: {}",
                            redactor.redact(&err.to_string())
                        )
                    })?;
            }
            let lease_client = Arc::new(RunLeaseClient::new(lease_cfg).map_err(|err| {
                format!(
                    "failed to initialize run lease client: {}",
                    redactor.redact(&err.to_string())
                )
            })?);

            let effective_session_id = session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("afc-run-{}", uuid::Uuid::new_v4()));
            let workload_id = std::env::var("AFC_WORKLOAD_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| effective_session_id.clone());
            let idempotency_key = std::env::var("AFC_IDEMPOTENCY_KEY")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("afc-lease-{}", uuid::Uuid::new_v4()));
            let lease_max_output_tokens = max_output_tokens
                .unwrap_or_else(|| afc::adapters::gateway_max_output_tokens_for_effort(effort));

            let admitted = lease_client
                .open_run(&OpenRunLeaseRequest {
                    idempotency_key: idempotency_key.clone(),
                    session_id: effective_session_id,
                    workload_id: workload_id.clone(),
                    model: model.clone(),
                    max_steps,
                    max_output_tokens: lease_max_output_tokens,
                    max_budget_cents: lease_plumbing.max_budget_cents,
                    brief_id: clean_brief_id.clone(),
                    harness: Some("afc".to_string()),
                })
                .await
                .map_err(|err| {
                    format!(
                        "failed to open run lease: {}",
                        redactor.redact(&err.to_string())
                    )
                })?;

            redactor.register_secret(admitted.run_token.clone());
            shared_alert_redactor
                .lock()
                .unwrap()
                .register_secret(admitted.run_token.clone());
            if !json_output && !quiet {
                eprintln!(
                    "{}",
                    redactor.redact(&format_run_lease_admission_notice(
                        &admitted,
                        &model,
                        lease_plumbing.max_budget_cents.is_some(),
                    ))
                );
            }

            async fn abort_setup_lease(
                client: &RunLeaseClient,
                lease: &AdmittedRunLease,
                reason: &str,
            ) {
                let req = CompleteRunLeaseRequest {
                    state: RunSettlementState::Aborted,
                    close_reason: reason.to_string(),
                };
                let _ = client.complete_run(&lease.complete_endpoint, &req).await;
            }

            if sandbox_requested {
                let exec_idem_key = format!("{idempotency_key}-exec");
                let exec_lease = match lease_client
                    .open_exec_lease(
                        &exec_idem_key,
                        &OpenExecLeaseRequest {
                            surface: "sandbox".to_string(),
                            session_id: None,
                            ai_gateway_run_id: admitted.run_id.clone(),
                            workload_id,
                            provider: sandbox_provider,
                            max_budget_cents: None,
                            brief_id: clean_brief_id,
                            harness: Some("afc".to_string()),
                        },
                    )
                    .await
                {
                    Ok(lease) => lease,
                    Err(err) => {
                        abort_setup_lease(&lease_client, &admitted, "exec_lease_failed").await;
                        return Err(format!(
                            "failed to open managed sandbox lease: {}",
                            redactor.redact(&err.to_string())
                        ));
                    }
                };

                redactor.register_secret(exec_lease.exec_token.clone());
                shared_alert_redactor
                    .lock()
                    .unwrap()
                    .register_secret(exec_lease.exec_token.clone());
                if !json_output && !quiet {
                    eprintln!(
                        "{}",
                        redactor.redact(&format_exec_lease_admission_notice(&exec_lease))
                    );
                }

                let mut exec_cfg = ExecGatewayConfig::new(
                    exec_lease.afc_exec_endpoint,
                    lease_client.endpoint_policy().clone(),
                    clean_remote_cwd.as_deref().unwrap_or("."),
                )
                .with_bearer_token(exec_lease.exec_token)
                .with_teardown_post(exec_lease.afc_teardown_endpoint)
                .with_max_timeout(max_exec_timeout)
                .with_redactor(redactor.clone())
                .with_header_alert_observer(ACCOUNT_ALERT_HEADER, Arc::clone(&alert_observer));
                if let Some(org) = windstream_org.as_deref() {
                    exec_cfg = match exec_cfg.with_header(ORG_CONTEXT_HEADER, org) {
                        Ok(c) => c,
                        Err(err) => {
                            abort_setup_lease(&lease_client, &admitted, "setup_failed").await;
                            return Err(format!(
                                "invalid WINDSTREAM_ORG header: {}",
                                redactor.redact(&err.to_string())
                            ));
                        }
                    };
                }
                let exec_gw = match ExecGateway::new(exec_cfg) {
                    Ok(gw) => gw,
                    Err(err) => {
                        abort_setup_lease(&lease_client, &admitted, "setup_failed").await;
                        return Err(format!(
                            "invalid managed sandbox configuration: {}",
                            redactor.redact(&err.to_string())
                        ));
                    }
                };
                leased_exec_gateway = Some(Arc::new(exec_gw));
            }

            let turns_client = match build_provider_client_with_gateway_opts(
                provider,
                &model,
                &admitted.run_token,
                timeout,
                Some(admitted.turns_endpoint.clone()),
                Some(lease_client.endpoint_policy().clone()),
                Some(&admitted.session_id),
                CharterAuthorityMode::ServerResolved,
                true,
                windstream_org.as_deref(),
                Some(Arc::clone(&alert_observer)),
                Some(Arc::clone(&billing_observer)),
                max_output_tokens,
                retries,
                &redactor,
                json_output || quiet,
                None,
            ) {
                Ok(client) => client,
                Err(err) => {
                    if let Some(exec) = &leased_exec_gateway {
                        let _ = teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await;
                    }
                    abort_setup_lease(&lease_client, &admitted, "setup_failed").await;
                    return Err(redactor.redact(&err));
                }
            };

            active_lease = Some((lease_client, admitted));
            turns_client
        }
        Some(GatewayTargetMode::DirectTurns { turns_endpoint }) => {
            build_provider_client_with_gateway_opts(
                provider,
                &model,
                &api_key,
                timeout,
                Some(turns_endpoint),
                None,
                session_id.as_deref(),
                authority_mode,
                true,
                windstream_org.as_deref(),
                Some(Arc::clone(&alert_observer)),
                Some(Arc::clone(&billing_observer)),
                max_output_tokens,
                retries,
                &redactor,
                json_output || quiet,
                None,
            )?
        }
        None => build_provider_client(
            provider,
            &model,
            &api_key,
            timeout,
            endpoint,
            session_id.as_deref(),
            authority_mode,
            max_output_tokens,
            retries,
            &redactor,
            json_output || quiet,
            wire_trace,
        )?,
    };

    let reviewer = if let Some(config) = pending_reviewer {
        let reviewer_charter = loaded_charter
            .clone()
            .unwrap_or_else(|| default_live_charter(&model));
        let reviewer = match ModelCommandReviewer::new(
            config,
            reviewer_charter,
            cwd.to_string_lossy(),
            redactor.clone(),
        ) {
            Ok(rev) => rev,
            Err(e) => {
                if let Some(exec) = &leased_exec_gateway {
                    let _ = teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await;
                }
                if let Some((ref client, ref lease)) = active_lease {
                    let _ = client
                        .complete_run(
                            &lease.complete_endpoint,
                            &CompleteRunLeaseRequest {
                                state: RunSettlementState::Aborted,
                                close_reason: "setup_failed".to_string(),
                            },
                        )
                        .await;
                }
                return Err(format!(
                    "invalid reviewer configuration: {}",
                    scrub_terminal_line(&redactor.redact(&e.to_string()))
                ));
            }
        };
        let reviewer = if json_output || quiet {
            reviewer
        } else {
            reviewer.with_observer(|line| eprintln!("{line}"))
        };
        Some(Arc::new(reviewer))
    } else {
        None
    };

    let approval: Arc<dyn ApprovalGate> = if yes {
        Arc::new(AlwaysApprove)
    } else {
        Arc::new(PromptApprovalGate::stdio().with_redactor(redactor.clone()))
    };

    let event_sink: Arc<dyn EventSink> = if json_output || quiet {
        Arc::new(NoopEventSink)
    } else {
        Arc::new(
            ProgressSink::stderr(&model, effort, redactor.clone())
                .with_turn_billing(latest_turn_billing)
                .with_turn_billing_remaining(lease_plumbing.max_budget_cents.is_some()),
        )
    };

    let persisted_store = if let Some(dir) = &output_dir {
        if let Err(err) = std::fs::create_dir_all(dir) {
            if let Some(exec) = &leased_exec_gateway {
                let _ = teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await;
            }
            if let Some((ref client, ref lease)) = active_lease {
                let _ = client
                    .complete_run(
                        &lease.complete_endpoint,
                        &CompleteRunLeaseRequest {
                            state: RunSettlementState::Aborted,
                            close_reason: "setup_failed".to_string(),
                        },
                    )
                    .await;
            }
            return Err(format!(
                "failed to create output dir {}: {err}",
                dir.display()
            ));
        }
        Some(Arc::new(JsonRunStore::with_redactor(dir, redactor.clone())))
    } else {
        None
    };

    let custom_executor: Option<Arc<dyn CommandExecutor>> =
        if let Some(leased_exec) = leased_exec_gateway {
            Some(leased_exec)
        } else if let Some(cmd_str) = exec_cmd {
            let argv = match split_shell_words(&cmd_str) {
                Ok(v) => v,
                Err(err) => {
                    if let Some((ref client, ref lease)) = active_lease {
                        let _ = client
                            .complete_run(
                                &lease.complete_endpoint,
                                &CompleteRunLeaseRequest {
                                    state: RunSettlementState::Aborted,
                                    close_reason: "setup_failed".to_string(),
                                },
                            )
                            .await;
                    }
                    return Err(format!(
                        "invalid --exec-cmd: {}",
                        redactor.redact(&err.to_string())
                    ));
                }
            };
            let wrapper = match WrapperExecutor::new(
                WrapperExecutorConfig::new(argv, &cwd)
                    .with_max_timeout(max_exec_timeout)
                    .with_redactor(redactor.clone()),
            ) {
                Ok(w) => w,
                Err(err) => {
                    if let Some((ref client, ref lease)) = active_lease {
                        let _ = client
                            .complete_run(
                                &lease.complete_endpoint,
                                &CompleteRunLeaseRequest {
                                    state: RunSettlementState::Aborted,
                                    close_reason: "setup_failed".to_string(),
                                },
                            )
                            .await;
                    }
                    return Err(format!(
                        "invalid --exec-cmd: {}",
                        redactor.redact(&err.to_string())
                    ));
                }
            };
            Some(Arc::new(wrapper))
        } else if let Some(ep) = exec_endpoint {
            let mut urls: Vec<&str> = vec![ep.as_str()];
            if let Some(teardown_ep) = &exec_teardown_endpoint {
                urls.push(teardown_ep.as_str());
            }
            let policy = match EndpointPolicy::explicit_https_or_localhost(urls) {
                Ok(p) => p,
                Err(err) => {
                    if let Some((ref client, ref lease)) = active_lease {
                        let _ = client
                            .complete_run(
                                &lease.complete_endpoint,
                                &CompleteRunLeaseRequest {
                                    state: RunSettlementState::Aborted,
                                    close_reason: "setup_failed".to_string(),
                                },
                            )
                            .await;
                    }
                    return Err(format!(
                        "invalid --exec-endpoint configuration: {}",
                        redactor.redact(&err.to_string())
                    ));
                }
            };
            let remote_exec_cwd =
                clean_remote_cwd.unwrap_or_else(|| cwd.to_string_lossy().into_owned());
            let mut cfg = ExecGatewayConfig::new(ep, policy, remote_exec_cwd)
                .with_max_timeout(max_exec_timeout)
                .with_redactor(redactor.clone())
                .with_header_alert_observer(ACCOUNT_ALERT_HEADER, Arc::clone(&alert_observer));
            if let Some(org) = windstream_org.as_deref() {
                cfg = match cfg.with_header(ORG_CONTEXT_HEADER, org) {
                    Ok(c) => c,
                    Err(err) => {
                        if let Some((ref client, ref lease)) = active_lease {
                            let _ = client
                                .complete_run(
                                    &lease.complete_endpoint,
                                    &CompleteRunLeaseRequest {
                                        state: RunSettlementState::Aborted,
                                        close_reason: "setup_failed".to_string(),
                                    },
                                )
                                .await;
                        }
                        return Err(format!(
                            "invalid WINDSTREAM_ORG header: {}",
                            redactor.redact(&err.to_string())
                        ));
                    }
                };
            }
            if let Some(token) = exec_token {
                cfg = cfg.with_bearer_token(token);
            }
            if let Some(teardown_ep) = exec_teardown_endpoint {
                cfg = cfg.with_teardown_post(teardown_ep);
            }
            let gateway = match ExecGateway::new(cfg) {
                Ok(gw) => gw,
                Err(err) => {
                    if let Some((ref client, ref lease)) = active_lease {
                        let _ = client
                            .complete_run(
                                &lease.complete_endpoint,
                                &CompleteRunLeaseRequest {
                                    state: RunSettlementState::Aborted,
                                    close_reason: "setup_failed".to_string(),
                                },
                            )
                            .await;
                    }
                    return Err(format!(
                        "invalid --exec-endpoint configuration: {}",
                        redactor.redact(&err.to_string())
                    ));
                }
            };
            Some(Arc::new(gateway))
        } else if !guards_and_board.worktree {
            Some(Arc::new(ShellExecutor::new(
                ShellExecutorConfig::new(&cwd)
                    .with_max_timeout(max_exec_timeout)
                    .with_redactor(redactor.clone()),
            )))
        } else {
            None
        };

    let signal_teardown_exec = custom_executor.clone();
    let control = RunControl::new();
    let mut runner = CodeSpaceRunner::new(&cwd, &model, model_client, approval)
        .with_max_exec_timeout(max_exec_timeout)
        .with_authority_mode(authority_mode)
        .with_redactor(redactor.clone())
        .with_event_sink(event_sink)
        .with_max_steps(max_steps)
        .with_read_only(guards_and_board.read_only)
        .with_allowed_paths(guards_and_board.allow_paths)
        .with_worktree(guards_and_board.worktree)
        .with_control(control.clone());
    if let Some((_, ref admitted)) = active_lease {
        runner = runner.with_run_id(admitted.run_id.clone());
    } else if let Some(run_id) = explicit_run_id.or(local_run_id) {
        runner = runner.with_run_id(run_id);
    }
    if let Some(charter) = loaded_charter {
        runner = runner.with_charter(charter, authority_mode);
    }

    if let Some(exec) = custom_executor {
        runner = runner.with_executor(exec);
    }
    if let Some((board_path, agent_name)) = resolved_board {
        let abs_board_path = if board_path.is_absolute() {
            board_path
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(board_path)
        };
        let store = FileBoardStore::with_redactor(&abs_board_path, redactor.clone());
        let ignored = store.workspace_relative_files(&cwd);
        runner = runner
            .with_ignored_guard_paths(ignored)
            .with_extra_protocol_note(format!(
                "Board CLI helper (via `exec` if needed): `afc board post|read|claim|release --board '{}' --as '{agent_name}'`.",
                abs_board_path.display()
            ))
            .with_board(Arc::new(store), agent_name);
    }
    if let Some(reviewer) = reviewer {
        runner = runner.with_reviewer(reviewer);
    }
    if let Some(tokens) = max_output_tokens {
        runner = runner.with_max_output_tokens(tokens);
    }
    if let Some(eff) = effort {
        runner = runner.with_reasoning_effort(eff);
    }
    if let Some(max_total) = max_tokens {
        runner = runner.with_max_total_tokens(max_total);
    }
    if let Some(store) = &persisted_store {
        runner = runner.with_store(store.clone());
    }

    let run = runner.run(task);
    tokio::pin!(run);
    let run_result = tokio::select! {
        res = &mut run => res,
        sig = wait_for_termination_signal() => {
            control.cancel();
            // Await `&mut run` under a bounded timeout for ALL runs so ReadOnlyGuard / ScopeGuard
            // rollbacks, `--board` path claim releases, and snapshot persistence complete cleanly,
            // falling back to direct `teardown_executor` only if the run fails to wind down in time.
            let cancelled_state = if guards_and_board.worktree {
                match run.await {
                    Ok(st) => Some(st),
                    Err(err) => {
                        eprintln!("error: {}", scrub_terminal_line(&redactor.redact(&err.to_string())));
                        None
                    }
                }
            } else {
                match tokio::time::timeout(DEFAULT_TEARDOWN_TIMEOUT, &mut run).await {
                    Ok(Ok(st)) => Some(st),
                    Ok(Err(err)) => {
                        eprintln!("error: {}", scrub_terminal_line(&redactor.redact(&err.to_string())));
                        None
                    }
                    Err(_elapsed) => {
                        if let Some(exec) = &signal_teardown_exec
                            && let Err(teardown_err) =
                                teardown_executor(exec.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await
                        {
                            eprintln!(
                                "error: afc run cancelled by {sig} (teardown failed: {})",
                                scrub_terminal_line(&redactor.redact(&teardown_err.to_string()))
                            );
                        }
                        None
                    }
                }
            };
            if let Some((ref lease_client, ref admitted)) = active_lease {
                let settle_req = CompleteRunLeaseRequest {
                    state: RunSettlementState::Aborted,
                    close_reason: sig.to_ascii_lowercase(),
                };
                match tokio::time::timeout(
                    DEFAULT_TEARDOWN_TIMEOUT,
                    lease_client.complete_run(&admitted.complete_endpoint, &settle_req),
                )
                .await
                {
                    Ok(Ok(receipt)) => {
                        if let Some(store) = &persisted_store {
                            if let Some(mut st) = cancelled_state {
                                st.run_receipt = Some(receipt);
                                let _ = store.save_snapshot(&st).await;
                            } else if let Ok(mut saved) = store.load_snapshot(&admitted.run_id).await {
                                saved.run_receipt = Some(receipt);
                                let _ = store.save_snapshot(&saved).await;
                            }
                        }
                    }
                    Ok(Err(settle_err)) => eprintln!(
                        "error: run lease settlement failed after {sig}: {}",
                        scrub_terminal_line(&redactor.redact(&settle_err.to_string()))
                    ),
                    Err(elapsed) => {
                        eprintln!("error: run lease settlement timed out after {sig}: {elapsed}")
                    }
                }
            }
            eprintln!("error: afc run cancelled by {sig}");
            let code = if sig == "SIGTERM" { 143 } else { 130 };
            std::process::exit(code);
        }
    };

    let mut state = match run_result {
        Ok(state) => state,
        Err(err) => {
            if let Some((ref lease_client, ref admitted)) = active_lease {
                let settle_res = lease_client
                    .complete_run(
                        &admitted.complete_endpoint,
                        &CompleteRunLeaseRequest {
                            state: RunSettlementState::Aborted,
                            close_reason: "failed".to_string(),
                        },
                    )
                    .await;
                if let (Ok(receipt), Some(store)) = (settle_res, &persisted_store)
                    && let Ok(mut saved) = store.load_snapshot(&admitted.run_id).await
                {
                    saved.run_receipt = Some(receipt);
                    let _ = store.save_snapshot(&saved).await;
                }
            }
            return Err(format!(
                "afc run failed: {}",
                redactor.redact(&err.to_string())
            ));
        }
    };

    if let Some((ref lease_client, ref admitted)) = active_lease {
        let (settlement_state, close_reason) = match state.status {
            RunStatus::Completed => (RunSettlementState::Completed, "completed"),
            RunStatus::Denied => (RunSettlementState::Aborted, "denied"),
            RunStatus::LimitReached => (RunSettlementState::Aborted, "limit_reached"),
            RunStatus::Cancelled => (RunSettlementState::Aborted, "cancelled"),
            RunStatus::Failed | RunStatus::Running => (RunSettlementState::Aborted, "failed"),
        };
        let receipt = lease_client
            .complete_run(
                &admitted.complete_endpoint,
                &CompleteRunLeaseRequest {
                    state: settlement_state,
                    close_reason: close_reason.to_string(),
                },
            )
            .await
            .map_err(|err| {
                format!(
                    "failed to settle run lease: {}",
                    redactor.redact(&err.to_string())
                )
            })?;
        state.run_receipt = Some(receipt);
        if let Some(store) = &persisted_store {
            store.save_snapshot(&state).await.map_err(|err| {
                format!(
                    "failed to persist run receipt snapshot: {}",
                    redactor.redact(&err.to_string())
                )
            })?;
        }
    }

    if json_output {
        let redacted_val = state
            .to_redacted_json_value(&redactor)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        let out = serde_json::to_string_pretty(&redacted_val)
            .map_err(|err| format!("failed to format run state JSON: {err}"))?;
        println!("{out}");
    } else if quiet {
        print_quiet_summary(&state, Some(&redactor));
    } else {
        print_run_summary(
            &state,
            persisted_store.map(|store| store.snapshot_path(&state.id)),
            Some(&redactor),
        );
    }

    Ok(state.status)
}

fn scrub_terminal_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_env_secret_redactor() -> SecretRedactor {
    let mut redactor = SecretRedactor::new();
    if let Ok(varlock_env) = std::env::var("__VARLOCK_ENV") {
        redactor.register_varlock_env(&varlock_env);
    }
    for var in [
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "ANTHROPIC_API_KEY",
        "AFC_GATEWAY_TOKEN",
        "AFC_GATEWAY_API_KEY",
        "AFC_EXEC_TOKEN",
        "WINDSTREAM_API_KEY",
    ]
    .into_iter()
    .chain(
        LocalRuntime::ALL
            .into_iter()
            .flat_map(|r| r.token_env_vars().iter().copied()),
    ) {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                redactor.register_secret(trimmed.to_string());
            }
        }
    }
    redactor
}

fn resolve_board_path(flag: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = flag {
        if p.as_os_str().is_empty() {
            return Err("--board path must not be empty".to_string());
        }
        return Ok(p);
    }
    let env_val = std::env::var("AFC_BOARD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "no board path specified: pass --board <PATH> or set AFC_BOARD".to_string()
        })?;
    Ok(PathBuf::from(env_val))
}

fn resolve_board_agent(flag: Option<String>) -> Result<String, String> {
    let raw = flag
        .or_else(|| std::env::var("AFC_AGENT").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "no agent handle specified: pass --as <NAME> or set AFC_AGENT".to_string()
        })?;
    afc::validate_agent_name(&raw).map_err(|e| e.to_string())
}

fn format_board_post_line(post: &BoardPost) -> String {
    let mentions = if post.mentions.is_empty() {
        String::new()
    } else {
        format!(
            " to={}",
            post.mentions
                .iter()
                .map(|m| format!("@{m}"))
                .collect::<Vec<_>>()
                .join(",")
        )
    };
    let paths = if post.paths.is_empty() {
        String::new()
    } else {
        format!(" paths=[{}]", post.paths.join(","))
    };
    let body = post
        .body
        .replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
        .trim()
        .to_string();
    format!(
        "#{} [{}] @{}{}{}: {}",
        post.seq, post.kind, post.author, mentions, paths, body
    )
}

fn resolve_board_view_path(flag: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = flag {
        if p.as_os_str().is_empty() {
            return Err("--board path must not be empty".to_string());
        }
        return Ok(p);
    }
    if let Some(env_val) = std::env::var("AFC_BOARD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(PathBuf::from(env_val));
    }
    let default_rel = PathBuf::from(".afc/board.jsonl");
    if default_rel.is_file() {
        return Ok(default_rel);
    }
    Err("no board path specified: pass --board <PATH> or set AFC_BOARD".to_string())
}

fn format_board_view(
    board_path: &Path,
    participants: &BTreeSet<String>,
    claims: &[PathClaim],
    posts: &[BoardPost],
    redactor: &SecretRedactor,
) -> String {
    let scrub = |s: &str| redactor.redact(s);
    let mut lines = Vec::new();
    lines.push("AFC Collaboration Board".to_string());
    lines.push(format!(
        "  board:            {}",
        scrub(&board_path.display().to_string())
    ));
    if participants.is_empty() {
        lines.push("  participants:     (none)".to_string());
    } else {
        let handles: Vec<String> = participants
            .iter()
            .map(|p| format!("@{}", scrub(p)))
            .collect();
        lines.push(format!("  participants:     {}", handles.join(", ")));
    }

    lines.push(format!("Active Claims ({})", claims.len()));
    if claims.is_empty() {
        lines.push("  (no active path claims)".to_string());
    } else {
        for claim in claims {
            lines.push(format!(
                "  @{} -> {} (seq #{})",
                scrub(&claim.owner),
                scrub(&claim.pattern),
                claim.claimed_at_seq
            ));
        }
    }

    lines.push(format!("Messages ({})", posts.len()));
    if posts.is_empty() {
        lines.push("  (no board messages)".to_string());
    } else {
        for post in posts {
            lines.push(format!("  {}", scrub(&format_board_post_line(post))));
        }
    }

    lines.join("\n")
}

fn format_board_quiet_view(
    board_path: &Path,
    participants: &BTreeSet<String>,
    claims: &[PathClaim],
    posts: &[BoardPost],
    redactor: &SecretRedactor,
) -> String {
    let scrub = |s: &str| {
        redactor
            .redact(s)
            .replace("\r\n", " ")
            .replace(['\n', '\r'], " ")
            .trim()
            .to_string()
    };
    let claim_owners: BTreeSet<String> = claims
        .iter()
        .map(|c| format!("@{}", scrub(&c.owner)))
        .collect();
    let claims_line = if claims.is_empty() {
        "0 active".to_string()
    } else {
        format!(
            "{} active ({})",
            claims.len(),
            claim_owners.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    let messages_line = match posts.last() {
        Some(last) => format!(
            "{} shown (latest #{} [{}] @{})",
            posts.len(),
            last.seq,
            last.kind,
            scrub(&last.author)
        ),
        None => "0 shown".to_string(),
    };
    let part_label = if participants.len() == 1 {
        "1 participant".to_string()
    } else {
        format!("{} participants", participants.len())
    };
    format!(
        "board:    {} ({part_label})\nclaims:   {claims_line}\nmessages: {messages_line}",
        scrub(&board_path.display().to_string()),
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_board(
    top_board: Option<PathBuf>,
    top_for_agent: Option<String>,
    top_since: Option<u64>,
    top_limit: Option<usize>,
    top_json: bool,
    top_quiet: bool,
    action: Option<BoardCommands>,
) -> Result<(), String> {
    let redactor = build_env_secret_redactor();
    if action.is_some() && (top_for_agent.is_some() || top_since.is_some() || top_limit.is_some()) {
        return Err(
            "--for, --since, and --limit before a board subcommand are only supported on the default 'afc board' view (pass filter flags after 'afc board read')"
                .to_string(),
        );
    }
    let resolve_mode = |sub_json: bool, sub_quiet: bool| -> Result<(bool, bool), String> {
        let j = top_json || sub_json;
        let q = top_quiet || sub_quiet;
        if j && q {
            return Err("cannot combine --json and -q/--quiet".to_string());
        }
        Ok((j, q))
    };

    match action {
        None => {
            let (is_json, is_quiet) = resolve_mode(false, false)?;
            let since = top_since.unwrap_or(0);
            let limit = top_limit.unwrap_or(50);
            if limit == 0 {
                return Err("--limit must be at least 1".to_string());
            }
            let board_path = resolve_board_view_path(top_board)?;
            let store = FileBoardStore::with_redactor(&board_path, redactor.clone());
            // Single point-in-time read: derive claims, participants, and filtered messages atomically.
            let all_posts = store
                .read_since(0, usize::MAX)
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            let claims = afc::derive_active_claims(&all_posts);
            let mut participants = BTreeSet::new();
            for c in &claims {
                participants.insert(c.owner.clone());
            }
            for p in &all_posts {
                participants.insert(p.author.clone());
            }

            let mut posts: Vec<BoardPost> =
                all_posts.into_iter().filter(|p| p.seq > since).collect();
            if let Some(target) = top_for_agent {
                let clean_target = afc::validate_agent_name(&target).map_err(|e| e.to_string())?;
                posts.retain(|p| p.is_relevant_to(&clean_target));
            }
            if posts.len() > limit {
                let skip = posts.len() - limit;
                posts = posts.into_iter().skip(skip).collect();
            }

            if is_json {
                let payload = serde_json::json!({
                    "board": board_path.display().to_string(),
                    "participants": participants,
                    "claims": claims,
                    "posts": posts,
                });
                let out = serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("failed to serialize board view: {e}"))?;
                println!("{}", redactor.redact(&out));
            } else if is_quiet {
                println!(
                    "{}",
                    format_board_quiet_view(&board_path, &participants, &claims, &posts, &redactor)
                );
            } else {
                println!(
                    "{}",
                    format_board_view(&board_path, &participants, &claims, &posts, &redactor)
                );
            }
            Ok(())
        }
        Some(BoardCommands::Post {
            board,
            agent_name,
            kind,
            mentions,
            paths,
            json,
            quiet,
            message,
        }) => {
            let (is_json, is_quiet) = resolve_mode(json, quiet)?;
            let board_path = resolve_board_path(board.or(top_board))?;
            let author = resolve_board_agent(agent_name)?;
            let parsed_kind = PostKind::from_str(&kind).map_err(|e| e.to_string())?;
            let store = FileBoardStore::with_redactor(board_path, redactor.clone());
            let post = store
                .post(
                    NewBoardPost::note(author, message)
                        .with_kind(parsed_kind)
                        .with_mentions(mentions)
                        .with_paths(paths),
                )
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            if is_json {
                let out = serde_json::to_string_pretty(&post)
                    .map_err(|e| format!("failed to serialize board post: {e}"))?;
                println!("{}", redactor.redact(&out));
            } else if is_quiet {
                println!("seq: {}", post.seq);
            } else {
                println!(
                    "{}",
                    scrub_terminal_line(&redactor.redact(&format_board_post_line(&post)))
                );
            }
            Ok(())
        }
        Some(BoardCommands::Read {
            board,
            since,
            for_agent,
            limit,
            json,
            quiet,
        }) => {
            let (is_json, is_quiet) = resolve_mode(json, quiet)?;
            if limit == 0 {
                return Err("--limit must be at least 1".to_string());
            }
            let board_path = resolve_board_view_path(board.or(top_board))?;
            let store = FileBoardStore::with_redactor(board_path, redactor.clone());
            let mut posts = store
                .read_since(since, usize::MAX)
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            if let Some(target) = for_agent {
                let clean_target = afc::validate_agent_name(&target).map_err(|e| e.to_string())?;
                posts.retain(|p| p.is_relevant_to(&clean_target));
            }
            posts.truncate(limit);
            if is_json {
                let out = serde_json::to_string_pretty(&posts)
                    .map_err(|e| format!("failed to serialize board posts: {e}"))?;
                println!("{}", redactor.redact(&out));
            } else {
                if posts.is_empty() && !is_quiet {
                    println!("(no board messages)");
                }
                for post in &posts {
                    println!(
                        "{}",
                        scrub_terminal_line(&redactor.redact(&format_board_post_line(post)))
                    );
                }
            }
            Ok(())
        }
        Some(BoardCommands::Claim {
            board,
            agent_name,
            json,
            quiet,
            paths,
        }) => {
            let (is_json, is_quiet) = resolve_mode(json, quiet)?;
            let board_path = resolve_board_path(board.or(top_board))?;
            let owner = resolve_board_agent(agent_name)?;
            let store = FileBoardStore::with_redactor(board_path, redactor.clone());
            let claims = store
                .claim_paths(&owner, &paths)
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            print_claims(&claims, is_json, is_quiet, &redactor)
        }
        Some(BoardCommands::Release {
            board,
            agent_name,
            json,
            quiet,
            paths,
        }) => {
            let (is_json, is_quiet) = resolve_mode(json, quiet)?;
            let board_path = resolve_board_path(board.or(top_board))?;
            let owner = resolve_board_agent(agent_name)?;
            let store = FileBoardStore::with_redactor(board_path, redactor.clone());
            let released = store
                .release_claims(&owner, &paths)
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            if is_json {
                println!(
                    "{}",
                    serde_json::json!({ "owner": owner, "released": released })
                );
            } else if is_quiet {
                println!("released: {released}");
            } else {
                println!("Released {released} claim(s) for @{owner}");
            }
            Ok(())
        }
        Some(BoardCommands::Claims { board, json, quiet }) => {
            let (is_json, is_quiet) = resolve_mode(json, quiet)?;
            let board_path = resolve_board_view_path(board.or(top_board))?;
            let store = FileBoardStore::with_redactor(board_path, redactor.clone());
            let claims = store
                .active_claims()
                .await
                .map_err(|e| scrub_terminal_line(&redactor.redact(&e.to_string())))?;
            print_claims(&claims, is_json, is_quiet, &redactor)
        }
    }
}

fn print_claims(
    claims: &[PathClaim],
    json: bool,
    quiet: bool,
    redactor: &SecretRedactor,
) -> Result<(), String> {
    if json {
        let out = serde_json::to_string_pretty(claims)
            .map_err(|e| format!("failed to serialize claims: {e}"))?;
        println!("{}", redactor.redact(&out));
    } else {
        if claims.is_empty() && !quiet {
            println!("(no active path claims)");
        }
        for claim in claims {
            println!(
                "@{} -> {} (seq #{})",
                scrub_terminal_line(&redactor.redact(&claim.owner)),
                scrub_terminal_line(&redactor.redact(&claim.pattern)),
                claim.claimed_at_seq
            );
        }
    }
    Ok(())
}

async fn wait_for_termination_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let sigterm = signal(SignalKind::terminate());
        let sigint = signal(SignalKind::interrupt());
        match (sigint, sigterm) {
            (Ok(mut int_stream), Ok(mut term_stream)) => {
                tokio::select! {
                    _ = int_stream.recv() => "SIGINT",
                    _ = term_stream.recv() => "SIGTERM",
                }
            }
            (Ok(mut int_stream), Err(_)) => {
                let _ = int_stream.recv().await;
                "SIGINT"
            }
            (Err(_), Ok(mut term_stream)) => {
                let _ = term_stream.recv().await;
                "SIGTERM"
            }
            (Err(_), Err(_)) => {
                let _ = tokio::signal::ctrl_c().await;
                "SIGINT"
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

fn demo_charter() -> CharterSpec {
    let mut traits = BTreeMap::new();
    traits.insert(
        "verification".to_string(),
        "Verify concrete command output before calling finish.".to_string(),
    );
    CharterSpec {
        id: "afc-demo-charter".to_string(),
        revision: "0.1.0-demo".to_string(),
        identity:
            "You are an offline reference coding agent running inside the AFC bounded code space."
                .to_string(),
        principles: vec![
            "Keep changes minimal and verifiable.".to_string(),
            "Never expose active secrets in observations or summaries.".to_string(),
        ],
        traits,
        coding_guidance: vec!["Run commands only within the assigned workspace.".to_string()],
        allowed_models: vec!["afc-fixture-v1".to_string()],
        metadata: BTreeMap::new(),
    }
}

async fn run_demo(
    output_dir: Option<PathBuf>,
    json_output: bool,
    quiet: bool,
) -> Result<(), String> {
    let temp_workspace =
        tempfile::tempdir().map_err(|err| format!("failed to create temp workspace: {err}"))?;
    let ws_path = temp_workspace.path();

    std::fs::write(
        ws_path.join("AGENTS.md"),
        "# Demo Workspace Instructions\nVerify every created file before finishing.\n",
    )
    .map_err(|err| format!("failed to seed AGENTS.md: {err}"))?;

    let fake_secret = "demo_secret_token_9f8e7d6c5b4a3210";
    std::fs::write(ws_path.join(".demo-fixture-secret"), fake_secret)
        .map_err(|err| format!("failed to seed synthetic secret fixture: {err}"))?;
    let redactor = SecretRedactor::with_secrets([fake_secret]);

    let charter = demo_charter();
    let receipt = charter.receipt();

    let adapter = Arc::new(
        FixtureAdapter::new([
            FixtureTurn::exec(
                "demo_call_1",
                "printf 'hello from afc\\n' > artifact.txt && printf 'secret=' && cat .demo-fixture-secret && printf '\\n' && cat artifact.txt",
            ),
            FixtureTurn::finish(
                "demo_call_2",
                "Created artifact.txt in the temporary workspace and confirmed secret redaction.",
                "Executed shell command creating artifact.txt, verified its contents ('hello from afc'), and confirmed active secret output was redacted.",
                vec!["artifact.txt".to_string()],
            ),
        ])
        .with_charter_receipt(CharterReceiptRef {
            id: receipt.id.clone(),
            revision: receipt.revision.clone(),
            sha256: Some(receipt.sha256.clone()),
        }),
    );

    let store_dir = match &output_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .map_err(|err| format!("failed to create output dir {}: {err}", dir.display()))?;
            dir.clone()
        }
        None => ws_path.join(".afc-runs"),
    };
    let store = Arc::new(JsonRunStore::with_redactor(&store_dir, redactor.clone()));

    let runner = CodeSpaceRunner::new(ws_path, "afc-fixture-v1", adapter, Arc::new(AlwaysApprove))
        .with_charter(charter, CharterAuthorityMode::ClientBundled)
        .with_redactor(redactor.clone())
        .with_store(store.clone())
        .with_reasoning_effort(ReasoningEffort::Medium)
        .with_run_id("afc-demo-run");

    let state = runner
        .run("Create artifact.txt, test secret redaction, and submit structured finish.")
        .await
        .map_err(|err| format!("demo run failed: {err}"))?;

    let serialized = serde_json::to_string(&state).unwrap_or_default();
    if serialized.contains(fake_secret) {
        return Err("redaction invariant violated: synthetic secret appeared in RunState".into());
    }

    if json_output {
        let redacted_val = state
            .to_redacted_json_value(&redactor)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        let out = serde_json::to_string_pretty(&redacted_val)
            .map_err(|err| format!("failed to format run state JSON: {err}"))?;
        println!("{out}");
    } else if quiet {
        print_quiet_summary(&state, Some(&redactor));
    } else {
        print_run_summary(
            &state,
            output_dir.as_ref().map(|_| store.snapshot_path(&state.id)),
            Some(&redactor),
        );
    }

    Ok(())
}

async fn run_inspect(run_file: PathBuf, json_output: bool, quiet: bool) -> Result<(), String> {
    let redactor = build_env_secret_redactor();
    let state = JsonRunStore::load_snapshot_from_path(&run_file)
        .await
        .map_err(|err| {
            format!(
                "failed to load run snapshot {}: {}",
                run_file.display(),
                scrub_terminal_line(&redactor.redact(&err.to_string()))
            )
        })?;

    if json_output {
        let redacted_val = state
            .to_redacted_json_value(&redactor)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        let out = serde_json::to_string_pretty(&redacted_val)
            .map_err(|err| format!("failed to format run state JSON: {err}"))?;
        println!("{out}");
    } else if quiet {
        print_quiet_summary(&state, Some(&redactor));
    } else {
        print_run_summary(&state, Some(run_file), Some(&redactor));
    }

    Ok(())
}

fn format_quiet_summary(state: &RunState, redactor: Option<&SecretRedactor>) -> String {
    let line = |text: &str| -> String {
        let scrubbed = match redactor {
            Some(r) => r.redact(text),
            None => text.to_string(),
        };
        scrub_terminal_line(&scrubbed)
    };
    if state.status == RunStatus::Completed
        && let Some(finish) = &state.finish
    {
        let paths = state
            .worktree
            .as_ref()
            .and_then(|w| w.actual_paths.as_ref())
            .unwrap_or(&finish.changed_files);
        let files = if paths.is_empty() {
            "none".to_string()
        } else {
            paths.iter().map(|f| line(f)).collect::<Vec<_>>().join(", ")
        };
        format!(
            "summary:  {}\nverified: {}\nfiles:    {}",
            line(&finish.summary),
            line(&finish.verification),
            files
        )
    } else {
        let error = state
            .error
            .as_deref()
            .map(line)
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "run ended without finish".to_string());
        let status_line = match state.error_code.as_deref().map(line) {
            Some(code) if !code.is_empty() => format!("{:?} ({code})", state.status),
            _ => format!("{:?}", state.status),
        };
        format!(
            "status: {status_line}\nerror:  {error}\nsteps:  {}",
            state.steps
        )
    }
}

fn print_quiet_summary(state: &RunState, redactor: Option<&SecretRedactor>) {
    println!("{}", format_quiet_summary(state, redactor));
}

const VALID_PROVIDERS: &str = "openai, gemini, anthropic, gateway, windstream, lmstudio, local";

fn parse_provider_name(raw: &str) -> Option<ProviderArg> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "lmstudio" => Some(ProviderArg::Local(Some(LocalRuntime::LmStudio))),
        "local" => Some(ProviderArg::Local(None)),
        "openai" => Some(ProviderArg::Openai),
        "gemini" => Some(ProviderArg::Gemini),
        "anthropic" => Some(ProviderArg::Anthropic),
        "gateway" => Some(ProviderArg::Gateway),
        "windstream" => Some(ProviderArg::Windstream),
        _ => None,
    }
}

fn infer_provider_from_model(model: &str) -> Option<ProviderArg> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("gemini-") {
        Some(ProviderArg::Gemini)
    } else if lower.starts_with("claude-") {
        Some(ProviderArg::Anthropic)
    } else if lower.starts_with("gpt-")
        || lower == "o1"
        || lower.starts_with("o1-")
        || lower == "o3"
        || lower.starts_with("o3-")
        || lower == "o4"
        || lower.starts_with("o4-")
    {
        Some(ProviderArg::Openai)
    } else {
        None
    }
}

fn split_effort_suffix(model: &str) -> (&str, Option<Option<ReasoningEffort>>) {
    let lower = model.to_ascii_lowercase();
    // Match `-xhigh` before `-high` so `<model>-xhigh` never strips to `<model>-x`.
    for (suffix, eff) in [
        ("-xhigh", Some(ReasoningEffort::XHigh)),
        ("-low", Some(ReasoningEffort::Low)),
        ("-medium", Some(ReasoningEffort::Medium)),
        ("-high", Some(ReasoningEffort::High)),
        ("-none", None),
    ] {
        if lower.ends_with(suffix) && model.len() > suffix.len() {
            let base = &model[..model.len() - suffix.len()];
            if !base.trim().is_empty() {
                return (base, Some(eff));
            }
        }
    }
    (model, None)
}

/// Local IDs are opaque after an optional, known runtime prefix. Never infer a
/// cloud provider or split an effort suffix from the remaining model name.
fn local_model(
    raw: &str,
    cli_provider: Option<ProviderArg>,
    env_provider: Option<ProviderArg>,
    model_from_cli: bool,
    cli_runtime: Option<LocalRuntime>,
    env_runtime: Option<&str>,
) -> Result<Option<(LocalRuntime, String)>, String> {
    let selected = cli_provider.or(env_provider);
    let prefix = raw.split_once('/').and_then(|(head, rest)| {
        match parse_provider_name(head)? {
            ProviderArg::Local(None) => Some((None, rest)),
            // With --provider local, a bare lmstudio/ can be a model namespace.
            ProviderArg::Local(Some(runtime)) if selected != Some(ProviderArg::Local(None)) => {
                Some((Some(runtime), rest))
            }
            _ => None,
        }
    });
    if prefix.is_none() && !matches!(selected, Some(ProviderArg::Local(_))) {
        if cli_runtime.is_some() {
            return Err("--runtime requires a local provider".into());
        }
        return Ok(None);
    }
    if prefix.is_some()
        && (cli_provider.is_some() || !model_from_cli)
        && selected.is_some_and(|p| !matches!(p, ProviderArg::Local(_)))
    {
        return Err(
            "conflicting provider: local model prefix disagrees with provider selection".into(),
        );
    }
    let (prefix_runtime, body) = match prefix {
        Some((None, rest)) => rest
            .split_once('/')
            .and_then(|(head, id)| head.parse::<LocalRuntime>().ok().map(|r| (Some(r), id)))
            .unwrap_or((None, rest)),
        Some(legacy) => legacy,
        None => (None, raw),
    };
    let alias = match selected {
        Some(ProviderArg::Local(runtime)) => runtime,
        _ => None,
    };
    let explicit = prefix_runtime.or(cli_runtime);
    if prefix_runtime.zip(cli_runtime).is_some_and(|(a, b)| a != b)
        || (cli_provider.is_some() && alias.zip(explicit).is_some_and(|(a, b)| a != b))
    {
        return Err("conflicting local runtime selections".into());
    }
    let runtime = match explicit.or(alias) {
        Some(runtime) => runtime,
        None => env_runtime
            .ok_or("local provider requires --runtime or AFC_LOCAL_RUNTIME")?
            .parse()?,
    };
    if body.trim().is_empty() {
        return Err("--model must be a non-empty model identifier".into());
    }
    Ok(Some((runtime, body.into())))
}

#[cfg(test)]
fn resolve_model_spec(
    cli_provider: Option<ProviderArg>,
    cli_model: Option<String>,
    cli_effort: Option<EffortArg>,
    cli_no_effort: bool,
    env_provider: Option<String>,
    env_model: Option<String>,
) -> Result<(ProviderArg, String, Option<ReasoningEffort>), String> {
    resolve_model_spec_with_env(
        cli_provider,
        cli_model,
        cli_effort,
        cli_no_effort,
        env_provider,
        env_model,
        false,
        false,
        None,
        None,
    )
}

/// Resolves `(ProviderArg, wire_model, Option<ReasoningEffort>)` fail-closed from `agy`-style
/// `-m <[provider/]model[-low|-medium|-high|-none]>` plus optional explicit overrides and
/// `WINDSTREAM_API_KEY` / `AFC_GATEWAY_URL` auto-selection.
#[allow(clippy::too_many_arguments)]
fn resolve_model_spec_with_env(
    cli_provider: Option<ProviderArg>,
    cli_model: Option<String>,
    cli_effort: Option<EffortArg>,
    cli_no_effort: bool,
    env_provider: Option<String>,
    env_model: Option<String>,
    has_windstream_api_key: bool,
    has_gateway_url: bool,
    cli_runtime: Option<LocalRuntime>,
    env_runtime: Option<&str>,
) -> Result<(ProviderArg, String, Option<ReasoningEffort>), String> {
    // 1. Validate raw --model / AFC_MODEL input.
    let (raw_model, model_from_cli) = match cli_model {
        Some(m) => {
            let trimmed = m.trim().to_string();
            if trimmed.is_empty() {
                return Err("--model must be a non-empty model identifier".to_string());
            }
            (trimmed, true)
        }
        None => {
            let env_trimmed = env_model.map(|m| m.trim().to_string()).unwrap_or_default();
            if env_trimmed.is_empty() {
                if cli_provider.is_none() && env_provider.is_none() {
                    return Err(format!(
                        "no model specified: pass -m/--model <[provider/]model[-effort]> or set AFC_MODEL / AFC_PROVIDER (valid providers: {VALID_PROVIDERS})"
                    ));
                }
                return Err("no model specified: pass -m/--model or set AFC_MODEL".to_string());
            }
            (env_trimmed, false)
        }
    };

    let resolve_effort_and_wire = |model_body: &str| -> (String, Option<ReasoningEffort>) {
        if cli_no_effort {
            (model_body.to_string(), None)
        } else if let Some(explicit_eff) = cli_effort {
            (model_body.to_string(), explicit_eff.into_reasoning_effort())
        } else {
            let (base, parsed_eff) = split_effort_suffix(model_body);
            (
                base.to_string(),
                parsed_eff.unwrap_or(Some(ReasoningEffort::Medium)),
            )
        }
    };

    let parse_env_prov = || -> Result<Option<ProviderArg>, String> {
        match env_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => parse_provider_name(raw).map(Some).ok_or_else(|| {
                format!("invalid AFC_PROVIDER value: valid providers are {VALID_PROVIDERS}")
            }),
            None => Ok(None),
        }
    };

    let validated_env_prov = if cli_provider.is_some() {
        None
    } else {
        parse_env_prov()?
    };

    if let Some((runtime, model)) = local_model(
        &raw_model,
        cli_provider,
        validated_env_prov,
        model_from_cli,
        cli_runtime,
        env_runtime,
    )? {
        let effort = cli_effort.and_then(EffortArg::into_reasoning_effort);
        return Ok((ProviderArg::Local(Some(runtime)), model, effort));
    }

    // Check for explicit `gateway/` or `windstream/` prefix in `--model`.
    let explicit_gw_prefix = match raw_model.split_once('/') {
        Some((head, rest)) if head.trim().eq_ignore_ascii_case("gateway") => {
            let rest = rest.trim();
            if rest.is_empty() {
                return Err("--model must be a non-empty model identifier".to_string());
            }
            Some((ProviderArg::Gateway, rest))
        }
        Some((head, rest)) if head.trim().eq_ignore_ascii_case("windstream") => {
            let rest = rest.trim();
            if rest.is_empty() {
                return Err("--model must be a non-empty model identifier".to_string());
            }
            Some((ProviderArg::Windstream, rest))
        }
        _ => None,
    };

    if let Some((gw_pref_prov, rest)) = explicit_gw_prefix {
        if let Some(flag_p) = cli_provider
            && flag_p != gw_pref_prov
        {
            return Err(
                "conflicting provider: --provider flag disagrees with '<provider>/' prefix in --model"
                    .to_string(),
            );
        }
        if cli_provider.is_none()
            && !model_from_cli
            && let Some(env_p) = parse_env_prov()?
            && env_p != gw_pref_prov
        {
            return Err(
                "conflicting provider: AFC_PROVIDER disagrees with '<provider>/' prefix in AFC_MODEL"
                    .to_string(),
            );
        }
        let (wire_model, effort) = resolve_effort_and_wire(rest);
        return Ok((gw_pref_prov, wire_model, effort));
    }

    // Gateway and Windstream modes preserve compound `<vendor>/<model>` rate-card IDs
    // (`openai/*`, `anthropic/*`, `google/*`, `@cf/*`) intact on the wire.
    let gateway_like_target = match cli_provider {
        Some(ProviderArg::Windstream) => Some(ProviderArg::Windstream),
        Some(ProviderArg::Gateway) => Some(ProviderArg::Gateway),
        Some(_) => None,
        None => match validated_env_prov {
            Some(ProviderArg::Windstream) => Some(ProviderArg::Windstream),
            Some(ProviderArg::Gateway) => Some(ProviderArg::Gateway),
            Some(_) => None,
            None => {
                if has_gateway_url {
                    Some(ProviderArg::Gateway)
                } else if has_windstream_api_key {
                    Some(ProviderArg::Windstream)
                } else {
                    None
                }
            }
        },
    };

    if let Some(gw_provider) = gateway_like_target {
        let (wire_model, effort) = resolve_effort_and_wire(&raw_model);
        return Ok((gw_provider, wire_model, effort));
    }

    // 2. Direct provider resolution: extract optional `<provider>/` prefix (openai|gemini|anthropic).
    let (prefix_provider, after_prefix) = match raw_model.split_once('/') {
        Some((maybe_prov, rest)) => match parse_provider_name(maybe_prov) {
            Some(p) => {
                let rest = rest.trim();
                if rest.is_empty() {
                    return Err("--model must be a non-empty model identifier".to_string());
                }
                (Some(p), rest)
            }
            None => (None, raw_model.as_str()),
        },
        None => (None, raw_model.as_str()),
    };

    // 3. Resolve effort: explicit `--effort` / `--no-effort` keeps the model name literal.
    let (wire_model, effort) = resolve_effort_and_wire(after_prefix);

    // 4. Resolve provider fail-closed.
    if let (Some(flag_p), Some(pref_p)) = (cli_provider, prefix_provider)
        && flag_p != pref_p
    {
        return Err(
            "conflicting provider: --provider flag disagrees with '<provider>/' prefix in --model"
                .to_string(),
        );
    }

    let provider = if let Some(flag_p) = cli_provider {
        flag_p
    } else if let Some(pref_p) = prefix_provider {
        if !model_from_cli
            && let Some(env_p) = parse_env_prov()?
            && env_p != pref_p
        {
            return Err(
                "conflicting provider: AFC_PROVIDER disagrees with '<provider>/' prefix in AFC_MODEL"
                    .to_string(),
            );
        }
        pref_p
    } else if let Some(env_p) = parse_env_prov()? {
        env_p
    } else if let Some(inferred) = infer_provider_from_model(&wire_model) {
        inferred
    } else {
        return Err(format!(
            "cannot infer provider for model '{wire_model}': pass -m <provider>/{wire_model} or set AFC_PROVIDER (valid providers: {VALID_PROVIDERS})"
        ));
    };

    Ok((provider, wire_model, effort))
}

fn format_settlement_lines(
    run_receipt: &serde_json::Value,
    scrub: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let mut lines = Vec::new();
    let total_usd = run_receipt
        .get("total_settled")
        .and_then(|t| t.get("usd"))
        .and_then(serde_json::Value::as_str);
    let state_str = run_receipt.get("state").and_then(serde_json::Value::as_str);
    let sig_obj = run_receipt.get("signature").filter(|v| v.is_object());
    let signed_alg = sig_obj.and_then(|s| {
        let alg = s
            .get("alg")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|a| !a.is_empty())?;
        let _sig = s
            .get("sig")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        Some(alg)
    });

    if let Some(usd) = total_usd {
        let mut meta = Vec::new();
        if let Some(st) = state_str
            && !st.eq_ignore_ascii_case("completed")
        {
            meta.push(scrub(st));
        }
        if let Some(alg) = signed_alg {
            meta.push(format!("{} signed", scrub(alg)));
        }
        if meta.is_empty() {
            lines.push(format!("  settled:          {}", scrub(usd)));
        } else {
            lines.push(format!(
                "  settled:          {} ({})",
                scrub(usd),
                meta.join(" · ")
            ));
        }
    } else if let Some(st) = state_str {
        lines.push(format!("  state:            {}", scrub(st)));
    }

    if let Some(model_item) = run_receipt
        .get("line_items")
        .and_then(|li| li.get("model"))
        .filter(|v| v.is_object())
    {
        let total = model_item
            .get("total")
            .and_then(|t| t.get("usd"))
            .and_then(serde_json::Value::as_str);
        let turns = model_item.get("turns").and_then(serde_json::Value::as_u64);

        let turn_label = turns.map(|t| {
            if t == 1 {
                "1 turn".to_string()
            } else {
                format!("{t} turns")
            }
        });
        if let Some(usd) = total {
            match turn_label {
                Some(t) => lines.push(format!("  model:            {} ({t})", scrub(usd))),
                None => lines.push(format!("  model:            {}", scrub(usd))),
            }
        } else if let Some(t) = turn_label {
            lines.push(format!("  model:            {t}"));
        }
    }

    if let Some(exec_item) = run_receipt
        .get("line_items")
        .and_then(|li| li.get("execution"))
        .filter(|v| v.is_object())
    {
        let total = exec_item
            .get("total")
            .and_then(|t| t.get("usd"))
            .and_then(serde_json::Value::as_str);
        let units_zero = exec_item
            .get("total")
            .and_then(|t| t.get("units"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|u| u.trim() == "0");
        let leases = exec_item.get("leases").and_then(serde_json::Value::as_u64);
        if !(leases == Some(0) && units_zero) {
            let ops = exec_item
                .get("operations")
                .and_then(serde_json::Value::as_u64);
            let providers: Vec<String> = exec_item
                .get("providers")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(scrub)
                        .collect()
                })
                .unwrap_or_default();
            let tier = exec_item.get("tier").and_then(serde_json::Value::as_str);
            let duration_ms = exec_item
                .get("active_duration_ms")
                .and_then(serde_json::Value::as_u64);

            let mut meta = Vec::new();
            if !providers.is_empty() {
                let prov_joined = providers.join("+");
                match tier {
                    Some(t) => meta.push(format!("{prov_joined}/{}", scrub(t))),
                    None => meta.push(prov_joined),
                }
            } else if let Some(t) = tier {
                meta.push(scrub(t));
            }
            if let Some(o) = ops
                && o > 0
            {
                meta.push(if o == 1 {
                    "1 op".to_string()
                } else {
                    format!("{o} ops")
                });
            }
            if let Some(ms) = duration_ms
                && ms > 0
            {
                if ms >= 1000 {
                    meta.push(format!("{:.2}s", ms as f64 / 1000.0));
                } else {
                    meta.push(format!("{ms}ms"));
                }
            }
            if let Some(usd) = total {
                if meta.is_empty() {
                    lines.push(format!("  sandbox:          {}", scrub(usd)));
                } else {
                    lines.push(format!(
                        "  sandbox:          {} ({})",
                        scrub(usd),
                        meta.join(" · ")
                    ));
                }
            } else if !meta.is_empty() {
                lines.push(format!("  sandbox:          {}", meta.join(" · ")));
            }
        }
    }

    if let Some(sha) = run_receipt
        .get("receipt_sha256")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("  run_receipt:      {}", scrub(sha)));
    }

    lines
}

fn format_balance_quiet_summary(payload: &serde_json::Value, redactor: &SecretRedactor) -> String {
    let scrub = |s: &str| scrub_terminal_line(&redactor.redact(s));
    let org_name = payload
        .get("standing")
        .and_then(|s| {
            s.get("organization_name")
                .or_else(|| s.get("organization_id"))
        })
        .and_then(serde_json::Value::as_str)
        .unwrap_or("account");
    let readiness = payload
        .get("balance")
        .and_then(|b| b.get("readiness"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let available = payload
        .get("balance")
        .and_then(|b| b.get("available"))
        .and_then(|a| a.get("usd"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("n/a");
    let window = payload
        .get("pulse")
        .and_then(|p| p.get("window"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("24h");
    let settled = payload
        .get("pulse")
        .and_then(|p| p.get("totals"))
        .and_then(|t| t.get("settled"))
        .and_then(|s| s.get("usd"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("$0.00");
    format!(
        "standing:  {} ({})\navailable: {}\nsettled:   {} ({})",
        scrub(org_name),
        scrub(readiness),
        scrub(available),
        scrub(settled),
        scrub(window)
    )
}

fn format_balance_summary(payload: &serde_json::Value, redactor: &SecretRedactor) -> String {
    let scrub = |s: &str| scrub_terminal_line(&redactor.redact(s));
    let mut out = Vec::new();
    out.push("AFC Account".to_string());

    if let Some(st) = payload.get("standing").filter(|v| v.is_object()) {
        let name = st
            .get("organization_name")
            .or_else(|| st.get("organization_id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let mut meta = Vec::new();
        for key in ["plan", "viewer_role"] {
            if let Some(val) = st.get(key).and_then(serde_json::Value::as_str) {
                meta.push(scrub(val));
            }
        }
        if let Some(scope) = st.get("scope").and_then(serde_json::Value::as_str)
            && scope != "organization"
        {
            meta.push(format!("scope={}", scrub(scope)));
        }
        if meta.is_empty() {
            out.push(format!("  organization:     {}", scrub(name)));
        } else {
            out.push(format!(
                "  organization:     {} ({})",
                scrub(name),
                meta.join(" · ")
            ));
        }
    }

    if let Some(bal) = payload.get("balance").filter(|v| v.is_object()) {
        let readiness = bal.get("readiness").and_then(serde_json::Value::as_str);
        if let Some(avail) = bal.get("available").filter(|v| v.is_object())
            && let Some(usd) = avail.get("usd").and_then(serde_json::Value::as_str)
        {
            match readiness {
                Some(r) => out.push(format!("  available:        {} ({})", scrub(usd), scrub(r))),
                None => out.push(format!("  available:        {}", scrub(usd))),
            }
        } else if let Some(r) = readiness {
            out.push(format!("  readiness:        {}", scrub(r)));
        }
        if let Some(held) = bal.get("held").filter(|v| v.is_object())
            && let Some(usd) = held.get("usd").and_then(serde_json::Value::as_str)
        {
            let non_zero = held
                .get("units")
                .and_then(serde_json::Value::as_str)
                .map(|u| u.trim() != "0")
                .unwrap_or_else(|| usd.trim() != "$0.00" && usd.trim() != "$0.0000");
            if non_zero {
                out.push(format!("  in_flight:        {}", scrub(usd)));
            }
        }
        if let Some(ar) = bal.get("auto_reload").filter(|v| v.is_object()) {
            let enabled = ar
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                || ar
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("enabled"));
            if enabled {
                out.push("  auto_reload:      enabled".to_string());
            }
        }
    }

    if let Some(pulse) = payload.get("pulse").filter(|v| v.is_object()) {
        let win = pulse
            .get("window")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("24h");
        out.push(format!("Throughput ({})", scrub(win)));
        if let Some(settled) = pulse
            .get("totals")
            .and_then(|t| t.get("settled"))
            .filter(|v| v.is_object())
            && let Some(usd) = settled.get("usd").and_then(serde_json::Value::as_str)
        {
            out.push(format!("  settled:          {}", scrub(usd)));
        }
        if let Some(surfaces) = pulse
            .get("by_surface")
            .and_then(serde_json::Value::as_array)
        {
            for item in surfaces {
                let Some(surface) = item.get("surface").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let usd = item
                    .get("settled")
                    .and_then(|s| s.get("usd"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("$0.00");
                let count = item.get("count").and_then(serde_json::Value::as_u64);
                let median = item
                    .get("median")
                    .and_then(|m| m.get("usd"))
                    .and_then(serde_json::Value::as_str);
                let label = match surface {
                    "run" => "runs:".to_string(),
                    "sandbox" => "sandboxes:".to_string(),
                    other => format!("{}:", scrub(other)),
                };
                let mut parts = Vec::new();
                if let Some(c) = count {
                    parts.push(format!("{c} completed"));
                }
                parts.push(scrub(usd));
                let body = parts.join(" · ");
                match median {
                    Some(m) => {
                        out.push(format!("  {label:<18}{body} (median {})", scrub(m)));
                    }
                    None => out.push(format!("  {label:<18}{body}")),
                }
            }
        }
    }

    if let Some(recent) = payload
        .get("activity")
        .and_then(|a| a.get("recent"))
        .and_then(serde_json::Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        out.push(format!("Recent Activity ({})", recent.len()));
        for entry in recent {
            let id = entry
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let surface = entry
                .get("surface")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let usd = entry
                .get("settled")
                .and_then(|s| s.get("usd"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("n/a");
            let target = entry
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    let prov = entry.get("provider").and_then(serde_json::Value::as_str)?;
                    match entry.get("tier").and_then(serde_json::Value::as_str) {
                        Some(tier) => Some(format!("{prov}/{tier}")),
                        None => Some(prov.to_string()),
                    }
                })
                .unwrap_or_default();
            if target.is_empty() {
                out.push(format!(
                    "  {} [{}] {}",
                    scrub(id),
                    scrub(surface),
                    scrub(usd)
                ));
            } else {
                out.push(format!(
                    "  {} [{}] {} ({})",
                    scrub(id),
                    scrub(surface),
                    scrub(usd),
                    scrub(&target)
                ));
            }
        }
    }

    out.join("\n")
}

#[allow(clippy::too_many_arguments)]
async fn run_account(
    provider: Option<AccountProviderArg>,
    endpoint: Option<String>,
    window: AccountWindow,
    scope: Option<AccountScope>,
    recent_limit: u32,
    timeout_secs: u64,
    keychain_service: String,
    no_keychain: bool,
    json_output: bool,
    quiet: bool,
) -> Result<(), String> {
    let afc_gateway_url = std::env::var("AFC_GATEWAY_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let windstream_base_url = std::env::var("WINDSTREAM_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let windstream_org = std::env::var("WINDSTREAM_ORG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let has_ws_key = std::env::var("WINDSTREAM_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());

    let selected = match provider {
        Some(p) => p,
        None => {
            if afc_gateway_url.is_some() && !has_ws_key {
                AccountProviderArg::Gateway
            } else {
                AccountProviderArg::Windstream
            }
        }
    };

    let (cred_provider, base_url) = match selected {
        AccountProviderArg::Windstream => {
            let url = endpoint
                .or(windstream_base_url)
                .unwrap_or_else(|| DEFAULT_FIRST_PARTY_BASE_URL.to_string());
            (CredentialProvider::Windstream, url)
        }
        AccountProviderArg::Gateway => {
            let url = endpoint.or(afc_gateway_url).ok_or_else(|| {
                "afc account with --provider gateway requires AFC_GATEWAY_URL or --endpoint <BASE_URL>"
                    .to_string()
            })?;
            (CredentialProvider::Gateway, url)
        }
    };

    let cred_options = CredentialOptions {
        keychain_service,
        use_keychain: !no_keychain,
    };
    let resolved_cred = resolve_provider_credential(cred_provider, &cred_options)?;
    let mut redactor = build_active_secret_redactor(&resolved_cred.secret);
    if let Ok(varlock_env) = std::env::var("__VARLOCK_ENV") {
        redactor.register_varlock_env(&varlock_env);
    }

    let shared_alert_redactor = Arc::new(Mutex::new(redactor.clone()));
    let alert_observer = make_stderr_alert_observer(Arc::clone(&shared_alert_redactor));

    let mut cfg = RunLeaseClientConfig::from_base_url(&base_url, resolved_cred.secret)
        .map_err(|err| {
            format!(
                "invalid account gateway base URL configuration: {}",
                redactor.redact(&err.to_string())
            )
        })?
        .with_timeout(Duration::from_secs(timeout_secs))
        .with_redactor(redactor.clone())
        .with_header_alert_observer(ACCOUNT_ALERT_HEADER, alert_observer);
    if let Some(org) = windstream_org.as_deref() {
        cfg = cfg.with_header(ORG_CONTEXT_HEADER, org).map_err(|err| {
            format!(
                "invalid WINDSTREAM_ORG header: {}",
                redactor.redact(&err.to_string())
            )
        })?;
    }

    let client = RunLeaseClient::new(cfg).map_err(|err| {
        format!(
            "failed to initialize account client: {}",
            redactor.redact(&err.to_string())
        )
    })?;
    let payload = client
        .fetch_account(&AccountQuery {
            scope,
            window: Some(window),
            recent_limit: Some(recent_limit),
        })
        .await
        .map_err(|err| format!("afc account failed: {}", redactor.redact(&err.to_string())))?;

    if json_output {
        let out = serde_json::to_string_pretty(&payload)
            .map_err(|err| format!("failed to serialize account JSON: {err}"))?;
        println!("{}", redactor.redact(&out));
    } else if quiet {
        println!("{}", format_balance_quiet_summary(&payload, &redactor));
    } else {
        println!("{}", format_balance_summary(&payload, &redactor));
    }
    Ok(())
}

fn print_run_summary(
    state: &RunState,
    persisted_path: Option<PathBuf>,
    redactor: Option<&SecretRedactor>,
) {
    let scrub = |text: &str| {
        let redacted = match redactor {
            Some(r) => r.redact(text),
            None => text.to_string(),
        };
        scrub_terminal_line(&redacted)
    };

    println!("AFC Run Summary");
    println!("  run_id:           {}", scrub(&state.id));
    println!("  status:           {:?}", state.status);
    println!("  model:            {}", scrub(&state.model));
    if let Some(effort) = state.reasoning_effort {
        println!("  reasoning_effort: {effort}");
    }
    println!("  steps:            {}", state.steps);
    println!(
        "  channels:         charter={} protocol=present project_context={}",
        if state.channels.charter.is_some() {
            "present"
        } else {
            "server-resolved"
        },
        if state.channels.project_context.is_some() {
            "present"
        } else {
            "none"
        }
    );

    if let Some(c) = &state.charter_receipt {
        println!(
            "  charter:          {}@{} (sha256={}) [client-bundled]",
            scrub(&c.id),
            scrub(&c.revision),
            scrub(c.sha256.as_deref().unwrap_or("<none>"))
        );
    }

    if let Some(path) = persisted_path {
        println!("  snapshot:         {}", path.display());
    }

    for item in &state.items {
        if let TurnItem::ToolResult { call_id, output } = item
            && let Some(obs_text) = output.get("output").and_then(|v| v.as_str())
        {
            let compact = scrub(obs_text).trim().replace('\n', " | ");
            println!("  observation[{call_id}]: {compact}");
        }
    }

    if let Some(run_receipt) = &state.run_receipt {
        let settlement_lines = format_settlement_lines(run_receipt, &scrub);
        if !settlement_lines.is_empty() {
            println!("Settlement");
            for line in settlement_lines {
                println!("{line}");
            }
        }
    }

    if let Some(finish) = &state.finish {
        println!(
            "{}",
            if state.worktree.is_some() {
                "Worker proposal"
            } else {
                "Finish"
            }
        );
        println!("  summary:          {}", scrub(&finish.summary));
        println!("  verification:     {}", scrub(&finish.verification));
        if !finish.changed_files.is_empty() {
            let files: Vec<String> = finish.changed_files.iter().map(|f| scrub(f)).collect();
            println!("  changed_files:    {}", files.join(", "));
        }
    }

    if let Some(outcome) = &state.worktree {
        println!("Worktree");
        println!("  application:      {:?}", outcome.application);
        if let Some(paths) = &outcome.actual_paths {
            println!("  actual_paths:     {}", scrub(&paths.join(", ")));
        }
        if let Some(err) = &outcome.cleanup_error {
            println!("  cleanup failed:   {}", scrub(err));
        }
    }

    if state.error_code.is_some() || state.error.is_some() {
        println!("Error");
        if let Some(code) = &state.error_code {
            println!("  code:             {}", scrub(code));
        }
        if let Some(err) = &state.error {
            println!("  message:          {}", scrub(err));
        }
    }

    if !state.reviews.is_empty() {
        println!("Reviews ({})", state.reviews.len());
        for recorded in &state.reviews {
            println!(
                "  step {}: [{:?}] {} (advisory)",
                recorded.step,
                recorded.review.verdict,
                scrub(&recorded.review.reason)
            );
        }
    }
    println!("Receipts ({})", state.receipts.len());
    for receipt in &state.receipts {
        let charter_str = match &receipt.charter_receipt {
            Some(c) => format!(
                "{}@{} (sha256={})",
                scrub(&c.id),
                scrub(&c.revision),
                scrub(c.sha256.as_deref().unwrap_or("<none>"))
            ),
            None => "<none>".to_string(),
        };
        let usage_str = match &receipt.usage {
            Some(u) => format!("in={} out={}", u.input_tokens, u.output_tokens),
            None => "n/a".to_string(),
        };
        println!(
            "  step {}: model={} provider={} stop={:?} usage=[{}] charter={}",
            receipt.step,
            scrub(&receipt.model),
            scrub(receipt.provider.as_deref().unwrap_or("unknown")),
            receipt.stop_reason,
            usage_str,
            charter_str
        );
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Run {
            model,
            effort,
            cwd,
            yes,
            quiet,
            json,
            output_dir,
            trace_wire,
            read_only,
            allow_paths,
            worktree,
            board,
            agent_name,
            exec_cmd,
            sandbox,
            sandbox_provider,
            max_steps,
            max_tokens,
            max_budget_cents,
            charter,
            provider,
            runtime,
            no_effort,
            reviewer_provider,
            reviewer_model,
            reviewer_effort,
            reviewer_endpoint,
            max_output_tokens,
            timeout_secs,
            max_exec_timeout_secs,
            exec_endpoint,
            exec_teardown_endpoint,
            remote_cwd,
            retries,
            endpoint,
            session_id,
            run_id,
            brief_id,
            keychain_service,
            no_keychain,
            task,
        } => {
            let has_ws_key = std::env::var("WINDSTREAM_API_KEY")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            let has_gw_url = std::env::var("AFC_GATEWAY_URL")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            let env_provider = std::env::var("AFC_PROVIDER").ok();
            let env_model = std::env::var("AFC_MODEL").ok();
            let env_runtime = std::env::var("AFC_LOCAL_RUNTIME").ok();
            let (provider, wire_model, resolved_effort) = match resolve_model_spec_with_env(
                provider,
                model,
                effort,
                no_effort,
                env_provider,
                env_model,
                has_ws_key,
                has_gw_url,
                runtime,
                env_runtime.as_deref(),
            ) {
                Ok(selection) => selection,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let board_path = board.or_else(|| {
                std::env::var("AFC_BOARD")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            });
            let agent_name = agent_name.or_else(|| {
                std::env::var("AFC_AGENT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let endpoint = endpoint.or_else(|| {
                std::env::var("AFC_ENDPOINT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let session_id = session_id.or_else(|| {
                std::env::var("AFC_SESSION_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let run_id = run_id.or_else(|| {
                std::env::var("AFC_RUN_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let brief_id = brief_id.or_else(|| {
                std::env::var("AFC_BRIEF_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let remote_cwd = remote_cwd.or_else(|| {
                std::env::var("AFC_REMOTE_CWD")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let exec_endpoint = exec_endpoint.or_else(|| {
                std::env::var("AFC_EXEC_ENDPOINT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let exec_teardown_endpoint = exec_teardown_endpoint.or_else(|| {
                std::env::var("AFC_EXEC_TEARDOWN_ENDPOINT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let max_budget_cents = match max_budget_cents {
                Some(cents) => Some(cents),
                None => match std::env::var("AFC_MAX_BUDGET_CENTS")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => match raw.parse::<u32>().ok().filter(|&v| v >= 1) {
                        Some(cents) => Some(cents),
                        None => {
                            eprintln!(
                                "error: invalid AFC_MAX_BUDGET_CENTS value: must be an integer >= 1"
                            );
                            return ExitCode::FAILURE;
                        }
                    },
                    None => None,
                },
            };
            match run_live(
                provider,
                wire_model,
                resolved_effort,
                cwd,
                max_steps,
                max_output_tokens,
                timeout_secs,
                max_exec_timeout_secs,
                max_tokens,
                RunGuardAndBoardOpts {
                    read_only,
                    allow_paths,
                    worktree,
                    board_path,
                    agent_name,
                },
                ManagedSandboxOpts {
                    enabled: sandbox,
                    provider: sandbox_provider,
                },
                LeasePlumbingOpts {
                    max_budget_cents,
                    run_id,
                    brief_id,
                    remote_cwd,
                },
                exec_cmd,
                exec_endpoint,
                exec_teardown_endpoint,
                retries,
                endpoint,
                session_id,
                reviewer_provider,
                reviewer_model,
                reviewer_effort,
                reviewer_endpoint,
                charter,
                output_dir,
                trace_wire,
                keychain_service,
                no_keychain,
                yes,
                json,
                quiet,
                task,
            )
            .await
            {
                Ok(RunStatus::Completed) => Ok(()),
                // The terminal state was already printed in the requested format.
                Ok(_) => return ExitCode::FAILURE,
                Err(err) => Err(err),
            }
        }
        Commands::Board {
            board,
            for_agent,
            since,
            limit,
            json,
            quiet,
            action,
        } => run_board(board, for_agent, since, limit, json, quiet, action).await,
        Commands::Demo {
            output_dir,
            json,
            quiet,
        } => run_demo(output_dir, json, quiet).await,
        Commands::Inspect {
            run_file,
            json,
            quiet,
        } => run_inspect(run_file, json, quiet).await,
        Commands::Account {
            provider,
            endpoint,
            window,
            scope,
            recent,
            json,
            quiet,
            timeout_secs,
            keychain_service,
            no_keychain,
        } => {
            let endpoint = endpoint.or_else(|| {
                std::env::var("AFC_ENDPOINT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            run_account(
                provider,
                endpoint,
                window.into_account_window(),
                scope.map(AccountScopeArg::into_account_scope),
                recent,
                timeout_secs,
                keychain_service,
                no_keychain,
                json,
                quiet,
            )
            .await
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afc::{FinishPayload, PromptChannels, RunStatus};

    #[test]
    fn local_runtime_selection_preserves_models_and_rejects_conflicts() {
        use LocalRuntime::{LmStudio, Ollama};
        let resolve = |provider, model, runtime, default| {
            local_model(model, provider, None, true, runtime, default)
        };
        let local = Some(ProviderArg::Local(None));
        for (provider, slug, flag, default, expected, id) in [
            (
                None,
                "local/lmstudio/vendor/model-high",
                None,
                None,
                LmStudio,
                "vendor/model-high",
            ),
            (
                None,
                "local/ollama/model:32b",
                None,
                Some("lmstudio"),
                Ollama,
                "model:32b",
            ),
            (
                None,
                "LOCAL/Ollama/model:32b",
                None,
                None,
                Ollama,
                "model:32b",
            ),
            (
                local,
                "lmstudio/model-high",
                Some(Ollama),
                None,
                Ollama,
                "lmstudio/model-high",
            ),
            (
                None,
                "local/vendor/model",
                None,
                Some("ollama"),
                Ollama,
                "vendor/model",
            ),
            (local, "model", None, Some("ollama"), Ollama, "model"),
        ] {
            assert_eq!(
                resolve(provider, slug, flag, default).unwrap(),
                Some((expected, id.to_string()))
            );
        }
        assert!(resolve(local, "model", None, None).is_err());
        assert!(resolve(None, "local/ollama/model", Some(LmStudio), None).is_err());
        assert!(resolve(None, "local/ollama/", None, None).is_err());
        assert!(resolve(None, "local/model", None, Some("unknown")).is_err());
        assert!(resolve(None, "gemini-4-neon", Some(Ollama), None).is_err());
    }

    #[test]
    fn local_model_selection_preserves_ids_and_ignores_cloud_defaults() {
        for (provider, cli_model, env_provider, env_model) in [
            (None, Some("lmstudio/openai/local-coder-high"), None, None),
            (
                Some(ProviderArg::Local(Some(LocalRuntime::LmStudio))),
                Some("openai/local-coder-high"),
                None,
                None,
            ),
            (
                None,
                Some("openai/local-coder-high"),
                Some("lmstudio"),
                None,
            ),
            (
                None,
                None,
                Some("lmstudio"),
                Some("openai/local-coder-high"),
            ),
            (
                None,
                Some("lmstudio/openai/local-coder-high"),
                Some("gateway"),
                None,
            ),
        ] {
            let (p, m, effort) = resolve_model_spec(
                provider,
                cli_model.map(String::from),
                None,
                false,
                env_provider.map(String::from),
                env_model.map(String::from),
            )
            .unwrap();
            assert_eq!(p, ProviderArg::Local(Some(LocalRuntime::LmStudio)));
            assert_eq!(m, "openai/local-coder-high");
            assert_eq!(effort, None);
        }
        assert!(
            resolve_model_spec(
                Some(ProviderArg::Openai),
                Some("lmstudio/model".into()),
                None,
                false,
                None,
                None
            )
            .is_err()
        );
        assert!(
            resolve_model_spec(None, Some("lmstudio/".into()), None, false, None, None).is_err()
        );
        let (_, model, effort) = resolve_model_spec(
            None,
            Some("lmstudio/model-high".into()),
            Some(EffortArg::High),
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(model, "model-high");
        assert_eq!(effort, Some(ReasoningEffort::High));
    }
    #[test]
    fn resolve_model_spec_parses_agy_style_slugs_and_fails_closed() {
        // Bare provider-prefixed model defaults to Medium effort.
        let (p, m, e) = resolve_model_spec(
            None,
            Some("gemini-4-carbon".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gemini);
        assert_eq!(m, "gemini-4-carbon");
        assert_eq!(e, Some(ReasoningEffort::Medium));

        // `-xhigh`, `-high`, `-low`, `-medium`, `-none` suffixes extract effort cleanly
        // (`-xhigh` must match before `-high`).
        let (p, m, e) = resolve_model_spec(
            None,
            Some("gemini-4-neon-xhigh".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gemini);
        assert_eq!(m, "gemini-4-neon");
        assert_eq!(e, Some(ReasoningEffort::XHigh));

        let (p, m, e) = resolve_model_spec(
            None,
            Some("gemini-4-carbon-high".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gemini);
        assert_eq!(m, "gemini-4-carbon");
        assert_eq!(e, Some(ReasoningEffort::High));

        let (p, m, e) = resolve_model_spec(
            None,
            Some("gemini-4-hydrogen-low".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gemini);
        assert_eq!(m, "gemini-4-hydrogen");
        assert_eq!(e, Some(ReasoningEffort::Low));

        let (p, m, e) = resolve_model_spec(
            None,
            Some("claude-sonnet-5-5-none".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Anthropic);
        assert_eq!(m, "claude-sonnet-5-5");
        assert_eq!(e, None);

        let (p, m, e) = resolve_model_spec(
            None,
            Some("gpt-6-astra-high".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Openai);
        assert_eq!(m, "gpt-6-astra");
        assert_eq!(e, Some(ReasoningEffort::High));

        // Explicit `provider/model[-effort]` works for custom gateway model IDs.
        let (p, m, e) = resolve_model_spec(
            None,
            Some("openai/custom-router-v2-high".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Openai);
        assert_eq!(m, "custom-router-v2");
        assert_eq!(e, Some(ReasoningEffort::High));

        // Explicit `--effort` acts as lossless escape hatch for literal model names ending in `-high`.
        let (p, m, e) = resolve_model_spec(
            Some(ProviderArg::Openai),
            Some("literal-model-high".into()),
            Some(EffortArg::Low),
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Openai);
        assert_eq!(m, "literal-model-high");
        assert_eq!(e, Some(ReasoningEffort::Low));

        // Unknown bare model without provider fails closed (never guesses!).
        let err = resolve_model_spec(
            None,
            Some("custom-bare-model".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("cannot infer provider"), "{err}");

        // Conflicting --provider and provider/ prefix fails closed.
        let err = resolve_model_spec(
            Some(ProviderArg::Gemini),
            Some("openai/gpt-6-astra".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("conflicting provider"), "{err}");

        // Gateway mode preserves compound `<upstream>/<model>` rate-card IDs on the wire.
        let (p, m, e) = resolve_model_spec(
            Some(ProviderArg::Gateway),
            Some("openai/gpt-6.1-sol-high".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gateway);
        assert_eq!(m, "openai/gpt-6.1-sol");
        assert_eq!(e, Some(ReasoningEffort::High));

        let (p, m, e) = resolve_model_spec(
            None,
            Some("gateway/google/gemini-4-carbon-low".into()),
            None,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gateway);
        assert_eq!(m, "google/gemini-4-carbon");
        assert_eq!(e, Some(ReasoningEffort::Low));

        // WINDSTREAM_API_KEY auto-selects Windstream when --provider, AFC_PROVIDER, and AFC_GATEWAY_URL are unset.
        let (p, m, e) = resolve_model_spec_with_env(
            None,
            Some("openai/gpt-6.1-astra-high".into()),
            None,
            false,
            None,
            None,
            true,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Windstream);
        assert_eq!(m, "openai/gpt-6.1-astra");
        assert_eq!(e, Some(ReasoningEffort::High));

        // `@cf/*` model slugs work seamlessly under Windstream and Gateway.
        let (p, m, e) = resolve_model_spec_with_env(
            None,
            Some("@cf/meta/llama-3.3-70b-instruct-fp8-fast".into()),
            None,
            true,
            None,
            None,
            true,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Windstream);
        assert_eq!(m, "@cf/meta/llama-3.3-70b-instruct-fp8-fast");
        assert_eq!(e, None);

        // When AFC_GATEWAY_URL is set, generic Gateway takes precedence over WINDSTREAM_API_KEY auto-select.
        let (p, m, e) = resolve_model_spec_with_env(
            None,
            Some("anthropic/claude-sonnet-5-5-medium".into()),
            None,
            false,
            None,
            None,
            true,
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Gateway);
        assert_eq!(m, "anthropic/claude-sonnet-5-5");
        assert_eq!(e, Some(ReasoningEffort::Medium));

        // `--effort xhigh` and reviewer `--reviewer-effort xhigh` parse cleanly via Clap.
        let parsed_xhigh = Cli::try_parse_from([
            "afc",
            "run",
            "-m",
            "gpt-6-astra",
            "--effort",
            "xhigh",
            "--reviewer-provider",
            "openai",
            "--reviewer-model",
            "gpt-6-astra",
            "--reviewer-effort",
            "xhigh",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            parsed_xhigh.command,
            Commands::Run {
                effort: Some(EffortArg::XHigh),
                reviewer_effort: Some(EffortArg::XHigh),
                ..
            }
        ));

        // Explicit --provider openai overrides WINDSTREAM_API_KEY auto-selection.
        let (p, m, e) = resolve_model_spec_with_env(
            Some(ProviderArg::Openai),
            Some("gpt-6.1-sol-high".into()),
            None,
            false,
            None,
            None,
            true,
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(p, ProviderArg::Openai);
        assert_eq!(m, "gpt-6.1-sol");
        assert_eq!(e, Some(ReasoningEffort::High));
    }

    #[test]
    fn build_provider_client_wires_gateway_adapter_and_enforces_https_or_localhost() {
        let redactor = SecretRedactor::with_secrets(["gw-secret-token"]);

        // Missing endpoint fails closed.
        let err = match build_provider_client(
            ProviderArg::Gateway,
            "openai/gpt-6.1-sol",
            "gw-secret-token",
            Duration::from_secs(30),
            None,
            Some("session-abc-123"),
            CharterAuthorityMode::ServerResolved,
            None,
            0,
            &redactor,
            true,
            None,
        ) {
            Ok(_) => panic!("expected missing endpoint error"),
            Err(e) => e,
        };
        assert!(
            err.contains("--provider gateway requires --endpoint"),
            "{err}"
        );

        // Remote plain HTTP is rejected by EndpointPolicy::explicit_https_or_localhost.
        let err = match build_provider_client(
            ProviderArg::Gateway,
            "openai/gpt-6.1-sol",
            "gw-secret-token",
            Duration::from_secs(30),
            Some("http://gateway.example.test/v1/turns".into()),
            Some("session-abc-123"),
            CharterAuthorityMode::ServerResolved,
            None,
            0,
            &redactor,
            true,
            None,
        ) {
            Ok(_) => panic!("expected plain HTTP rejection"),
            Err(e) => e,
        };
        assert!(
            err.contains("invalid gateway endpoint configuration"),
            "{err}"
        );

        // Remote HTTPS and loopback HTTP succeed.
        assert!(
            build_provider_client(
                ProviderArg::Gateway,
                "openai/gpt-6.1-sol",
                "gw-secret-token",
                Duration::from_secs(30),
                Some("https://gateway.example.test/v1/turns".into()),
                Some("session-abc-123"),
                CharterAuthorityMode::ServerResolved,
                Some(4096),
                2,
                &redactor,
                true,
                None,
            )
            .is_ok()
        );
        assert!(
            build_provider_client(
                ProviderArg::Gateway,
                "google/gemini-4-carbon",
                "gw-secret-token",
                Duration::from_secs(30),
                Some("http://127.0.0.1:8787/v1/turns".into()),
                None,
                CharterAuthorityMode::ServerResolved,
                None,
                0,
                &redactor,
                true,
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn max_exec_timeout_cli_bounds() {
        for (value, expected) in [("0", None), ("1", Some(1)), ("300", Some(300))] {
            let parsed = Cli::try_parse_from([
                "afc",
                "run",
                "-m",
                "gpt-6-astra",
                "--max-exec-timeout-secs",
                value,
                "task",
            ]);
            match expected {
                None => assert!(parsed.is_err()),
                Some(seconds) => assert!(
                    matches!(parsed.unwrap().command, Commands::Run { max_exec_timeout_secs, .. } if max_exec_timeout_secs == seconds)
                ),
            }
        }
        let parsed = Cli::try_parse_from(["afc", "run", "-m", "gpt-6-astra", "task"]).unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Run {
                max_exec_timeout_secs: 1800,
                retries: 2,
                ..
            }
        ));
    }

    #[test]
    fn format_quiet_summary_redacts_secrets_and_collapses_crlf() {
        let secret = "synth_quiet_secret_value_778899";
        let redactor = SecretRedactor::with_secrets([secret]);
        let state = RunState {
            version: 1,
            id: "run-1".to_string(),
            cwd: ".".to_string(),
            model: "test-model".to_string(),
            reasoning_effort: None,
            charter_receipt: None,
            status: RunStatus::Completed,
            steps: 1,
            channels: PromptChannels::without_charter("protocol", None),
            items: Vec::new(),
            receipts: Vec::new(),
            reviews: Vec::new(),
            finish: Some(FinishPayload {
                summary: format!("updated token={secret}\r\nsecond line"),
                verification: format!("checked {secret}\nok"),
                changed_files: vec![format!("src/{secret}.rs")],
            }),
            error_code: None,
            error: None,
            worktree: None,
            run_receipt: None,
        };

        let formatted = format_quiet_summary(&state, Some(&redactor));
        let lines: Vec<&str> = formatted.lines().collect();
        assert_eq!(lines.len(), 3, "{formatted}");
        assert!(!formatted.contains(secret), "secret leaked: {formatted}");
        assert_eq!(lines[0], "summary:  updated token=[REDACTED] second line");
        assert_eq!(lines[1], "verified: checked [REDACTED] ok");
        assert_eq!(lines[2], "files:    src/[REDACTED].rs");
    }

    #[test]
    fn exec_delegation_and_guard_cli_conflicts() {
        let with_guards = Cli::try_parse_from([
            "afc",
            "run",
            "-m",
            "gemini-4-hydrogen-low",
            "--worktree",
            "--allow-path",
            "crates/afc-core/**",
            "--board",
            ".afc/board.jsonl",
            "--as",
            "worker-1",
            "--max-tokens",
            "100000",
            "-yq",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            with_guards.command,
            Commands::Run {
                worktree: true,
                yes: true,
                quiet: true,
                max_tokens: Some(100000),
                ..
            }
        ));

        // --read-only conflicts with --allow-path.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "-m",
                "gemini-4-hydrogen",
                "--read-only",
                "--allow-path",
                "src/**",
                "task",
            ])
            .is_err()
        );

        // --worktree conflicts with --exec-cmd and --exec-endpoint.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "-m",
                "gemini-4-hydrogen",
                "--worktree",
                "--exec-cmd",
                "docker exec -i devbox /bin/bash -c",
                "task",
            ])
            .is_err()
        );

        // --read-only and --allow-path conflict fail-closed with remote --exec-endpoint.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "-m",
                "gemini-4-hydrogen",
                "--read-only",
                "--exec-endpoint",
                "https://exec.example.test/v1/exec",
                "task",
            ])
            .is_err()
        );

        // --sandbox and --sandbox-provider parse cleanly and conflict with local guards/exec wrappers.
        let with_sandbox = Cli::try_parse_from([
            "afc",
            "run",
            "-m",
            "openai/gpt-6.1-astra-high",
            "--sandbox",
            "--sandbox-provider",
            "smolmachines",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            with_sandbox.command,
            Commands::Run {
                sandbox: true,
                sandbox_provider: Some(ref p),
                ..
            } if p == "smolmachines"
        ));

        for conflicting in ["--worktree", "--read-only"] {
            assert!(
                Cli::try_parse_from([
                    "afc",
                    "run",
                    "-m",
                    "openai/gpt-6.1-astra",
                    "--sandbox",
                    conflicting,
                    "task",
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn default_admission_and_settlement_ux_omits_hold_and_fee_clutter() {
        use afc::MeteredAmount;

        let lease = AdmittedRunLease {
            run_id: "airun_scale_01".to_string(),
            run_token: "ws_run_synthetic".to_string(),
            session_id: "sess-1".to_string(),
            turns_endpoint: "https://example.test/v1/turns".to_string(),
            complete_endpoint: "https://example.test/v1/runs/airun_scale_01/complete".to_string(),
            charter_receipt: None,
            reserved: Some(MeteredAmount {
                units: "600000".to_string(),
                usd: "$0.50".to_string(),
            }),
            surcharge: Some(MeteredAmount {
                units: "3000".to_string(),
                usd: "$0.0025".to_string(),
            }),
            price_version: Some("v1".to_string()),
            account_readiness: Some("funded".to_string()),
        };

        assert_eq!(
            format_run_lease_admission_notice(&lease, "google/gemini-4-hydrogen", false),
            "[run] airun_scale_01 · google/gemini-4-hydrogen"
        );
        assert_eq!(
            format_run_lease_admission_notice(&lease, "google/gemini-4-hydrogen", true),
            "[run] airun_scale_01 · google/gemini-4-hydrogen · budget $0.50"
        );

        let model_only_receipt = serde_json::json!({
            "state": "completed",
            "receipt_sha256": "ee7d8463a91c4f0e8842b1d7c63a5f9012c4e8b7d6a5f4e3c2b1a09988776655",
            "total_settled": { "units": "8278", "usd": "$0.0069" },
            "line_items": {
                "model": { "turns": 2, "total": { "units": "8278", "usd": "$0.0069" } },
                "execution": { "leases": 0, "total": { "units": "0", "usd": "$0.0000" } }
            },
            "signature": { "alg": "Ed25519", "sig": "c2ln" }
        });
        let lines = format_settlement_lines(&model_only_receipt, &|s| s.to_string());
        assert_eq!(
            lines,
            vec![
                "  settled:          $0.0069 (Ed25519 signed)",
                "  model:            $0.0069 (2 turns)",
                "  run_receipt:      ee7d8463a91c4f0e8842b1d7c63a5f9012c4e8b7d6a5f4e3c2b1a09988776655",
            ]
        );
    }
}
