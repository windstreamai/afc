# AFC (`afc`) — Always Factory Coding

**AFC** is headless autonomous AI coding—built to scale beyond a single machine or chat window across parallel cloud sandboxes, multi-model pipelines, and coordinated agent swarms, or plug directly into interactive harnesses like Agy, Codex, and Claude Code.

Every run executes through a focused `code` loop with two deterministic primitives: **`exec`** (shell commands) and **`finish`** (`summary`, `verification`, `changed_files`). Drop a single zero-dependency binary into any container, microVM, or worktree—or pair it with Wind Stream cloud models and `--sandbox` execution—and get back verified, secret-redacted results with cryptographic receipts.

---

## Tell your agent

````markdown
## Using `afc` (Always Factory Coding)

Use `afc` to fan out autonomous coding tasks, cross-provider reviews, cloud `--sandbox` runs, and multi-agent board-coordinated swarms:

- **Silent coding run (3-line summary on stdout)**:
  ```bash
  afc run -m gpt-6.1-sol -C /path/to/worktree --output-dir /tmp/afc-runs -yq \
    "<clear task, owned files, and exact verification commands>"
  ```
  `-m` accepts `[provider/]model[-low|-medium|-high|-none]` (default effort `medium`, e.g. `-m gemini-4-carbon-high` or `-m claude-sonnet-5-5`). `-q` prints strictly 3 redacted lines: `summary:`, `verified:`, and `files:`.

- **Enforced read-only scout or cross-provider review** (use a different provider than the author):
  ```bash
  afc run -m gemini-4-carbon --read-only -C /path/to/worktree -y \
    "Review git diff origin/main...HEAD. Report scope, actionable findings, and a merge recommendation in finish."
  ```
  `--read-only` hashes workspace files and automatically rolls back + fails closed if any command mutates disk.

- **Scoped parallel peers with a shared coordination board**:
  ```bash
  afc board post --board /tmp/board.jsonl --as lead --kind brief "@all Keep PublicError enum variants stable."
  afc run -m gemini-4-hydrogen --board /tmp/board.jsonl --as w1 --worktree --allow-path "crates/auth/**" -yq "<slice 1>" &
  afc run -m gemini-4-hydrogen --board /tmp/board.jsonl --as w2 --worktree --allow-path "crates/api/**"  -yq "<slice 2>" &
  wait
  ```

- **Rules**:
  - Pass `-y`/`--yes` only inside an isolated worktree, container, or sandbox (`afc`'s built-in `ShellExecutor` is **not** an OS sandbox). Without `-y`, `afc` prompts `[Y/n/a]` before every command and fails closed on non-TTY stdin.
  - Never pass API keys as CLI flags; use env vars (`OPENAI_API_KEY`, `GEMINI_API_KEY`/`GOOGLE_API_KEY`, `ANTHROPIC_API_KEY`) or macOS Keychain.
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

Pass a consolidated `-m` slug (`[provider/]model[-effort]`) or set `AFC_MODEL` once:

```bash
export OPENAI_API_KEY="sk-..."

afc run -m gpt-6.1-sol -yq -C ./my-repo \
  "Fix the off-by-one bug in src/parser.rs, add a regression test, and run cargo test."
```

Stdout (nothing else printed while running; exit code `0` on completion):

```text
summary:  Fixed off-by-one slice bound in src/parser.rs and added parser_trailing_byte_regression test.
verified: cargo test passed (42 passed, 0 failed).
files:    src/parser.rs, tests/parser_tests.rs
```

> **Note:** Interactive approval (`[Y/n/a]`) still prompts under `-q` unless `-y`/`--yes` is passed. `afc run` exits zero only for a completed task. A denied command or an exhausted step budget keeps the requested summary or JSON output and exits 1. Configuration and transport errors still report to `stderr` with a non-zero exit code.

### 2. Enforced read-only code review (`--read-only`)

Have a model from a different provider review a branch diff with cryptographic read-only enforcement (`WorkspaceDigestGuard` rolls back any accidental file write and fails closed):

```bash
afc run -m gemini-4-carbon-high --read-only \
  -C /path/to/pr-worktree \
  --output-dir /tmp/afc-reviews -y \
  "Inspect git diff origin/main...HEAD. Check for bugs, security/redaction issues, and test gaps. Report findings + Approve/Request changes in finish."
```

### 3. Parallel multi-agent swarms & path-owned slices (`afc board`, `--worktree`, `--allow-path`)

Scale concurrent agents across a shared codebase in place with `--allow-path <GLOB>` (warm build cache, zero worktree overhead), or combine `--worktree`, `--allow-path`, and `--board` so parallel peers coordinate mid-flight without stepping on each other:

```bash
# Coordinator posts initial context to the shared JSONL board
afc board post --board .afc/board.jsonl --as coordinator --kind brief \
  "@all SessionToken now lives in crates/auth/src/token.rs"

# Two fast workers run concurrently with enforced disjoint path claims & mid-flight board updates
afc run -m gemini-4-hydrogen --board .afc/board.jsonl --as worker-auth \
  --worktree --allow-path "crates/auth/**" -yq \
  "Add expiry validation to SessionToken and run cargo test -p auth" &

afc run -m gemini-4-hydrogen --board .afc/board.jsonl --as worker-api \
  --worktree --allow-path "crates/api/**" -yq \
  "Wire SessionToken expiry errors to HTTP 401 and run cargo test -p api" &

wait
afc board --board .afc/board.jsonl
```

While a worker is running, any new `@<agent_name>`, `@all`, or broadcast post appended to `--board` is delivered automatically inside its next `exec` `ToolResult` (`board_updates`). With `--worktree`, the worker proposes a finish. AFC holds the claim through patch application and cleanup, publishes the result, then releases the claim. If cleanup fails after application, `worktree.application` remains `applied` in the snapshot. Retry cleanup only. See [RFC 0003: Composable Swarm Primitives & Shared Coordination Board](context/rfcs/0003-bounded-swarm.md).

### 4. Machine-readable JSON & durable run inspection

Emit pure redacted JSON on `stdout` (silencing `stderr` progress) and save durable `<run_id>.json` + `<run_id>.events.jsonl` artifacts:

```bash
afc run -m claude-sonnet-5-5 \
  --output-dir .afc-runs -y --json \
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
afc run -m gpt-6-astra \
  --exec-cmd "docker exec -i devbox /bin/bash -c" \
  "Fix the failing unit test and run cargo test"

# Bubblewrap or sandbox CLI that preserves argv boundaries
afc run -m gemini-4-carbon \
  --exec-cmd "bwrap --ro-bind /usr /usr --bind . /work --chdir /work /bin/bash -c" \
  "Run the integration suite and report failures"
```

`afc` invokes `CommandExecutor::teardown()` under a bounded timeout on every exit path—normal `finish`, step limit, approval denial, errors, and `SIGINT`/`SIGTERM`.

---

## Cookbook

Ready-to-run multi-model and operational recipes live in [`cookbook/`](cookbook/README.md):

- [**Diagnose a Local Model**](cookbook/local-model-diagnostics.md) — run models through LM Studio or Ollama, inspect redacted request/response traces with a capable observer, and compare independent runs with coached runs. Includes a [Bionic delegation skill](skills/afc-local-model/SKILL.md).
- [**Observability-Driven Feature Development**](cookbook/observability-driven-development.md) — wire lightweight structured tracing up front (`JSONL` / OpenTelemetry / [`trail`](https://github.com/windstreamai/trail)), then have `afc` query live spans, errors, and latencies while building features.
- [**Push Judgment into Determinism (`@poteto`'s 7-Layer Stack)**](cookbook/deterministic-codebase-hardening.md) — use `gemini-4-neon` to delete dead legacy code, tighten types/lints, and replace brittle mock unit tests with behavioral and safety checks.
- [**Real-Time Anti-Sandbagging Monitor**](cookbook/anti-sandbagging-monitor.md) — pair your preferred working model with a live `gemini-4-neon` watchdog over `.events.jsonl` and `afc board` to catch polling/`sleep` loops and course-correct mid-flight.
- [**Board-Coordinated Parallel Swarms**](cookbook/board-coordinated-swarm.md) — fan out `--read-only` `gemini-4-hydrogen-low` scouts and `--worktree --allow-path` slice builders coordinating mid-flight over `afc board`.
- [**The Chainsaw & The Lead**](cookbook/chainsaw-and-lead.md) — pair `gemini-4-neon` (aggressive simplifier), `claude-fable-5-2` (Lead Architect), and `gpt-6-astra` (builder) in a single `afc` pipeline.
- [**PR Compression with Fable (`7,100 → 200 LOC`)**](cookbook/pr-compression.md) — point `claude-fable-5-2-high` at a working PR branch in an isolated worktree to collapse thousands of lines of scaffolding down to the minimal idiomatic diff while keeping every test green.
- [**The Builder & The Polisher**](cookbook/builder-and-polisher.md) — build a complete, tested v1 with `gpt-6-astra` or `claude-sonnet-5-5`, then hand it to `gemini-4-neon` to polish performance, UI, and copy.
- [**Cross-Provider Adversarial Code Review**](cookbook/cross-provider-code-review.md) — run a read-only reviewer on a different provider that executes real reproducers against `git diff` before merge.
- [**Anti-Scope-Creep Diff Gate**](cookbook/anti-scope-creep-review.md) — enforce surgical PR discipline with pairwise builder × reviewer chemistry.
- [**Multi-Perspective Design Panel**](cookbook/design-panel.md) — convene parallel architectural stances before writing code.
- [**Recursive Self-Improvement (RSI)**](cookbook/recursive-self-improvement.md) — observe a real fault, fix it in an isolated worktree with `afc`, cross-provider review, and ship.
- [**Fuzzer + Coverage + AI**](cookbook/fuzzer-coverage-ai.md) — run coverage-guided fuzzing loops where `afc` reads uncovered branches, crafts targeted seeds, and turns crashes into regression tests and fixes.
- [**Zero-Plaintext Credentials with Varlock**](cookbook/varlock-secrets.md) — pair [Varlock](https://varlock.dev/)’s AI-safe `.env.schema` with `afc` so keys never sit on disk or enter `exec`.

---

## Providers & Credentials

There is intentionally **no `--api-key` CLI flag**. Credentials resolve **env-first**, with an optional read-only macOS Keychain fallback (default service `afc`; disable in CI/scripts with `--no-keychain`). Resolved secrets are automatically registered with `SecretRedactor` before any prompt, command, log, board post, or snapshot is emitted.

| Provider | Model Prefix Inference | Environment Variable(s) | macOS Keychain Account (`-s afc`) | Wire Auth |
|---|---|---|---|---|
| `local` | `local/<runtime>/<exact-id>` with `lmstudio` or `ollama` | Optional `LM_STUDIO_API_TOKEN` or `OLLAMA_API_TOKEN` for the selected runtime | Never consulted | Optional bearer token on the runtime’s endpoint |
| `windstream` | Auto-selected when `WINDSTREAM_API_KEY` is set (and `--provider` / `AFC_PROVIDER` / `AFC_GATEWAY_URL` are unset), `windstream/<model>`, or `--provider windstream` | `WINDSTREAM_API_KEY` (optional `WINDSTREAM_ORG`, `WINDSTREAM_BASE_URL` defaulting to `https://ai.windstream.ai`) | `windstream-api-key` | `Authorization: Bearer` (`/v1/runs` → `/v1/turns` → `/v1/runs/:id/complete` + Ed25519 `RunReceipt`) |
| `gateway` | Auto-selected when `AFC_GATEWAY_URL` is set, `gateway/<model>`, or `--provider gateway` | `AFC_GATEWAY_TOKEN`, then `AFC_GATEWAY_API_KEY` (with `AFC_GATEWAY_URL` or `--endpoint`) | `gateway-token` | `Authorization: Bearer` (shared run-lease lifecycle or direct `afc.code.turn.v1` `TurnHandler`) |
| `openai` | `gpt-*`, `o1*`, `o3*`, `o4*`, or `openai/<model>` | `OPENAI_API_KEY` | `openai-api-key` | `Authorization: Bearer` (Responses API, `store: false`) |
| `gemini` | `gemini-*` or `gemini/<model>` | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` | `gemini-api-key` | `x-goog-api-key` header (never URL query params) |
| `anthropic` | `claude-*` or `anthropic/<model>` | `ANTHROPIC_API_KEY` | `anthropic-api-key` | `x-api-key` + `anthropic-version: 2023-06-01` (`/v1/messages`) |

### Local models

Choose a model with native tool support. Replace the example IDs with names served by your runtime.

```bash
afc run -m local/lmstudio/vendor/model-high 'Inspect the project and report how to run tests.'
afc run -m local/ollama/model:32b 'Inspect the project and report how to run tests.'
```

AFC preserves the entire model ID, including vendor prefixes, tags and effort-like suffixes. To set a default runtime, use `AFC_LOCAL_RUNTIME=ollama afc run -m local/model:32b 'Inspect the project.'` An explicit runtime in the slug takes precedence over this default. You can also use `--provider local --runtime ollama -m model:32b`. The original `lmstudio/<id>` and `--provider lmstudio` forms still work.

LM Studio uses `http://localhost:1234/v1/responses`. Ollama uses `http://localhost:11434/api/chat`. For a remote server, use HTTPS with the corresponding path or tunnel to loopback. AFC never falls back to cloud credentials or another model. The server controls where inference runs, so use [Ollama’s local-only mode](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features) when required. See [local diagnostics](cookbook/local-model-diagnostics.md) for tracing, Bionic delegation and model comparisons.

### Cloud and gateway credentials

Store keys once in macOS Keychain (prompts interactively without putting secrets in shell history or argv):

```bash
security add-generic-password -U -s afc -a windstream-api-key -w
security add-generic-password -U -s afc -a openai-api-key -w
security add-generic-password -U -s afc -a gemini-api-key -w
security add-generic-password -U -s afc -a anthropic-api-key -w
```

With `WINDSTREAM_API_KEY` (or a self-hosted `AFC_GATEWAY_URL` + `AFC_GATEWAY_TOKEN`), `afc run` unlocks on-demand frontier models and `--sandbox` cloud microVMs (`/v1/exec/leases`, optional `--sandbox-provider <PROVIDER>`) with live per-turn spend telemetry (`[step N] metered: ...`) and an Ed25519-signed `Settlement` summary across model and sandbox execution. Run `afc account` (`GET /v1/account`) at any time to view available balance, multi-surface throughput across runs and sandboxes, and recent activity.

**Cloud and gateway model slugs:** `-m <[provider/]model[-low|-medium|-high|-xhigh|-none]>` falls back to `AFC_MODEL` (and optional `AFC_PROVIDER` for custom bare model names). Trailing `-low`, `-medium`, `-high`, `-xhigh`, or `-none` sets reasoning effort (defaulting to `medium` when omitted; pass `--effort` to override explicitly). Ambiguous bare model names fail closed without guessing or substituting.

---

## Security & Execution Boundaries

- **Honest non-sandbox boundary & sandbox delegation**: `ShellExecutor` scopes `cwd`, allowlists environment variables, redacts active secrets, enforces timeouts, and enforces approval/review hooks—it is **not** an OS or container sandbox. For real isolation, run `afc` inside a container/microVM, delegate commands via `--exec-cmd` (`WrapperExecutor`, argv-only with zero host shell evaluation), or target a remote `afc.exec.v1` service via `--exec-endpoint` (`ExecGateway`) with automatic `teardown()` on exit and `SIGINT`/`SIGTERM`. See [RFC 0002: Execution Boundaries & Sandbox-Agnostic Delegation](context/rfcs/0002-execution-boundaries.md).
- **Fail-closed approval by default**: `afc run` uses `PromptApprovalGate::stdio()` (`[Y/n/a]`) before every `exec` command: Enter/`y`/`yes` approves one command, `a`/`all`/`always` approves remaining commands in the current run, and `n`/`no`, unexpected input, EOF, or non-TTY stdin declines immediately without hanging. Pass `-y`/`--yes` only when you explicitly want non-interactive auto-approval.
- **Fail-closed models, effort, and endpoints**: No silent provider fallback or model substitution. Unsupported reasoning effort fails closed with `AfcError::UnsupportedReasoningEffort`. Endpoint overrides (`--endpoint` / `AFC_ENDPOINT`) are strictly validated by provider `EndpointPolicy`.
- **Final-step `finish` narrowing & transport-only retries**: When `max_steps > 1`, `afc` attaches a penultimate `step_budget_notice` and enforces `ToolChoicePolicy::FinishOnly` on the final step so bounded workers finish cleanly instead of blowing their step budget on `exec`. Transient model transport errors retry automatically (default `2` retries with `1s`–`30s` backoff); `exec` commands are never retried.

---

## CLI Reference

### `afc run [OPTIONS] <TASK>`

| Flag | Default | Description |
|---|---|---|
| `-m, --model <SLUG>` | `AFC_MODEL` | Model slug `[provider/]model[-low\|-medium\|-high\|-xhigh\|-none]`; `local/<runtime>/<id>` preserves the exact ID and suffix |
| `--provider <PROVIDER>` | `AFC_PROVIDER` | Explicit provider, including `local` |
| `--runtime <lmstudio\|ollama>` | `AFC_LOCAL_RUNTIME` | Runtime for `local/<id>` or `--provider local`. Conflicting explicit runtime choices fail |
| `--effort <low\|medium\|high\|xhigh\|none>` | `medium` (or slug suffix); unset for local runs | Explicit reasoning effort override; both local runtimes currently accept only `none` |
| `-C, --cwd <DIR>` | `.` | Workspace root for command execution and ancestor `AGENTS.md` loading |
| `-y, --yes` | `false` | Auto-approve `exec` commands (skips `[Y/n/a]` prompt) |
| `-q, --quiet` | `false` | Silence progress; print strictly 3 redacted lines (conflicts with `--json`) |
| `--json` | `false` | Emit redacted `RunState` JSON on `stdout` (silences `stderr` progress) |
| `--output-dir <DIR>` | unset | Save durable `<run_id>.json` snapshot and `<run_id>.events.jsonl` log |
| `--trace-wire` | `false` | Save redacted local request/response diagnostics in `<run_id>.wire.jsonl`; requires `--output-dir` |
| `--endpoint <URL>` | provider default / `AFC_ENDPOINT` | Endpoint override validated by provider policy; use the full URL for the selected runtime |
| `--read-only` | `false` | Enforce fail-closed read-only execution (`ReadOnlyViolation` + rollback on mutation) |
| `--allow-path <GLOB>` | unset | Restrict file edits to matching relative paths/globs (repeatable; rolls back out-of-scope edits) |
| `--worktree` | `false` | Requires a Git repository root. Execute in a detached worktree and apply the scoped diff before completion |
| `--board <PATH>` | `AFC_BOARD` | Join a shared collaboration board for mid-flight updates and path claims |
| `--as <NAME>` | `AFC_AGENT` | Agent handle on `--board` (required when `--board` is set) |
| `--exec-cmd <CMD>` | unset | Delegate `exec` to a sandbox CLI wrapper (argv-split, zero host shell evaluation) |
| `--sandbox` | `false` | Provision a managed remote `afc.exec.v1` sandbox lease (`/v1/exec/leases`) torn down before `/complete` |
| `--sandbox-provider <NAME>` | unset | Managed sandbox execution backend (e.g. `smolmachines`, `modal`, `e2b`, `auto`; implies `--sandbox`) |
| `--max-steps <N>` | `20` | Maximum agent turns before stopping |
| `--max-tokens <N>` | unset | Aggregate total token ceiling across turns (`--max-total-tokens` alias) |
| `--charter <PATH>` | neutral OSS charter | JSON `CharterSpec` file path enforcing `allowed_models` and SHA-256 receipt |

*(Advanced plumbing flags `--session-id`, `--run-id`, `--brief-id`, `--remote-cwd`, `--max-budget-cents`, `--retries`, `--timeout-secs`, `--max-exec-timeout-secs`, `--max-output-tokens`, `--exec-endpoint`, `--exec-teardown-endpoint`, `--no-keychain`, `--keychain-service`, and `--reviewer-*`—plus `AFC_SESSION_ID`, `AFC_RUN_ID`, `AFC_BRIEF_ID`, `AFC_REMOTE_CWD`, `AFC_MAX_BUDGET_CENTS`, `AFC_EXEC_ENDPOINT`, and `AFC_EXEC_TEARDOWN_ENDPOINT`—remain supported for companion/CI orchestration while hidden from default `--help`.)*

### `afc board [COMMAND]`

- `afc board [--board <PATH>] [--for <NAME>] [--since <SEQ>] [--limit <N>] [--json | -q]` — View the shared collaboration board (participants, active path claims, and recent messages; falls back to `AFC_BOARD` or `.afc/board.jsonl`).
- `afc board post --board <PATH> --as <NAME> [--kind <KIND>] [--mention <NAME>...] [--path <GLOB>...] <MESSAGE>` — Append a redacted message or finding (`@handles` in text are auto-extracted).
- `afc board read --board <PATH> [--since <SEQ>] [--for <NAME>] [--limit <N>] [--json | -q]` — Read sequenced board messages.
- `afc board claim --board <PATH> --as <NAME> <PATH_GLOB>... [--json | -q]` — Atomically claim disjoint path patterns (fails closed on active peer overlap).
- `afc board release --board <PATH> --as <NAME> [<PATH_GLOB>...] [--json | -q]` — Release specific or all active claims held by `<NAME>`.
- `afc board claims --board <PATH> [--json | -q]` — List currently active path claims.

### `afc demo`, `afc inspect`, & `afc account`

- `afc demo [--output-dir <DIR>] [--json | -q/--quiet]` — 100% offline fixture smoke run.
- `afc inspect <RUN_FILE> [--json | -q/--quiet]` — Render a persisted `<run_id>.json` snapshot (including any signed `Settlement` breakdown).
- `afc account [--window 24h|7d|30d] [--scope organization|me] [--recent <1..50>] [--provider windstream|gateway] [--endpoint <BASE_URL>] [--json | -q/--quiet]` — View account balance, multi-surface throughput, and recent runs (`/v1/account`).

---

## Library & Workspace Architecture

AFC is structured as a library-first Rust workspace (Edition 2024) with strict crate boundaries—embed `afc-core`, `afc-charter`, `afc-adapters`, or the `afc` facade (`CodeSpaceRunner`, `TurnHandler<A, C, M, U>`) directly without forking:

```text
afc/
├── Cargo.toml                         # Workspace root (Edition 2024)
├── rust-toolchain.toml                # Pinned Rust toolchain (1.100.1)
├── context/rfcs/
│   ├── 0001-v0.1.0-architecture.md    # Core IR, Charter SDK, and TurnHandler architecture
│   ├── 0002-execution-boundaries.md   # Three deployment models & sandbox-agnostic delegation
│   └── 0003-bounded-swarm.md          # Composable run guards, shared BoardStore, and FinishOnly physics
├── crates/
│   ├── afc-core/                      # Leaf crate: Turn IR, exec+finish loop, guards, BoardStore, SecretRedactor, JsonRunStore
│   ├── afc-charter/                   # Leaf crate: CharterSpec, SHA-256 receipts, 3-channel PromptComposer, 64 KiB AGENTS.md loader
│   ├── afc-adapters/                  # OpenAI, Gemini, Anthropic, Local, Fixture, GatewayAdapter, RunLeaseClient, ExecGateway, TurnHandler
│   └── afc/                           # Public facade (`CodeSpaceRunner`) + `afc` CLI (`run`, `board`, `demo`, `inspect`, `account`)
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

## Contributing

This project welcomes contributions and suggestions. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
