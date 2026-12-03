# AFC (`afc`) — Always Factory Coding

**AFC** is a headless coding harness inspired by Wind Stream's `wind-code` harness, designed primarily to run in a sandboxed, autonomous environment in contrast to the many interactive coding harnesses like Agy, Codex, and Claude Code.

AFC's Apache-2.0, library-first Rust workspace provides a bounded `code` functional space (`exec` + structured `finish`), a deployable Charter SDK with SHA-256 provenance receipts and 3-channel prompt separation, and provider-neutral Model & Gateway Turn IR adapters.

See [RFC 0001: v0.1.0 Architecture](context/rfcs/0001-v0.1.0-architecture.md) and [RFC 0002: Execution Boundaries & Sandbox-Agnostic Delegation](context/rfcs/0002-execution-boundaries.md) for the design specifications.

## Key Capabilities

- **Bounded `code` functional space (`afc-core`)**: Exposes only `exec` and structured `finish { summary, verification, changed_files? }` inside the coding space, sitting alongside MCP and domain tools rather than wrapping every tool surface in unbounded shell execution.
- **Honest non-sandbox `exec` boundary**: Runs workspace-scoped commands with environment allowlisting, active-secret redaction, hard timeouts, and explicit approval/advisory-review hooks. `ShellExecutor` is **not** an OS sandbox in v0.1.0; plug in a container or sandboxed `CommandExecutor` when host isolation is required.
- **Deployable Charter SDK (`afc-charter`)**: Decouples organizational charters from OSS core via `CharterSpec`, `CharterProvider`, deterministic SHA-256 provenance receipts over canonical resolved charter text, bounded ancestor `AGENTS.md` loading (64 KiB cap, no sibling scan), 3-channel prompt composition (preventing charter duplication), and an advisory-only `CommandReviewer` seam.
- **Provider-neutral Turn IR & Gateway (`afc-adapters`)**: Canonical `TurnRequest`/`TurnResponse`/`TurnItem` IR with opaque reasoning passthrough (`OpaqueReasoning`), explicit fail-closed `ReasoningEffort`, `FixtureAdapter`, `OpenAiResponsesAdapter`, `GeminiGenerateContentAdapter`, generic `GatewayAdapter`, and framework-independent `TurnHandler<A, C, M, U>`.

## Workspace Layout

```text
afc/
├── Cargo.toml                         # Workspace root (Edition 2024, Apache-2.0)
├── rust-toolchain.toml                # Pinned Rust toolchain (1.100.1)
├── context/rfcs/
│   └── 0001-v0.1.0-architecture.md    # v0.1.0 architecture RFC
├── crates/
│   ├── afc-core/                      # Turn IR, bounded code loop, exec+finish, PromptApprovalGate, redaction, durable store
│   ├── afc-charter/                   # CharterSpec, SHA-256 receipts, 3-channel composer, AGENTS.md loader
│   ├── afc-adapters/                  # FixtureAdapter, OpenAI Responses, Gemini generateContent, GatewayAdapter, TurnHandler
│   └── afc/                           # Public facade crate + reference `afc` CLI (`demo`, `inspect`, `run`)
└── examples/
    └── charter-deployment/            # Neutral example of external charter injection without forking
```

## Quickstart (Offline-Safe)

`rust-toolchain.toml` pins Rust `1.100.1`. In offline environments where the local `stable` toolchain is already at `1.100.1`, invoke Cargo with `+stable` and `--offline`:

```bash
# Format check
cargo +stable fmt --all -- --check

# Lint (warnings denied)
cargo +stable clippy --workspace --all-targets --offline -- -D warnings

# Run the full offline test suite (zero live network/model calls)
cargo +stable test --workspace --offline
```

### Offline Demo, Inspect & Deployment Example

All tests, `afc demo`, `afc inspect`, and `charter-deployment` run 100% offline with zero live network or model calls:

```bash
# Run the offline fixture code-space smoke demo (exec + redaction + structured finish)
cargo +stable run -p afc --offline -- demo

# Inspect a saved run snapshot or event file
cargo +stable run -p afc --offline -- inspect <path-to-run-file>

# Run the neutral external charter deployment example
cargo +stable run -p charter-deployment --offline
```

### Live Inference (`afc run`)

Live model calls happen **only** when explicitly invoked via `afc run` with `--provider <openai|gemini|anthropic>` and `--model <MODEL>` (no silent provider fallback or model substitution):

```bash
# OpenAI Responses adapter (reads OPENAI_API_KEY from environment)
export OPENAI_API_KEY="sk-..."
afc run --provider openai --model gpt-5.2 -C /path/to/repo "Inspect tests and report status"

# Gemini generateContent adapter (reads GEMINI_API_KEY, falling back to GOOGLE_API_KEY;
# authenticates strictly via x-goog-api-key header, never URL query params)
export GEMINI_API_KEY="..."
afc run --provider gemini --model gemini-2.5-pro -C /path/to/repo "Inspect tests and report status"
```

Key `afc run` options and security defaults:

- **Credentials (env-first, read-only macOS Keychain fallback, auto-redacted)**: There is intentionally no `--api-key` CLI flag. Credentials resolve in order:
  1. Environment variables: `OPENAI_API_KEY` (`openai`), or `GEMINI_API_KEY` then `GOOGLE_API_KEY` (`gemini`).
  2. On macOS (unless `--no-keychain` is passed), read-only Keychain lookup via `/usr/bin/security find-generic-password` using the default service `afc` (override with `--keychain-service <SERVICE>`) and account `openai-api-key` or `gemini-api-key`:
     ```bash
     # Store keys once in macOS Keychain under the neutral `afc` service
     security add-generic-password -U -s afc -a openai-api-key -w
     security add-generic-password -U -s afc -a gemini-api-key -w
     ```
  Pass `--no-keychain` in CI or scripts to restrict resolution strictly to environment variables. Any resolved secret is automatically registered with `SecretRedactor` so it is scrubbed from prompts, command observations, CLI summaries, and persisted run artifacts.
- **Interactive approval (fail-closed by default)**: By default, `afc run` uses `PromptApprovalGate::stdio()` (`[Y/n/a]`) before every `exec` command: pressing Enter or `y`/`yes` approves the command, `a`/`all`/`always` approves it and all remaining commands for the current run, and `n`/`no`, unexpected input, EOF, or non-TTY stdin declines immediately without hanging. Pass `--yes` only when you explicitly want non-interactive auto-approval.
- **Env fallbacks**: when omitted, `--provider` and `--model` fall back to `AFC_PROVIDER` (`openai`, `gemini`, or `anthropic`; trimmed, case-insensitive) and `AFC_MODEL` (trimmed, non-empty). Explicit flags always take precedence. Unknown values or a missing provider/model fail closed; no default is ever substituted. Anthropic credentials use `ANTHROPIC_API_KEY`.
- **Quiet mode**: `-q` / `--quiet` (conflicts with `--json`, available on `run`, `demo`, and `inspect`) suppresses live progress and prints strictly three secret-redacted lines for terminal run states: `summary:`, `verified:`, `files:` (or `status:`, `error:`, `steps:` when a run ends without finish; setup/transport errors report to `stderr` with a non-zero exit code). Interactive approval still prompts on `afc run -q` unless `--yes` is passed.
- **Live step progress**: During interactive `afc run`, concise `SecretRedactor`-scrubbed step progress streams to `stderr` (omitted when `--json` is passed so output stays pure JSON).
- **Reasoning effort (fail-closed) & request timeout**: `--effort <low|medium|high>` defaults to `medium`; pass `--no-effort` to omit it. Adapters return `AfcError::UnsupportedReasoningEffort` rather than silently ignoring an unsupported effort setting. Use `--timeout-secs <SECONDS>` (default `120`, must be `>= 1`) to allow longer HTTP timeouts for deep reasoning turns.
- **Opt-in transport retries**: `--retries <N>` (u32, default `0`) retries only explicitly retryable transport errors from model queries, never tool dispatch or `exec` commands. Backoff starts at 1 second, doubles per retry, and is capped at 30 seconds per delay. At most `1 + N` query attempts are made. Retry progress is secret-redacted on `stderr` and suppressed under `--json`. Authentication, model/effort/protocol errors and cancellation are never retried.
- **Additional flags**: `-C, --cwd <PATH>` (default `.`), `--max-steps <N>` (default `20`), `--max-output-tokens <N>`, `--endpoint <URL>` (validated by provider `EndpointPolicy`), `--charter <PATH>` (optional JSON `CharterSpec`), `--output-dir <PATH>`, `--keychain-service <SERVICE>` (default `afc`), `--no-keychain`, `--timeout-secs <SECONDS>` (default `120`), and `--json`.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

### Independent cross-provider advisory command review

Optionally audit each proposed shell command with a separate model, even from a
different provider:

```bash
afc run --provider openai --model PRIMARY_MODEL \
  --reviewer-provider gemini --reviewer-model AUDITOR_MODEL \
  --reviewer-effort high --no-keychain 'Inspect and test this workspace'
```

Set provider credentials in `OPENAI_API_KEY` and/or `GEMINI_API_KEY`
(`GOOGLE_API_KEY` fallback). The reviewer uses the same env-first, read-only macOS
Keychain lookup (`--keychain-service`, `--no-keychain`); there is no reviewer API
key flag. Both credentials are registered for secret redaction immediately.

The auditor receives only the active canonical charter (including id/revision),
user task, workspace cwd and proposed command: never the primary conversation,
project instructions or opaque reasoning trace. OpenAI uses Responses with
`store: false` and Bearer header auth; Gemini uses `generateContent` with header-only
`x-goog-api-key` auth. Both require a structured allow/caution/block verdict and
model confirmation. Unsupported configured effort fails closed.

`--reviewer-provider` and `--reviewer-model` must be supplied together.
`--reviewer-effort` defaults to primary `--effort` (or omitted under `--no-effort`);
`--reviewer-endpoint` optionally overrides the provider-policy-validated endpoint.
Both optional flags require the provider/model pair. `--timeout-secs` and
`--retries` also apply to the auditor (default zero retries; transient transport
errors only, bounded 1–30 second backoff).

Reviews are **strictly advisory**: even `allow` cannot bypass the approval gate,
and `block` never silently suppresses an explicitly approved command. Unavailable
or malformed auditors produce a redacted `caution`, not an implicit allow or a
failed run. Verdicts and reasons appear in the approval prompt, live stderr and
persisted `RunState.reviews`, including under `--yes`. `--json` silences progress
and retry notices, not review recording. `afc run` and `afc inspect` show a
`Reviews (N)` section when reviews exist. `ModelCommandReviewer` is also exported
from `afc-adapters` and `afc`, implements the existing charter/core reviewer seams,
and supports injectable `HttpTransport`, retry sleeper and redacted observer for
fully offline testing.

### Anthropic Messages API

Use an explicit Anthropic model with an environment credential or read-only macOS
Keychain fallback (default service `afc`):

```bash
security add-generic-password -U -s afc -a anthropic-api-key -w
afc run --provider anthropic --model claude-sonnet-4-5 --effort high "Run tests and fix failures"
# Alternatively, set ANTHROPIC_API_KEY in your environment; it takes precedence.
# --no-keychain disables Keychain lookup; --keychain-service selects another service.
```

Independent advisory review can use a different provider from the coding model:

```bash
afc run --provider openai --model gpt-5-codex \
  --reviewer-provider anthropic --reviewer-model claude-sonnet-4-5 "Review and test changes"
```

Anthropic requests use `/v1/messages`, `x-api-key`, and version `2023-06-01`.
Charter, protocol, and project instructions remain separate system blocks.
Extended thinking uses `tool_choice: auto` (forced tool choice is incompatible
with thinking); AFC still rejects text-only turns and requires bounded `exec` or
`finish` calls. Without reasoning effort (`--no-effort`), tool choice is `any`.
Only Anthropic-scoped signed thinking blocks are replayed to Anthropic.
Reviews remain advisory and never grant execution authority. No live API calls
are made by tests or default demo commands.
