mod credentials;
mod progress;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use afc::{
    AlwaysApprove, ApprovalGate, CharterAuthorityMode, CharterReceiptRef, CharterSpec,
    CodeSpaceRunner, CommandExecutor, DEFAULT_MAX_PARALLEL_WORKERS, DEFAULT_TEARDOWN_TIMEOUT,
    EndpointPolicy, EventSink, ExecGateway, ExecGatewayConfig, FixtureAdapter, FixtureTurn,
    GeminiConfig, GeminiGenerateContentAdapter, JsonRunStore, ModelClient, ModelCommandReviewer,
    ModelReviewerConfig, NoopEventSink, OpenAiConfig, OpenAiResponsesAdapter, PromptApprovalGate,
    ReasoningEffort, RetryModelClient, RetryPolicy, ReviewerProvider, RunControl, RunState,
    ScoutTarget, SecretRedactor, ShellExecutor, ShellExecutorConfig, SwarmReceipt,
    SwarmSpaceRunner, TurnItem, WrapperExecutor, WrapperExecutorConfig, split_shell_words,
    teardown_executor, validate_gemini_model_name,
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
    about = "Always Factory Coding (AFC) reference CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProviderArg {
    /// OpenAI Responses API (OPENAI_API_KEY env var, or read-only macOS Keychain fallback)
    Openai,
    /// Google Gemini generateContent API (GEMINI_API_KEY/GOOGLE_API_KEY env var, or macOS Keychain fallback)
    Gemini,
    /// Anthropic Messages API (ANTHROPIC_API_KEY or macOS Keychain)
    Anthropic,
}

impl From<ProviderArg> for CredentialProvider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Anthropic => Self::Anthropic,
            ProviderArg::Openai => Self::Openai,
            ProviderArg::Gemini => Self::Gemini,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum EffortArg {
    Low,
    Medium,
    High,
}

impl From<EffortArg> for ReasoningEffort {
    fn from(value: EffortArg) -> Self {
        match value {
            EffortArg::Low => Self::Low,
            EffortArg::Medium => Self::Medium,
            EffortArg::High => Self::High,
        }
    }
}

// Clap stores the run configuration inline; no long-lived enum instances.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
enum Commands {
    /// Run a live bounded `code` space task against an explicit OpenAI, Gemini, or Anthropic model.
    ///
    /// Credentials are resolved env-first (`OPENAI_API_KEY` for `openai`, `GEMINI_API_KEY`
    /// then `GOOGLE_API_KEY` for `gemini`, `ANTHROPIC_API_KEY` for `anthropic`) with an optional read-only macOS Keychain fallback
    /// (service `afc` by default; disable with `--no-keychain`). Active credentials are
    /// automatically registered with secret redaction. Commands require interactive approval
    /// unless `--yes` is passed. `--provider`/`--model` fall back to the `AFC_PROVIDER`/`AFC_MODEL`
    /// environment variables when omitted (explicit flags always win; no default is substituted).
    Run {
        /// Explicit model provider (`openai`, `gemini`, or `anthropic`; falls back to `AFC_PROVIDER`; no silent default).
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
        /// Explicit model identifier (falls back to `AFC_MODEL`; never silently substituted).
        #[arg(long)]
        model: Option<String>,
        /// Explicit reasoning effort level (defaults to `medium`; use `--no-effort` to omit).
        #[arg(long, value_enum, default_value_t = EffortArg::Medium, conflicts_with = "no_effort")]
        effort: EffortArg,
        /// Omit `reasoning_effort` from outbound model requests.
        #[arg(long)]
        no_effort: bool,
        /// Independent advisory auditor provider (never grants execution authority).
        #[arg(long, value_enum, requires = "reviewer_model")]
        reviewer_provider: Option<ProviderArg>,
        /// Explicit advisory auditor model.
        #[arg(long, requires = "reviewer_provider")]
        reviewer_model: Option<String>,
        /// Auditor effort; inherits primary effort when omitted.
        #[arg(long, value_enum, requires_all = ["reviewer_provider", "reviewer_model"])]
        reviewer_effort: Option<EffortArg>,
        /// Auditor endpoint override validated by provider policy.
        #[arg(long, requires_all = ["reviewer_provider", "reviewer_model"])]
        reviewer_endpoint: Option<String>,
        /// Workspace directory rooted for command execution and ancestor `AGENTS.md` discovery.
        #[arg(short = 'C', long, default_value = ".")]
        cwd: PathBuf,
        /// Maximum number of agent turns before stopping.
        #[arg(long, default_value_t = 20)]
        max_steps: u32,
        /// Optional maximum output token limit per model turn.
        #[arg(long)]
        max_output_tokens: Option<u32>,
        /// Per-turn HTTP request timeout in seconds (must be >= 1).
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_secs: u64,
        /// Operator ceiling for model-requested exec timeouts in seconds (>= 1).
        #[arg(long, default_value_t = 1800, value_parser = clap::value_parser!(u64).range(1..))]
        max_exec_timeout_secs: u64,
        /// Optional aggregate total token ceiling across all turns/workers (>= 1).
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_total_tokens: Option<u64>,
        /// Enable the 4-phase bounded Swarm orchestrator (RFC 0003: scouts -> plan -> parallel worktree slices -> integration).
        #[arg(
            long,
            conflicts_with_all = ["exec_cmd", "exec_endpoint", "exec_teardown_endpoint"]
        )]
        swarm: bool,
        /// Optional worker model provider for Swarm scouts and parallel slice builders (defaults to lead `--provider`).
        #[arg(long, value_enum, requires = "swarm")]
        worker_provider: Option<ProviderArg>,
        /// Optional worker model identifier for Swarm scouts and parallel slice builders (defaults to lead `--model`).
        #[arg(long, requires = "swarm")]
        worker_model: Option<String>,
        /// Maximum concurrent Swarm workers (1..=16).
        #[arg(long, default_value_t = DEFAULT_MAX_PARALLEL_WORKERS as u16, requires = "swarm", value_parser = clap::value_parser!(u16).range(1..=16))]
        max_workers: u16,
        /// Target path hints for Phase 1 read-only Swarm scouts (repeatable).
        #[arg(long = "scout-path", requires = "swarm")]
        scout_paths: Vec<String>,
        /// Delegate each approved command to a sandbox CLI wrapper (argv-split, no extra host shell),
        /// e.g. `"docker exec -i devbox /bin/bash -c"`.
        #[arg(long, conflicts_with = "exec_endpoint")]
        exec_cmd: Option<String>,
        /// Delegate each approved command to a remote `afc.exec.v1` HTTP endpoint
        /// (reads optional bearer token from `AFC_EXEC_TOKEN`).
        #[arg(long, conflicts_with = "exec_cmd")]
        exec_endpoint: Option<String>,
        /// Optional idempotent teardown endpoint (`POST`) invoked on exit or abort when using `--exec-endpoint`.
        #[arg(long, requires = "exec_endpoint")]
        exec_teardown_endpoint: Option<String>,
        /// Additional query attempts for retryable transport errors only (1s backoff, capped at 30s).
        #[arg(long, default_value_t = 0)]
        retries: u32,
        /// Optional endpoint override (validated strictly by the provider's EndpointPolicy).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional JSON `CharterSpec` file path; defaults to a neutral OSS charter permitting `--model`.
        #[arg(long)]
        charter: Option<PathBuf>,
        /// Optional directory where the durable JSON run snapshot and JSONL event log are saved.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// macOS Keychain service name used when env vars are unset (read-only lookup).
        #[arg(long, default_value = DEFAULT_KEYCHAIN_SERVICE)]
        keychain_service: String,
        /// Disable macOS Keychain credential fallback (require environment variables only).
        #[arg(long)]
        no_keychain: bool,
        /// Auto-approve proposed shell commands (skips interactive terminal approval prompt).
        #[arg(long)]
        yes: bool,
        /// Emit machine-readable JSON output instead of human-readable text.
        #[arg(long)]
        json: bool,
        /// Suppress live progress; print only a strict 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
        /// Task prompt for the bounded `code` space agent.
        task: String,
    },
    /// Run a complete 100% offline fixture `code` space demo in a temporary directory.
    ///
    /// Executes a real shell command in a temp workspace, redacts a synthetic secret,
    /// calls structured `finish`, and prints the summary and receipts (zero live model calls).
    Demo {
        /// Optional directory where the durable JSON run snapshot and JSONL event log are saved.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Emit machine-readable JSON output instead of human-readable text.
        #[arg(long)]
        json: bool,
        /// Print only a strict 3-line summary.
        #[arg(short = 'q', long, conflicts_with = "json")]
        quiet: bool,
    },
    /// Inspect a persisted AFC `RunState` JSON snapshot file.
    Inspect {
        /// Path to the persisted `<run_id>.json` snapshot file.
        run_file: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Print only a strict 3-line summary.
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
    max_output_tokens: Option<u32>,
    retries: u32,
    redactor: &SecretRedactor,
    quiet_or_json: bool,
) -> Result<Arc<dyn ModelClient>, String> {
    let base: Arc<dyn ModelClient> = match provider {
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

fn print_swarm_summary(receipt: &SwarmReceipt, redactor: Option<&SecretRedactor>) {
    let scrub = |text: &str| match redactor {
        Some(r) => r.redact(text),
        None => text.to_string(),
    };
    println!("AFC Swarm Summary");
    println!("  status:        {:?}", receipt.status);
    println!("  lead_model:    {}", receipt.lead_model);
    println!("  worker_model:  {}", receipt.worker_model);
    println!("  scouts:        {}", receipt.scout_reports.len());
    println!("  slices:        {}", receipt.slice_outcomes.len());
    println!(
        "  total_tokens:  {} (in={} out={})",
        receipt.total_usage.effective_total(),
        receipt.total_usage.input_tokens,
        receipt.total_usage.output_tokens
    );
    if let Some(integration) = &receipt.integration_run
        && let Some(finish) = &integration.finish
    {
        println!("  summary:       {}", scrub(&finish.summary));
        println!("  verification:  {}", scrub(&finish.verification));
    }
}

fn format_swarm_quiet_summary(receipt: &SwarmReceipt, redactor: Option<&SecretRedactor>) -> String {
    let line = |text: &str| -> String {
        let scrubbed = match redactor {
            Some(r) => r.redact(text),
            None => text.to_string(),
        };
        scrubbed
            .replace("\r\n", " ")
            .replace(['\n', '\r'], " ")
            .trim()
            .to_string()
    };
    let (summary, verified) = receipt
        .integration_run
        .as_ref()
        .and_then(|r| r.finish.as_ref())
        .map(|f| (line(&f.summary), line(&f.verification)))
        .unwrap_or_else(|| (format!("{:?}", receipt.status), "none".to_string()));
    format!(
        "summary:  {summary}\nverified: {verified}\nswarm:    scouts={} slices={} tokens={}",
        receipt.scout_reports.len(),
        receipt.slice_outcomes.len(),
        receipt.total_usage.effective_total()
    )
}

struct SwarmCliOptions {
    enabled: bool,
    worker_provider: Option<ProviderArg>,
    worker_model: Option<String>,
    max_workers: usize,
    scout_paths: Vec<String>,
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
    max_total_tokens: Option<u64>,
    swarm_opts: SwarmCliOptions,
    exec_cmd: Option<String>,
    exec_endpoint: Option<String>,
    exec_teardown_endpoint: Option<String>,
    retries: u32,
    endpoint: Option<String>,
    reviewer_provider: Option<ProviderArg>,
    reviewer_model: Option<String>,
    reviewer_effort: Option<EffortArg>,
    reviewer_endpoint: Option<String>,
    charter_path: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    keychain_service: String,
    no_keychain: bool,
    yes: bool,
    json_output: bool,
    quiet: bool,
    task: String,
) -> Result<(), String> {
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("--model must be a non-empty model identifier".to_string());
    }
    if task.trim().is_empty() {
        return Err("task prompt must be non-empty".to_string());
    }
    if !cwd.is_dir() {
        return Err(format!(
            "workspace directory '{}' does not exist or is not a directory",
            cwd.display()
        ));
    }

    let cred_options = CredentialOptions {
        keychain_service,
        use_keychain: !no_keychain,
    };
    let resolved_cred = resolve_provider_credential(provider.into(), &cred_options)?;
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
    let mut charter = load_charter(charter_path.as_deref(), &model)?;
    if !charter.permits_model(&model) {
        return Err(format!(
            "model '{model}' is not permitted by charter '{}' revision '{}'",
            charter.id, charter.revision
        ));
    }

    if swarm_opts.enabled {
        let worker_provider = swarm_opts.worker_provider.unwrap_or(provider);
        let worker_model = swarm_opts
            .worker_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(&model)
            .to_string();
        if charter_path.is_none() && !charter.permits_model(&worker_model) {
            charter.allowed_models.push(worker_model.clone());
        }
        if !charter.permits_model(&worker_model) {
            return Err(format!(
                "worker model '{worker_model}' is not permitted by charter '{}' revision '{}'",
                charter.id, charter.revision
            ));
        }

        let timeout = Duration::from_secs(timeout_secs);
        let lead_client = build_provider_client(
            provider,
            &model,
            &api_key,
            timeout,
            endpoint.clone(),
            max_output_tokens,
            retries,
            &redactor,
            json_output || quiet,
        )?;

        let worker_api_key = if worker_provider == provider {
            api_key.clone()
        } else {
            let wc = resolve_provider_credential(worker_provider.into(), &cred_options)?;
            redactor.register_secret(wc.secret.clone());
            wc.secret
        };
        let worker_client = build_provider_client(
            worker_provider,
            &worker_model,
            &worker_api_key,
            timeout,
            None,
            max_output_tokens,
            retries,
            &redactor,
            json_output || quiet,
        )?;

        let approval: Arc<dyn ApprovalGate> = if yes {
            Arc::new(AlwaysApprove)
        } else {
            Arc::new(PromptApprovalGate::stdio().with_redactor(redactor.clone()))
        };
        let scout_targets: Vec<ScoutTarget> = swarm_opts
            .scout_paths
            .into_iter()
            .enumerate()
            .map(|(i, path)| {
                ScoutTarget::new(
                    format!("scout-{}", i + 1),
                    path,
                    "Inspect files, boundaries, and risks relevant to the task.",
                )
            })
            .collect();

        let control = RunControl::new();
        let mut swarm_runner = SwarmSpaceRunner::new(
            &cwd,
            &model,
            &worker_model,
            lead_client,
            worker_client,
            approval,
        )
        .with_redactor(redactor.clone())
        .with_max_exec_timeout(Duration::from_secs(max_exec_timeout_secs))
        .with_scout_targets(scout_targets)
        .with_max_parallel_workers(swarm_opts.max_workers)
        .with_slice_max_steps(max_steps)
        .with_reasoning_effort(effort)
        .with_control(control.clone());

        if let (Some(rev_provider), Some(rev_model)) = (reviewer_provider, reviewer_model) {
            let rev_model = rev_model.trim().to_string();
            if rev_model.is_empty() {
                return Err("--reviewer-model must be non-empty".to_string());
            }
            if charter_path.is_none() && !charter.permits_model(&rev_model) {
                charter.allowed_models.push(rev_model.clone());
            }
            if !charter.permits_model(&rev_model) {
                return Err(format!(
                    "reviewer model '{rev_model}' is not permitted by charter '{}' revision '{}'",
                    charter.id, charter.revision
                ));
            }
            let rev_api_key = if rev_provider == provider {
                api_key.clone()
            } else {
                let rc = resolve_provider_credential(rev_provider.into(), &cred_options)?;
                redactor.register_secret(rc.secret.clone());
                rc.secret
            };
            let rev_client = build_provider_client(
                rev_provider,
                &rev_model,
                &rev_api_key,
                timeout,
                reviewer_endpoint,
                max_output_tokens,
                retries,
                &redactor,
                json_output || quiet,
            )?;
            swarm_runner = swarm_runner.with_reviewer(rev_model, rev_client);
        }

        swarm_runner = swarm_runner.with_charter(charter, CharterAuthorityMode::ClientBundled);

        if let Some(tokens) = max_output_tokens {
            swarm_runner = swarm_runner.with_max_output_tokens(tokens);
        }
        if let Some(max_total) = max_total_tokens {
            swarm_runner = swarm_runner.with_max_total_tokens(max_total);
        }
        if let Some(dir) = output_dir {
            std::fs::create_dir_all(&dir)
                .map_err(|err| format!("failed to create output dir {}: {err}", dir.display()))?;
            swarm_runner = swarm_runner
                .with_store(Arc::new(JsonRunStore::with_redactor(dir, redactor.clone())));
        }

        let receipt = tokio::select! {
            res = swarm_runner.run(task) => res,
            sig = wait_for_termination_signal() => {
                control.cancel();
                eprintln!("error: afc swarm cancelled by {sig}");
                let code = if sig == "SIGTERM" { 143 } else { 130 };
                std::process::exit(code);
            }
        }
        .map_err(|err| format!("afc swarm failed: {}", redactor.redact(&err.to_string())))?;

        if json_output {
            let out = serde_json::to_string_pretty(&receipt)
                .map_err(|err| format!("failed to serialize swarm receipt: {err}"))?;
            println!("{}", redactor.redact(&out));
        } else if quiet {
            println!("{}", format_swarm_quiet_summary(&receipt, Some(&redactor)));
        } else {
            print_swarm_summary(&receipt, Some(&redactor));
        }
        return Ok(());
    }

    let reviewer = if let (Some(provider), Some(model)) = (reviewer_provider, reviewer_model) {
        let credential = resolve_provider_credential(provider.into(), &cred_options)?;
        redactor.register_secret(credential.secret.clone());
        let provider = match provider {
            ProviderArg::Anthropic => ReviewerProvider::Anthropic,
            ProviderArg::Openai => ReviewerProvider::Openai,
            ProviderArg::Gemini => ReviewerProvider::Gemini,
        };
        let mut config = ModelReviewerConfig::new(provider, model, credential.secret);
        config.effort = reviewer_effort.map(Into::into).or(effort);
        config.timeout = Duration::from_secs(timeout_secs);
        config.retries = RetryPolicy::new(retries);
        if let Some(endpoint) = reviewer_endpoint {
            config.endpoint = endpoint;
        }
        let reviewer = ModelCommandReviewer::new(
            config,
            charter.clone(),
            cwd.to_string_lossy(),
            redactor.clone(),
        )
        .map_err(|e| {
            format!(
                "invalid reviewer configuration: {}",
                redactor.redact(&e.to_string())
            )
        })?;
        let reviewer = if json_output || quiet {
            reviewer
        } else {
            reviewer.with_observer(|line| eprintln!("{line}"))
        };
        Some(Arc::new(reviewer))
    } else {
        None
    };

    let timeout = Duration::from_secs(timeout_secs);
    let model_client: Arc<dyn ModelClient> = match provider {
        ProviderArg::Anthropic => {
            let mut cfg = afc::AnthropicConfig::new(&api_key).with_timeout(timeout);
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
            let mut cfg = OpenAiConfig::new(&api_key).with_timeout(timeout);
            if let Some(ep) = endpoint {
                cfg = cfg.with_endpoint(ep);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            let adapter = OpenAiResponsesAdapter::new(cfg)
                .map_err(|err| format!("invalid OpenAI adapter configuration: {err}"))?;
            Arc::new(adapter)
        }
        ProviderArg::Gemini => {
            validate_gemini_model_name(&model)
                .map_err(|err| format!("invalid Gemini model name: {err}"))?;
            let mut cfg = GeminiConfig::new(&api_key).with_timeout(timeout);
            if let Some(ep) = endpoint {
                cfg = cfg.with_endpoint(ep);
            }
            if let Some(tokens) = max_output_tokens {
                cfg = cfg.with_default_max_output_tokens(tokens);
            }
            let adapter = GeminiGenerateContentAdapter::new(cfg)
                .map_err(|err| format!("invalid Gemini adapter configuration: {err}"))?;
            // Validate concrete model endpoint up front so invalid URLs fail closed before run start.
            adapter
                .endpoint_for_model(&model)
                .map_err(|err| format!("invalid Gemini endpoint configuration: {err}"))?;
            Arc::new(adapter)
        }
    };

    let model_client: Arc<dyn ModelClient> = if retries > 0 {
        let mut client = RetryModelClient::new(model_client, RetryPolicy::new(retries));
        if !json_output && !quiet {
            client = client.with_observer(redactor.clone(), |line| eprintln!("{line}"));
        }
        Arc::new(client)
    } else {
        model_client
    };

    let approval: Arc<dyn ApprovalGate> = if yes {
        Arc::new(AlwaysApprove)
    } else {
        Arc::new(PromptApprovalGate::stdio().with_redactor(redactor.clone()))
    };

    let event_sink: Arc<dyn EventSink> = if json_output || quiet {
        Arc::new(NoopEventSink)
    } else {
        Arc::new(ProgressSink::stderr(&model, effort, redactor.clone()))
    };

    let persisted_store = if let Some(dir) = &output_dir {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create output dir {}: {err}", dir.display()))?;
        Some(Arc::new(JsonRunStore::with_redactor(dir, redactor.clone())))
    } else {
        None
    };

    let max_exec_timeout = Duration::from_secs(max_exec_timeout_secs);
    let executor: Arc<dyn CommandExecutor> = if let Some(cmd_str) = exec_cmd {
        let argv = split_shell_words(&cmd_str)
            .map_err(|err| format!("invalid --exec-cmd: {}", redactor.redact(&err.to_string())))?;
        let wrapper = WrapperExecutor::new(
            WrapperExecutorConfig::new(argv, &cwd)
                .with_max_timeout(max_exec_timeout)
                .with_redactor(redactor.clone()),
        )
        .map_err(|err| format!("invalid --exec-cmd: {}", redactor.redact(&err.to_string())))?;
        Arc::new(wrapper)
    } else if let Some(ep) = exec_endpoint {
        let mut urls: Vec<&str> = vec![ep.as_str()];
        if let Some(teardown_ep) = &exec_teardown_endpoint {
            urls.push(teardown_ep.as_str());
        }
        let policy = EndpointPolicy::explicit_https_or_localhost(urls).map_err(|err| {
            format!(
                "invalid --exec-endpoint configuration: {}",
                redactor.redact(&err.to_string())
            )
        })?;
        let mut cfg = ExecGatewayConfig::new(ep, policy, cwd.to_string_lossy().into_owned())
            .with_max_timeout(max_exec_timeout)
            .with_redactor(redactor.clone());
        if let Some(token) = exec_token {
            cfg = cfg.with_bearer_token(token);
        }
        if let Some(teardown_ep) = exec_teardown_endpoint {
            cfg = cfg.with_teardown_post(teardown_ep);
        }
        let gateway = ExecGateway::new(cfg).map_err(|err| {
            format!(
                "invalid --exec-endpoint configuration: {}",
                redactor.redact(&err.to_string())
            )
        })?;
        Arc::new(gateway)
    } else {
        Arc::new(ShellExecutor::new(
            ShellExecutorConfig::new(&cwd)
                .with_max_timeout(max_exec_timeout)
                .with_redactor(redactor.clone()),
        ))
    };

    let control = RunControl::new();
    let mut runner = CodeSpaceRunner::new(&cwd, &model, model_client, approval)
        .with_executor(executor.clone())
        .with_max_exec_timeout(max_exec_timeout)
        .with_charter(charter, CharterAuthorityMode::ClientBundled)
        .with_redactor(redactor.clone())
        .with_event_sink(event_sink)
        .with_max_steps(max_steps)
        .with_control(control.clone());

    if let Some(reviewer) = reviewer {
        runner = runner.with_reviewer(reviewer);
    }
    if let Some(tokens) = max_output_tokens {
        runner = runner.with_max_output_tokens(tokens);
    }
    if let Some(eff) = effort {
        runner = runner.with_reasoning_effort(eff);
    }
    if let Some(max_total) = max_total_tokens {
        runner = runner.with_max_total_tokens(max_total);
    }
    if let Some(store) = &persisted_store {
        runner = runner.with_store(store.clone());
    }

    let run_result = tokio::select! {
        res = runner.run(task) => res,
        sig = wait_for_termination_signal() => {
            control.cancel();
            match teardown_executor(executor.as_ref(), DEFAULT_TEARDOWN_TIMEOUT).await {
                Ok(()) => eprintln!("error: afc run cancelled by {sig}"),
                Err(teardown_err) => eprintln!(
                    "error: afc run cancelled by {sig} (teardown failed: {})",
                    redactor.redact(&teardown_err.to_string())
                ),
            }
            // Exit immediately after confirmed teardown so any blocked interactive stdin
            // reader thread cannot prevent Tokio runtime shutdown on SIGINT/SIGTERM.
            let code = if sig == "SIGTERM" { 143 } else { 130 };
            std::process::exit(code);
        }
    };
    let state = run_result
        .map_err(|err| format!("afc run failed: {}", redactor.redact(&err.to_string())))?;

    if json_output {
        let out = serde_json::to_string_pretty(&state)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        println!("{}", redactor.redact(&out));
    } else if quiet {
        print_quiet_summary(&state, Some(&redactor));
    } else {
        print_run_summary(
            &state,
            persisted_store.map(|store| store.snapshot_path(&state.id)),
            Some(&redactor),
        );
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

    // Seed an ancestor AGENTS.md so the 3-channel prompt loads project instructions.
    std::fs::write(
        ws_path.join("AGENTS.md"),
        "# Demo Workspace Instructions\nVerify every created file before finishing.\n",
    )
    .map_err(|err| format!("failed to seed AGENTS.md: {err}"))?;

    // Register a synthetic secret value for active-secret redaction proof and place it
    // in a temporary fixture file so the command never embeds the raw secret in its text.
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

    // Verify secret never leaked into persisted state or observations.
    let serialized = serde_json::to_string(&state).unwrap_or_default();
    if serialized.contains(fake_secret) {
        return Err("redaction invariant violated: synthetic secret appeared in RunState".into());
    }

    if json_output {
        let out = serde_json::to_string_pretty(&state)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        println!("{}", redactor.redact(&out));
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
    let state = JsonRunStore::load_snapshot_from_path(&run_file)
        .await
        .map_err(|err| format!("failed to load run snapshot {}: {err}", run_file.display()))?;

    if json_output {
        let out = serde_json::to_string_pretty(&state)
            .map_err(|err| format!("failed to serialize run state: {err}"))?;
        println!("{out}");
    } else if quiet {
        print_quiet_summary(&state, None);
    } else {
        print_run_summary(&state, Some(run_file), None);
    }

    Ok(())
}

fn format_quiet_summary(state: &RunState, redactor: Option<&SecretRedactor>) -> String {
    // Redact first, then collapse CRLF/LF/CR line breaks to single spaces so each field stays on one line.
    let line = |text: &str| -> String {
        let scrubbed = match redactor {
            Some(r) => r.redact(text),
            None => text.to_string(),
        };
        scrubbed
            .replace("\r\n", " ")
            .replace(['\n', '\r'], " ")
            .trim()
            .to_string()
    };
    if let Some(finish) = &state.finish {
        let files = if finish.changed_files.is_empty() {
            "none".to_string()
        } else {
            finish
                .changed_files
                .iter()
                .map(|f| line(f))
                .collect::<Vec<_>>()
                .join(", ")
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
        format!(
            "status: {:?}\nerror:  {error}\nsteps:  {}",
            state.status, state.steps
        )
    }
}

fn print_quiet_summary(state: &RunState, redactor: Option<&SecretRedactor>) {
    println!("{}", format_quiet_summary(state, redactor));
}

const VALID_PROVIDERS: &str = "openai, gemini, anthropic";

fn resolve_provider_model(
    provider: Option<ProviderArg>,
    model: Option<String>,
    env_provider: Option<String>,
    env_model: Option<String>,
) -> Result<(ProviderArg, String), String> {
    let provider = match provider {
        Some(p) => p,
        None => {
            let raw = env_provider.ok_or_else(|| {
                format!(
                    "no provider specified: pass --provider or set AFC_PROVIDER (valid: {VALID_PROVIDERS})"
                )
            })?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "openai" => ProviderArg::Openai,
                "gemini" => ProviderArg::Gemini,
                "anthropic" => ProviderArg::Anthropic,
                _ => {
                    return Err(format!(
                        "invalid AFC_PROVIDER value: valid providers are {VALID_PROVIDERS}"
                    ));
                }
            }
        }
    };
    let model = match model {
        Some(m) => m,
        None => {
            let raw = env_model.map(|m| m.trim().to_string()).unwrap_or_default();
            if raw.is_empty() {
                return Err("no model specified: pass --model or set AFC_MODEL".to_string());
            }
            raw
        }
    };
    Ok((provider, model))
}

fn print_run_summary(
    state: &RunState,
    persisted_path: Option<PathBuf>,
    redactor: Option<&SecretRedactor>,
) {
    let scrub = |text: &str| match redactor {
        Some(r) => r.redact(text),
        None => text.to_string(),
    };

    println!("AFC Run Summary");
    println!("  run_id:           {}", state.id);
    println!("  status:           {:?}", state.status);
    println!("  model:            {}", state.model);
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
            c.id,
            c.revision,
            c.sha256.as_deref().unwrap_or("<none>")
        );
    }

    if let Some(path) = persisted_path {
        println!("  snapshot:         {}", path.display());
    }

    // Show redacted tool observations if present.
    for item in &state.items {
        if let TurnItem::ToolResult { call_id, output } = item
            && let Some(obs_text) = output.get("output").and_then(|v| v.as_str())
        {
            let compact = scrub(obs_text).trim().replace('\n', " | ");
            println!("  observation[{call_id}]: {compact}");
        }
    }

    if let Some(finish) = &state.finish {
        println!("Finish");
        println!("  summary:          {}", scrub(&finish.summary));
        println!("  verification:     {}", scrub(&finish.verification));
        if !finish.changed_files.is_empty() {
            let files: Vec<String> = finish.changed_files.iter().map(|f| scrub(f)).collect();
            println!("  changed_files:    {}", files.join(", "));
        }
    }

    if let Some(err) = &state.error {
        println!("Error");
        println!("  message:          {}", scrub(err));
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
                c.id,
                c.revision,
                c.sha256.as_deref().unwrap_or("<none>")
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
            receipt.model,
            receipt.provider.as_deref().unwrap_or("unknown"),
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
            provider,
            model,
            effort,
            no_effort,
            reviewer_provider,
            reviewer_model,
            reviewer_effort,
            reviewer_endpoint,
            cwd,
            max_steps,
            max_output_tokens,
            timeout_secs,
            max_exec_timeout_secs,
            max_total_tokens,
            swarm,
            worker_provider,
            worker_model,
            max_workers,
            scout_paths,
            exec_cmd,
            exec_endpoint,
            exec_teardown_endpoint,
            retries,
            endpoint,
            charter,
            output_dir,
            keychain_service,
            no_keychain,
            yes,
            json,
            quiet,
            task,
        } => {
            let (provider, model) = match resolve_provider_model(
                provider,
                model,
                std::env::var("AFC_PROVIDER").ok(),
                std::env::var("AFC_MODEL").ok(),
            ) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let resolved_effort = if no_effort { None } else { Some(effort.into()) };
            run_live(
                provider,
                model,
                resolved_effort,
                cwd,
                max_steps,
                max_output_tokens,
                timeout_secs,
                max_exec_timeout_secs,
                max_total_tokens,
                SwarmCliOptions {
                    enabled: swarm,
                    worker_provider,
                    worker_model,
                    max_workers: usize::from(max_workers),
                    scout_paths,
                },
                exec_cmd,
                exec_endpoint,
                exec_teardown_endpoint,
                retries,
                endpoint,
                reviewer_provider,
                reviewer_model,
                reviewer_effort,
                reviewer_endpoint,
                charter,
                output_dir,
                keychain_service,
                no_keychain,
                yes,
                json,
                quiet,
                task,
            )
            .await
        }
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
    fn max_exec_timeout_cli_bounds() {
        for (value, expected) in [("0", None), ("1", Some(1)), ("300", Some(300))] {
            let parsed = Cli::try_parse_from([
                "afc",
                "run",
                "--provider",
                "openai",
                "--model",
                "test",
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
        let parsed = Cli::try_parse_from([
            "afc",
            "run",
            "--provider",
            "openai",
            "--model",
            "test",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Run {
                max_exec_timeout_secs: 1800,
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
            error: None,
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
    fn exec_delegation_cli_flags_and_conflicts() {
        let with_cmd = Cli::try_parse_from([
            "afc",
            "run",
            "--provider",
            "openai",
            "--model",
            "test",
            "--exec-cmd",
            "docker exec -i devbox /bin/bash -c",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            with_cmd.command,
            Commands::Run {
                exec_cmd: Some(_),
                exec_endpoint: None,
                exec_teardown_endpoint: None,
                ..
            }
        ));

        let with_ep = Cli::try_parse_from([
            "afc",
            "run",
            "--provider",
            "openai",
            "--model",
            "test",
            "--exec-endpoint",
            "https://exec.example.test/v1/exec",
            "--exec-teardown-endpoint",
            "https://exec.example.test/v1/teardown",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            with_ep.command,
            Commands::Run {
                exec_cmd: None,
                exec_endpoint: Some(_),
                exec_teardown_endpoint: Some(_),
                ..
            }
        ));

        // --exec-cmd and --exec-endpoint conflict.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "--provider",
                "openai",
                "--model",
                "test",
                "--exec-cmd",
                "docker exec -i devbox /bin/bash -c",
                "--exec-endpoint",
                "http://127.0.0.1:9000/exec",
                "task",
            ])
            .is_err()
        );

        // --exec-teardown-endpoint requires --exec-endpoint.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "--provider",
                "openai",
                "--model",
                "test",
                "--exec-teardown-endpoint",
                "http://127.0.0.1:9000/teardown",
                "task",
            ])
            .is_err()
        );
    }

    #[test]
    fn swarm_cli_flags_and_conflicts() {
        // --max-total-tokens works on single-agent runs without --swarm.
        let single = Cli::try_parse_from([
            "afc",
            "run",
            "--provider",
            "gemini",
            "--model",
            "gemini-4-neon",
            "--max-total-tokens",
            "50000",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            single.command,
            Commands::Run {
                swarm: false,
                max_total_tokens: Some(50000),
                ..
            }
        ));

        // --swarm accepts trimmed high-signal flags.
        let sw = Cli::try_parse_from([
            "afc",
            "run",
            "--provider",
            "gemini",
            "--model",
            "gemini-4-neon",
            "--swarm",
            "--worker-model",
            "gemini-4-hydrogen",
            "--max-workers",
            "3",
            "--scout-path",
            "crates/a",
            "--scout-path",
            "crates/b",
            "--max-total-tokens",
            "250000",
            "task",
        ])
        .unwrap();
        assert!(matches!(
            sw.command,
            Commands::Run {
                swarm: true,
                max_workers: 3,
                max_total_tokens: Some(250000),
                ..
            }
        ));

        // --swarm conflicts fail-closed with --exec-cmd and --exec-endpoint.
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "--provider",
                "gemini",
                "--model",
                "gemini-4-neon",
                "--swarm",
                "--exec-cmd",
                "docker exec -i devbox /bin/bash -c",
                "task",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "afc",
                "run",
                "--provider",
                "gemini",
                "--model",
                "gemini-4-neon",
                "--swarm",
                "--exec-endpoint",
                "http://127.0.0.1:9000/exec",
                "task",
            ])
            .is_err()
        );
    }
}
