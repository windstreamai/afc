# RFC 0003: Composable Swarm Primitives & Shared Coordination Board

- **Status:** Implemented (`v0.5.0`)
- **Crates:** `afc-core` (`guards`, `board`, `ir`, `agent`, `error`), `afc-adapters` (`gemini`, `openai`, `anthropic`, `gateway`, `handler`, `fixture`), `afc` (facade + CLI)
- **Depends on:** [RFC 0001: v0.1.0 Architecture](0001-v0.1.0-architecture.md), [RFC 0002: Execution Boundaries](0002-execution-boundaries.md)

## 1. Motivation: Why Primitives Beat a Rigid Waterfall

Hardcoding a multi-stage `Scouts -> Lead Plan -> Blind Parallel Worktrees -> Integration` waterfall inside `afc-core` fails on real software engineering tasks for three structural reasons:

1. **Upfront omniscience fails mid-flight:** Real codebases surface unexpected trait bounds, shared types, and cross-module invariants *while* code is being written. Blind parallel workers without a shared coordination channel cannot warn peers or adjust boundaries mid-run, leading to costly integration rewrites.
2. **Build-cache & sandbox coupling:** Forcing every worker into a fresh `git worktree` breaks non-Git workspaces, conflicts with container/sandbox delegation (`--exec-cmd`), and multiplies cold build directories unless filesystem isolation is genuinely needed.
3. **Topology lock-in:** Today's run might be a single lead spawning two read-only scouts (`gemini-4-neon` + `gemini-4-hydrogen`); tomorrow's might be an external coordinator driving heterogeneous peers (`gpt-6-astra`, `gemini-4-carbon`, `claude-sonnet-5-5`) or a peer-to-peer board. `afc` should provide **enforceable physics**, leaving orchestration policy emergent.

This RFC replaces rigid waterfall orchestration with **three orthogonal, composable layers** while preserving all seven Critical Invariants in `AGENTS.md`.

## 2. Preserving Core Crate Boundaries & Invariants

1. **Invariant #1 (`CodeToolCall` stays strictly `exec` + `finish`):** No `spawn_agent`, `post_message`, or delegation tools are added to `CodeToolCall`. Every agent runs the exact same bounded `run_code_agent` loop (`exec` + `finish` only).
2. **Leaf crate independence:** `afc-core` and `afc-charter` remain independent leaf crates with zero dependency on each other or `afc-adapters`.
3. **Honest execution boundaries (Invariant #2):** Digest and scope guards enforce fail-closed rollback on local or host-mounted workspaces and conflict fail-closed at CLI parse time with remote `--exec-endpoint` sandboxes where local filesystem inspection does not apply.
4. **3-channel prompt separation (Invariant #3):** Active guard and board context is noted solely in the `protocol` channel; `charter` and `project_context` (`AGENTS.md`) are never duplicated or demoted.
5. **Usage before terminal validation (Invariant #6):** Every turn's `TurnReceipt` and `TokenUsage` are recorded (and observed by `TokenBudget`) *before* model, stop-reason, or `FinishOnly` validation.

## 3. Layer 1: Per-Run Workspace, Path-Scope, & Worktree Guards (`afc_core::guards`)

Any single `CodeSpaceRunner` / `afc run` invocation can compose three independent workspace guards:

- **Read-Only Guard (`--read-only` / `WorkspaceDigestGuard` + `ReadOnlyGuardExecutor`):**
  - Captures SHA-256 digests and bounded rollback backups (`<= 2 MiB` per file) of non-`.git`, non-`CACHEDIR.TAG` files before execution.
  - Verifies zero mutations after every `exec` turn and on teardown. Any file creation, edit, or deletion is automatically rolled back and fails closed with `AfcError::ReadOnlyViolation`.
- **Path-Scope Guard (`--allow-path <GLOB>` / `ScopeGuard` + `ScopeGuardExecutor`):**
  - Validates relative path/glob patterns (`src/auth/**`, `crates/a/*.rs`, `README.md`), rejecting absolute paths, `..` traversal, NUL bytes, and root-wide wildcards.
  - Works in place in a warm shared workspace (both Git and non-Git directories), rolling back any out-of-scope file mutations while preserving valid in-scope edits, and failing closed with `AfcError::SliceScopeViolation`.
- **Opt-In Detached Worktree (`--worktree` / `DetachedWorktree`):**
  - `--worktree` requires a Git repository root. It provisions a detached checkout with `git worktree add --detach` and measures changes against the original commit, including edits the worker commits locally. Per-command guards remain active. The worker's `finish` produces `FinishProposed`. Its summary, verification and proposed paths remain in `RunState.finish` even if application fails.
  - The coordinator runs the executor's final guard check, collects the Git patch and its actual paths together, and validates the whole path list against any `--allow-path` constraints. Cancellation before application skips the patch. Once application starts, the coordinator waits for Git's result. A scope rejection or patch conflict leaves the parent unchanged and fails the run.
  - The snapshot and terminal event record `worktree.application` (`not_attempted`, `no_changes`, `applied`, `scope_rejected` or `failed`) and `worktree.actual_paths` when available. Read-only runs skip application. Git application does not rerun the worker's tests in the parent.
  - The coordinator attempts removal on every exit. A cleanup failure fails the run and sets `worktree.cleanup_error`. If application is `applied`, the parent already changed. Retry only removal of the recorded checkout (`cwd`). Built-in stores reserve each worktree run ID before the first model call and reject reuse within the same store. Custom stores should implement atomic reservation in `RunStore::begin_worktree_run` for the same protection.

## 4. Layer 2: Shared Coordination Board (`afc_core::board` + `afc board`)

Concurrent agents reconcile discoveries and file ownership mid-flight through an append-only, monotonically sequenced `BoardStore`:

- **Pluggable `BoardStore` Trait:**
  - `post(NewBoardPost) -> BoardPost` (`seq = 1..N`, auto-extracting `@<handle>` mentions from text)
  - `read_since(since_seq, limit) -> Vec<BoardPost>`
  - `active_claims() -> Vec<PathClaim>`
  - `claim_paths(owner, patterns) -> Vec<PathClaim>` (fails closed with `AfcError::SliceScopeViolation` if any pattern overlaps an active claim held by another peer)
  - `release_claims(owner, patterns) -> usize`
- **Built-In Backends & Remote Portability:**
  - `MemoryBoardStore` for in-process Rust orchestrators and offline tests.
  - `FileBoardStore` for multi-process CLI/container swarms over a lockfile-serialized `.jsonl` file, scrubbing all fields through `SecretRedactor` before writing to disk and deriving active path claims deterministically from `PostKind::Claim` / `PostKind::Release` log entries.
  - Cloud gateways (e.g., Durable Objects or HTTP coordination services) can implement `BoardStore` directly without changing `run_code_agent`.
- **Mid-Flight Reconciliation in `run_code_agent` (`--board <PATH> --as <NAME>`):**
  - When attached via `AgentOptions::with_board(store, agent_name)`:
    1. If `--allow-path` is also set on `CodeSpaceRunner`, paths are claimed atomically on preflight before any LLM call.
    2. After each `exec` command, `run_code_agent` polls `read_since(last_seen_seq)` and attaches unread relevant peer posts (`@<agent_name>`, `@all`, or untargeted broadcasts, excluding self-authored posts) to `ToolResult.output["board_updates"]` so running workers adapt on their very next turn without restarting.
    3. The claim stays active through the worktree decision and cleanup. A successful run posts `PostKind::Finish` with the worker summary and actual Git paths when available. An unsuccessful detached run posts `PostKind::Blocker` with its status and reason.
    4. The coordinator saves the terminal snapshot and appends one `RunFinished` before notifying event listeners. A listener observing `Completed` can immediately read the applied parent files. The coordinator then releases the claims once, including on cancellation, denial, step limit and errors. A preflight failure after acquisition also releases the claim.
- **CLI Parity (`afc board`):**
  - `afc board post | read | claim | release | claims` lets any model inside `afc` (via `exec`) or any external coordinator harness post briefs, broadcast findings, or inspect claims.

## 5. Layer 3: Universal Runtime Physics & Consolidated Model Slugs

### 5.1 Final-Step `finish` Tool Narrowing (`ToolChoicePolicy::FinishOnly`)
- `TurnRequest` and `GatewayTurnRequest` (`afc.code.turn.v1`) carry `tool_choice: Option<ToolChoicePolicy>` (`Any` | `FinishOnly`).
- On the penultimate turn (`step + 1 == max_steps && max_steps > 1`), `run_code_agent` attaches `step_budget_notice` to `ToolResult`.
- On the final turn (`step == max_steps && max_steps > 1`), `run_code_agent` sets `ToolChoicePolicy::FinishOnly`:
  - **Gemini:** `toolConfig.functionCallingConfig = { mode: "ANY", allowedFunctionNames: ["finish"] }`
  - **OpenAI Responses:** `tool_choice = { type: "function", name: "finish" }`
  - **Anthropic Messages:** narrows `tools` to `[finish]` (`tool_choice: auto` under thinking; `{ type: "tool", name: "finish" }` when effort is `none`)
  - **Gateway / `TurnHandler`:** propagates `tool_choice` end-to-end.
- Any `exec` returned under `FinishOnly` records its `TurnReceipt` first (Invariant #6) and fails closed with `AfcError::InvalidProtocol`.

### 5.2 Hierarchical `RunControl` & Shared `TokenBudget`
- `RunControl::child(&self)` propagates parent pause/resume/cancel immediately to all descendants while isolating child-local cancellation.
- `TokenBudget` implements `TurnReceiptObserver` across one or `N` concurrent runs (`--max-tokens`), cancelling the linked `RunControl` immediately on budget breach.

### 5.3 Executor Heartbeat Hook (`CommandExecutor::keep_alive`)
- `CommandExecutor::keep_alive(&self)` ticks periodically when `AgentOptions::keep_alive_interval` is set so remote container or Durable Object executors never hit idle eviction during long upstream reasoning turns.

### 5.4 Consolidated `agy`-Style `-m` Model Slug
- `afc run -m <[provider/]model[-low|-medium|-high|-none]>` (or `AFC_MODEL`) consolidates provider, wire model ID, and reasoning effort into one ergonomic slug (e.g., `-m gemini-4-carbon-high`, `-m gemini-4-hydrogen-low`, `-m gpt-6-astra`, `-m claude-sonnet-5-5-none`, `-m openai/custom-gateway-high`).
- Unambiguous model families (`gemini-*`, `gpt-*`/`o1*`/`o3*`/`o4*`, `claude-*`) infer their provider deterministically; custom model names require an explicit `<provider>/` prefix (or `AFC_PROVIDER`) and fail closed without ever guessing or substituting.
