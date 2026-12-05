# AFC (`afc`) — Always Factory Coding

**AFC** is a headless coding harness inspired by Wind Stream's `wind-code` harness, designed primarily to run in sandboxed, autonomous environments—in contrast to interactive coding harnesses like Agy, Codex, and Claude Code.

The model gets a bounded `code` space with only two tools: **`exec`** (shell commands) and **`finish`** (`summary`, `verification`, `changed_files`). Plain text replies are rejected. Drop a single zero-dependency binary into any container or worktree, hand it a task, and get back a verified, secret-redacted report—no runtime to install, no chatty transcript to parse.

---

## Give This to Your Agent

Paste this block into an `AGENTS.md` or hand it directly to another agent to delegate coding tasks or independent code reviews to `afc`:

````markdown
## Using `afc` (Always Factory Coding)

Use `afc` to delegate bounded coding tasks or read-only cross-provider code reviews from a clean git worktree or sandbox:

- **Silent coding run (3-line summary on stdout)**:
  ```bash
  afc run \
    --provider openai --model <MODEL> --effort medium --retries 2 \
    -C /path/to/worktree --output-dir /tmp/afc-runs --yes -q \
    "<clear task, owned files, and exact verification commands>"
  ```
  `afc -q` suppresses step progress and prints strictly 3 redacted lines:
  `summary:`, `verified:`, and `files:` (or `status:`, `error:`, `steps:` if unfinished).

- **Read-only cross-provider code review** (use a different provider than the author):
  ```bash
  afc run \
    --provider gemini --model <AUDITOR_MODEL> --effort medium --retries 2 \
    -C /path/to/worktree --yes \
    "Review git diff origin/main...HEAD. Do not modify any files. Report scope, actionable findings, and a merge recommendation in finish. Confirm git status --short is clean."
  ```

- **Rules**:
  - Pass `--yes` only inside an isolated worktree, container, or sandbox (`afc`'s built-in `ShellExecutor` is **not** an OS sandbox). Without `--yes`, `afc` prompts `[Y/n/a]` before every command and fails closed on non-TTY stdin.
  - Explicit `--provider` and `--model` flags always override `AFC_PROVIDER` / `AFC_MODEL`. Never pass API keys as CLI flags; use env vars (`OPENAI_API_KEY`, `GEMINI_API_KEY`/`GOOGLE_API_KEY`, `ANTHROPIC_API_KEY`) or macOS Keychain (`--no-keychain` in CI).
  - Use `--output-dir <DIR>` to persist durable `<run_id>.json` snapshots and JSONL event logs, and `afc inspect <file> -q` to summarize any saved run later.
````

---

## Install & Try Offline in 10 Seconds

Requires Rust (`rust-toolchain.toml` pins `1.100.1`):

```bash
# Build and install the `afc` binary
cargo +stable install --path crates/afc
```

Run the 100% offline fixture smoke test (real shell execution in a temp workspace, active-secret redaction, structured `finish`, zero network calls):

```bash
afc demo -q
```

Output:

```text
summary:  Created artifact.txt in the temporary workspace and confirmed secret redaction.
verified: Executed shell command creating artifact.txt, verified its contents ('hello from afc'), and confirmed active secret output was redacted.
files:    artifact.txt
```

Drop `-q` to inspect the full run summary, charter SHA-256 receipt, observations, and per-step token receipts:

```bash
afc demo
```

---

## Concrete Examples

### 1. Do the task and report what changed in 3 lines (`-q`)

Set optional defaults once (or pass `--provider` and `--model` explicitly on every call—flags always take precedence):

```bash
export AFC_PROVIDER=openai
export AFC_MODEL=gpt-6.1-sol
export OPENAI_API_KEY="sk-..."

afc run --yes -q -C ./my-repo \
  "Fix the off-by-one bug in src/parser.rs, add a regression test, and run cargo test."
```

Stdout (nothing else printed while running; exit code `0` on completion):

```text
summary:  Fixed off-by-one slice bound in src/parser.rs and added parser_trailing_byte_regression test.
verified: cargo test passed (42 passed, 0 failed).
files:    src/parser.rs, tests/parser_tests.rs
```

> **Note:** Interactive approval (`[Y/n/a]`) still prompts under `-q` unless `--yes` is passed. Pre-run configuration or transport errors still report to `stderr` with a non-zero exit code.

### 2. Cross-provider read-only code review

Have a model from a different provider review a branch diff before merge:

```bash
afc run \
  --provider gemini --model gemini-4-carbon \
  --effort medium --retries 2 \
  -C /path/to/pr-worktree \
  --output-dir /tmp/afc-reviews \
  "Inspect git diff origin/main...HEAD. Do not edit any files. Check for bugs, security/redaction issues, and test gaps. Verify git status --short is empty and report findings + Approve/Request changes in finish."
```

Because `afc` runs interactively by default (without `--yes`), you can approve read-only `git diff` / `sed` commands one by one—or run with `--yes` inside a read-only container/sandbox.

### 3. Live advisory auditing on every `exec` command

Audit every proposed shell command with an independent model from another provider before execution:

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --reviewer-provider gemini --reviewer-model gemini-4-neon \
  --reviewer-effort low \
  --retries 2 \
  -C ./my-repo \
  "Refactor retry backoff and run the test suite"
```

During execution, each command gets an independent verdict surfaced in the approval prompt, live `stderr`, and persisted `RunState.reviews`:

```text
[step 1] review: [Allow] Command runs cargo test inside the assigned workspace without modifying external state. (advisory)
```

- The auditor sees **only** the active canonical charter (`id`/`revision`), task, `cwd`, and proposed command—never the primary conversation, `AGENTS.md`, or primary reasoning traces.
- Reviews are **strictly advisory**: `Allow` never bypasses `PromptApprovalGate`, and unavailable or malformed auditors degrade safely to a redacted `Caution`.
- Any combination of `openai`, `gemini`, and `anthropic` works for primary and reviewer.

### 4. Machine-readable JSON & durable run inspection

Emit pure redacted JSON on `stdout` (silencing `stderr` progress) and save durable `<run_id>.json` + `<run_id>.events.jsonl` artifacts:

```bash
afc run \
  --provider anthropic --model claude-sonnet-5-5 \
  --effort medium --retries 2 \
  --output-dir .afc-runs --yes --json \
  "Add --version flag tests and verify with cargo test" \
  | jq '.finish'
```

Inspect any saved snapshot later in full, JSON, or 3-line quiet format:

```bash
afc inspect .afc-runs/<run_id>.json
afc inspect .afc-runs/<run_id>.json -q
afc inspect .afc-runs/<run_id>.json --json
```

### 5. Delegate `exec` into a container or remote sandbox (keys stay on host)

Keep model API keys, charter authority, approval prompts, and logs strictly on your host while running every approved command inside an external sandbox via `--exec-cmd` (`WrapperExecutor`, argv-split with zero host shell evaluation):

```bash
# Docker container
afc run --provider openai --model gpt-6-astra \
  --exec-cmd "docker exec -i devbox /bin/bash -c" \
  "Fix the failing unit test and run cargo test"

# Bubblewrap or sandbox CLI that preserves argv boundaries
afc run --provider gemini --model gemini-4-carbon \
  --exec-cmd "bwrap --ro-bind /usr /usr --bind . /work --chdir /work /bin/bash -c" \
  "Run the integration suite and report failures"
```

> **Note:** `--exec-cmd` appends the raw command as a single final argv argument without invoking a host shell. Wrappers must preserve that argument boundary—tools like OpenSSH join remote arguments with spaces into a remote shell command, so SSH delegation requires a small quoting wrapper script (e.g., `printf '%q'` or `sh -c`) rather than raw `ssh host -- /bin/bash -c`.

For headless controllers talking to a remote execution service speaking `afc.exec.v1` (such as a sandbox router bridge), pass `--exec-endpoint` (with optional `--exec-teardown-endpoint` and header-only `AFC_EXEC_TOKEN`):

```bash
export AFC_EXEC_TOKEN="sandbox-session-token"

afc run --provider openai --model gpt-6.1-sol --yes -q \
  --exec-endpoint "https://sandbox.example.com/v1/exec" \
  --exec-teardown-endpoint "https://sandbox.example.com/v1/sessions/s1/teardown" \
  "Run the test suite and fix regressions"
```

`afc` invokes `CommandExecutor::teardown()` under a bounded timeout on every exit path—normal `finish`, step limit, approval denial, errors, and `SIGINT`/`SIGTERM`.

---

## Cookbook

Ready-to-run multi-model and operational recipes live in [`cookbook/`](cookbook/README.md):

- [**The Chainsaw & The Lead**](cookbook/chainsaw-and-lead.md) — pair `gemini-4-neon` (aggressive simplifier), `claude-fable-5-2` (Lead Architect), and `gpt-6-astra` (builder) in a single `afc` pipeline.
- [**The Builder & The Polisher**](cookbook/builder-and-polisher.md) — build a complete, tested v1 with `gpt-6-astra` or `claude-sonnet-5-5`, then hand it to `gemini-4-neon` to polish performance, UI, and copy.
- [**Cross-Provider Adversarial Code Review**](cookbook/cross-provider-code-review.md) — run a read-only reviewer on a different provider that executes real reproducers against `git diff` before merge.
- [**Recursive Self-Improvement (RSI)**](cookbook/recursive-self-improvement.md) — observe a real fault, fix it in an isolated worktree with `afc`, cross-provider review, and ship.
- [**Fuzzer + Coverage + AI**](cookbook/fuzzer-coverage-ai.md) — run coverage-guided fuzzing loops where `afc` reads uncovered branches, crafts targeted seeds, and turns crashes into regression tests and fixes.
- [**Zero-Plaintext Credentials with Varlock**](cookbook/varlock-secrets.md) — pair [Varlock](https://varlock.dev/)’s AI-safe `.env.schema` with `afc --no-keychain` so keys never sit on disk or enter `exec`.

---

## Providers & Credentials

There is intentionally **no `--api-key` CLI flag**. Credentials resolve **env-first**, with an optional read-only macOS Keychain fallback (default service `afc`; disable in CI/scripts with `--no-keychain`). Resolved secrets are automatically registered with `SecretRedactor` before any prompt, command, log, or snapshot is emitted.

| Provider (`--provider`) | Environment Variable(s) | macOS Keychain Account (`-s afc`) | Wire Auth |
|---|---|---|---|
| `openai` | `OPENAI_API_KEY` | `openai-api-key` | `Authorization: Bearer` (Responses API, `store: false`) |
| `gemini` | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` | `gemini-api-key` | `x-goog-api-key` header (never URL query params) |
| `anthropic` | `ANTHROPIC_API_KEY` | `anthropic-api-key` | `x-api-key` + `anthropic-version: 2023-06-01` (`/v1/messages`) |

Store keys once in macOS Keychain (prompts interactively without putting secrets in shell history or argv):

```bash
security add-generic-password -U -s afc -a openai-api-key -w
security add-generic-password -U -s afc -a gemini-api-key -w
security add-generic-password -U -s afc -a anthropic-api-key -w
```

Use `--keychain-service <SERVICE>` to read from a different Keychain service, or `--no-keychain` to require environment variables only.

**Optional `AFC_PROVIDER` / `AFC_MODEL` fallbacks:** When `--provider` or `--model` is omitted on `afc run`, `afc` falls back to `AFC_PROVIDER` (`openai`, `gemini`, or `anthropic`, case-insensitive) and `AFC_MODEL`. Explicit CLI flags always win. Missing, blank, or invalid values fail closed without echoing raw invalid `AFC_PROVIDER` contents or substituting a default.

---

## Security & Execution Boundaries

- **Honest non-sandbox boundary & sandbox delegation**: `ShellExecutor` scopes `cwd`, allowlists environment variables, redacts active secrets, enforces timeouts, and enforces approval/review hooks—it is **not** an OS or container sandbox. For real isolation, run `afc` inside a container/microVM, delegate commands via `--exec-cmd` (`WrapperExecutor`, argv-only with zero host shell evaluation), or target a remote `afc.exec.v1` service via `--exec-endpoint` (`ExecGateway`) with automatic `teardown()` on exit and `SIGINT`/`SIGTERM`. See [RFC 0002: Execution Boundaries & Sandbox-Agnostic Delegation](context/rfcs/0002-execution-boundaries.md).
- **Fail-closed approval by default**: `afc run` uses `PromptApprovalGate::stdio()` (`[Y/n/a]`) before every `exec` command: Enter/`y`/`yes` approves one command, `a`/`all`/`always` approves remaining commands in the current run, and `n`/`no`, unexpected input, EOF, or non-TTY stdin declines immediately without hanging. Pass `--yes` only when you explicitly want non-interactive auto-approval.
- **Fail-closed models, effort, and endpoints**: No silent provider fallback or model substitution. `--effort <low|medium|high>` (default `medium`; `--no-effort` to omit) fails closed with `AfcError::UnsupportedReasoningEffort` if unsupported. `--endpoint` and `--reviewer-endpoint` are strictly validated by provider `EndpointPolicy`.
- **Transport-only retries**: `--retries <N>` (default `0`) retries only transient model-query transport errors with bounded exponential backoff (`1s`–`30s`). Tool calls and `exec` commands are never retried; auth, protocol, model, effort, and cancellation errors fail fast.
- **Anthropic thinking & replay**: Claude 4.6+ / 5.x models use `thinking: { type: "adaptive" }` + `output_config.effort`, while legacy 3.x–4.5 models use `thinking: { type: "enabled", budget_tokens }` (with `tool_choice: auto` under thinking and `any` under `--no-effort`). Only Anthropic-scoped signed thinking blocks are replayed to Anthropic.

---

## CLI Reference

### `afc run [OPTIONS] <TASK>`

| Flag | Default | Description |
|---|---|---|
| `--provider <openai\|gemini\|anthropic>` | `AFC_PROVIDER` | Explicit model provider (flags override env; no silent default) |
| `--model <MODEL>` | `AFC_MODEL` | Explicit model ID (never silently substituted) |
| `--effort <low\|medium\|high>` | `medium` | Reasoning effort (fail-closed; conflicts with `--no-effort`) |
| `--no-effort` | `false` | Omit reasoning effort from outbound requests |
| `-q, --quiet` | `false` | Silence progress; print strictly 3 redacted lines (conflicts with `--json`) |
| `--json` | `false` | Emit redacted `RunState` JSON on `stdout` (silences `stderr` progress) |
| `--yes` | `false` | Auto-approve `exec` commands (skips `[Y/n/a]` prompt) |
| `-C, --cwd <DIR>` | `.` | Workspace root for command execution and ancestor `AGENTS.md` loading |
| `--max-steps <N>` | `20` | Maximum agent turns before stopping |
| `--max-output-tokens <N>` | unset | Optional per-turn output token limit |
| `--max-exec-timeout-secs <SECONDS>` | `1800` | Operator ceiling for model-requested `exec.timeout_secs` (`>= 1`); omitted/null requests use the default 60-second command timeout |
| `--exec-cmd <CMD>` | unset | Delegate `exec` to a sandbox CLI wrapper (argv-split, no extra host shell; conflicts with `--exec-endpoint`) |
| `--exec-endpoint <URL>` | unset | Delegate `exec` to a remote `afc.exec.v1` HTTP endpoint (optional bearer token via `AFC_EXEC_TOKEN`; conflicts with `--exec-cmd`) |
| `--exec-teardown-endpoint <URL>` | unset | Optional idempotent `POST` teardown endpoint invoked on exit or `SIGINT`/`SIGTERM` (requires `--exec-endpoint`) |
| `--timeout-secs <SECONDS>` | `120` | Per-turn HTTP timeout (`>= 1`) |
| `--retries <N>` | `0` | Retry attempts for retryable model transport errors only (`1s`–`30s` backoff) |
| `--endpoint <URL>` | provider default | Endpoint override validated by provider `EndpointPolicy` |
| `--charter <PATH>` | neutral OSS charter | JSON `CharterSpec` file path enforcing `allowed_models` and SHA-256 receipt |
| `--output-dir <DIR>` | unset | Save durable `<run_id>.json` snapshot and `<run_id>.events.jsonl` log |
| `--keychain-service <SERVICE>` | `afc` | macOS Keychain service name when env vars are unset |
| `--no-keychain` | `false` | Disable macOS Keychain lookup (require env vars only) |
| `--reviewer-provider <PROVIDER>` | unset | Independent advisory auditor provider (requires `--reviewer-model`) |
| `--reviewer-model <MODEL>` | unset | Explicit advisory auditor model (requires `--reviewer-provider`) |
| `--reviewer-effort <EFFORT>` | inherits `--effort` | Advisory auditor effort |
| `--reviewer-endpoint <URL>` | provider default | Advisory auditor endpoint override |

### `afc demo` & `afc inspect`

- `afc demo [--output-dir <DIR>] [--json | -q/--quiet]` — 100% offline fixture smoke run.
- `afc inspect <RUN_FILE> [--json | -q/--quiet]` — Render a persisted `<run_id>.json` snapshot.

---

## Library & Workspace Architecture

AFC is structured as a library-first Rust workspace (Edition 2024) with strict crate boundaries—embed `afc-core`, `afc-charter`, `afc-adapters`, or the `afc` facade (`CodeSpaceRunner`, `TurnHandler<A, C, M, U>`) directly without forking:

```text
afc/
├── Cargo.toml                         # Workspace root (Edition 2024)
├── rust-toolchain.toml                # Pinned Rust toolchain (1.100.1)
├── context/rfcs/
│   ├── 0001-v0.1.0-architecture.md    # Core IR, Charter SDK, and TurnHandler architecture
│   └── 0002-execution-boundaries.md   # Three deployment models & sandbox-agnostic delegation
├── crates/
│   ├── afc-core/                      # Leaf crate: Turn IR, exec+finish loop, PromptApprovalGate, SecretRedactor, JsonRunStore
│   ├── afc-charter/                   # Leaf crate: CharterSpec, SHA-256 receipts, 3-channel PromptComposer, 64 KiB AGENTS.md loader
│   ├── afc-adapters/                  # OpenAI, Gemini, Anthropic, Fixture, GatewayAdapter, RetryModelClient, ModelCommandReviewer, TurnHandler
│   └── afc/                           # Public facade (`CodeSpaceRunner`) + `afc` CLI (`run`, `demo`, `inspect`)
└── examples/
    └── charter-deployment/            # Neutral example of external server-resolved charter deployment
```

### Offline Verification (Zero Network / Zero API Keys)

```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace --all-targets --offline -- -D warnings
cargo +stable test --workspace --offline
cargo +stable run -p afc --offline -- demo -q
cargo +stable run -p charter-deployment --offline
```

---

## Contributing & License

Contributions are welcome—see [CONTRIBUTING.md](CONTRIBUTING.md) for crate invariants, DCO signoff (`git commit -s`), and PR checks.

Licensed under the [Apache License, Version 2.0](LICENSE).
