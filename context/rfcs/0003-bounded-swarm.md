# RFC 0003: Bounded Swarm Execution Layer (`Neon + Hydrogen` Topology)

- **Status:** Implemented (`afc 0.4.x`)
- **Crates:** `afc-core` (`swarm`, `ir`, `agent`, `error`), `afc-adapters` (`gemini`, `openai`, `anthropic`, `gateway`, `handler`, `fixture`), `afc` (facade + CLI)
- **Depends on:** [RFC 0001: v0.1.0 Architecture](0001-v0.1.0-architecture.md), [RFC 0002: Execution Boundaries](0002-execution-boundaries.md)

## 1. Motivation

Single-agent execution in the bounded `code` space (`exec` + `finish`) is clean and predictable, but multi-module changes suffer two real production bottlenecks:

1. **Serial exploration and editing latency:** Reading multiple independent modules and implementing disjoint changes one turn at a time leaves parallelism on the table.
2. **Final-step exhaustion and long-turn executor eviction:** Small subagents with tight step caps (`max_steps = 4..6`) frequently call `exec` on their final step and fail with `StepLimitExceeded` instead of calling `finish`. Meanwhile, remote container or Durable Object executors can hit idle eviction during long upstream model thinking turns if no periodic heartbeat is sent.

This RFC adds a first-principles, **bounded Swarm execution layer** one layer *above* `run_code_agent`, designed for a high-reasoning lead model (e.g., `gemini-4-neon`) coordinating parallel fast worker subagents (e.g., `gemini-4-hydrogen`), while preserving all seven Critical Invariants in `AGENTS.md`.

## 2. Preserving Core Crate Boundaries & Invariants

1. **Invariant #1 (`CodeToolCall` stays strictly `exec` + `finish`):** No ad-hoc `spawn_subagent` or `delegate` tools are added to `CodeToolCall`. Every scout, planner, slice builder, integrator, and reviewer runs a standard bounded `code`-space `run_code_agent` loop (`exec` + `finish` only).
2. **Leaf crate independence:** `afc-core` and `afc-charter` remain independent leaf crates. `afc_core::swarm` defines an injectable model-permit hook so the `afc` facade enforces `CharterSpec::permits_model` fail-closed for lead, worker, and optional reviewer models without introducing a dependency between `afc-core` and `afc-charter`.
3. **3-channel prompt separation (Invariant #3):** Every scout, planner, slice builder, and integration turn preserves distinct `charter`, `protocol`, and `project_context` (`AGENTS.md`) channels.
4. **Usage before terminal validation (Invariant #6):** Every worker's `TurnReceipt` and `TokenUsage` are recorded into `SwarmReceipt` before terminal validation and rolled up even on failure or cancellation.

## 3. Four-Phase Execution Topology

```text
Phase 1: Parallel Read-Only Scouts (N concurrent fast workers, max_steps 4..6)
   └─ WorkspaceDigestGuard / ReadOnlyGuardExecutor -> fail-closed ReadOnlyViolation + rollback
        │
        ▼
Phase 2: Lead Disjoint Slice Partition (Lead model -> validated SwarmPlan)
   └─ validate_disjoint_slices: rejects overlaps, `..`, absolute paths, K > max_parallel_workers
        │
        ├── SingleSlice ──► Lead runs directly on integration tree
        │
        ▼ ParallelSlices (K disjoint slices)
Phase 3: Parallel Worktree Slice Builders (K concurrent workers)
   └─ WorktreeSandboxFactory (`git worktree add --detach`)
   └─ Post-finish diff checked by validate_slice_scope -> fail-closed SliceScopeViolation
   └─ Deterministic ordered `git apply` onto integration tree
        │
        ▼
Phase 4: Lead Integration & Optional Cross-Provider Review
   └─ Lead verifies cross-slice seams (1..4 steps)
   └─ Optional read-only cross-provider review (`claude-sonnet-5-5` / `claude-opus-5-5` / `gpt-6.1-sol`)
```

### Phase 1: Parallel Read-Only Scouts
- Fans out `N` bounded scouts concurrently over caller-specified path hints (`ScoutTarget`).
- Each scout executes under a read-only workspace guard (`ReadOnlyGuardExecutor` + `WorkspaceDigestGuard`) that hashes non-`.git` files before execution and verifies zero mutations after every command and at exit.
- If a scout modifies, creates, or deletes any file, the guard restores tracked files / removes created files and fails closed with `AfcError::ReadOnlyViolation`, cancelling all sibling scouts.

### Phase 2: Disjoint Slice Partition
- The lead model receives the redacted scout summaries and emits a structured JSON `SwarmPlan` inside `finish.summary`:
  - `SingleSlice { brief, verification_command }`, or
  - `ParallelSlices { slices: Vec<SwarmSlice> }` where each `SwarmSlice` carries `{ slice_id, brief, owned_paths, verification_command }`.
- `validate_disjoint_slices` fails closed on empty slices, `K > max_parallel_workers`, duplicate/empty IDs, absolute paths, `..` traversal, NUL bytes, or any overlapping path prefix/glob root.

### Phase 3: Parallel Worktree Slice Builders
- `WorktreeSandboxFactory` provisions detached Git worktrees (`git worktree add --detach`) inside a temporary workspace root (`<50ms` local overhead, zero filesystem races).
- When a slice builder calls `finish`, its worktree diff against baseline `HEAD` is checked against `slice.owned_paths`. Any touched path outside `owned_paths` fails closed with `AfcError::SliceScopeViolation`, immediately cancelling all sibling slice workers and tearing down every worktree.
- Once all `K` slices succeed, their unified patches are applied deterministically (sorted by `slice_id`) onto the integration workspace.

### Phase 4: Lead Integration & Cross-Provider Verification
- The lead model runs cross-slice verification and seam integration on the merged tree (`integration_max_steps`, default `4`).
- When a cross-provider reviewer is configured, a final read-only review turn audits the integrated diff.

## 4. Production Runtime Primitives

### 4.1 Final-Step `finish` Tool Narrowing (`ToolChoicePolicy::FinishOnly`)
- `TurnRequest` and `GatewayTurnRequest` (`afc.code.turn.v1`) gain an optional `tool_choice: Option<ToolChoicePolicy>` (`Any` | `FinishOnly`).
- On the penultimate turn (`step + 1 == max_steps && max_steps > 1`), `run_code_agent` attaches `step_budget_notice` to each `exec` `ToolResult` JSON alongside `meter`.
- On the final turn (`step == max_steps && max_steps > 1`), `run_code_agent` sets `request.tool_choice = Some(ToolChoicePolicy::FinishOnly)`:
  - **Gemini:** `toolConfig.functionCallingConfig = { mode: "ANY", allowedFunctionNames: ["finish"] }`
  - **OpenAI Responses:** `tool_choice = { type: "function", name: "finish" }`
  - **Anthropic Messages:** narrows `tools` to `[finish]` only (with `tool_choice: { type: "auto" }` under adaptive/extended thinking and `{ type: "tool", name: "finish" }` when thinking is omitted, respecting Anthropic's thinking constraint)
  - **Gateway / `TurnHandler`:** propagates `tool_choice` end-to-end across `GatewayTurnRequest` and `ModelCompletionInput`.
- If a model still returns an `exec` call when `FinishOnly` is active, `run_code_agent` records its `TurnReceipt` / `TokenUsage` first (Invariant #6) and fails closed with `AfcError::InvalidProtocol`.

### 4.2 Hierarchical `RunControl` & Swarm Token Budget
- `RunControl::child(&self)` creates a child handle linked to its parent. Calling `parent.cancel()` propagates immediately to all descendants, wakes parked `checkpoint()` and `wait_cancelled()` futures, and ensures every worker invokes `teardown_executor` before exiting.
- `SwarmRunner` tracks aggregate token usage across all active scouts, planner, slice builders, integration, and review turns via a shared atomic budget (`max_total_tokens`). Exceeding the cap cancels the parent `RunControl` immediately, tears down all active worktrees, and returns `AfcError::BudgetExceeded`.

### 4.3 Executor Heartbeat Hook (`CommandExecutor::keep_alive`)
- `CommandExecutor` gains a default-noop `async fn keep_alive(&self) -> AfcResult<()> { Ok(()) }`.
- When `AgentOptions::keep_alive_interval` is configured, `run_code_agent` periodically invokes `executor.keep_alive()` while awaiting long upstream `ModelClient::query` calls so remote container or Durable Object executors remain warm without idle eviction.

## 5. CLI Support (`crates/afc`)

`afc run` exposes a minimal, high-signal flag surface (preserving existing single-agent defaults when `--swarm` is omitted; per-phase step caps and `keep_alive_interval` remain on the Rust `SwarmConfig` / `AgentOptions` library APIs):

- `--swarm` — enable the 4-phase bounded swarm orchestrator (fails closed at parse time if combined with `--exec-cmd` or `--exec-endpoint`)
- `--worker-provider <openai|gemini|anthropic>` / `--worker-model <MODEL>` — worker model for scouts and parallel slice builders (defaults to lead provider/model when omitted)
- `--max-workers <N>` — parallel worker ceiling (`1..=16`, default `4`)
- `--scout-path <PATH>` (repeatable) — target directory/module hints for Phase 1 read-only scouts
- `--max-total-tokens <N>` — aggregate token ceiling enforced across both single-agent `afc run` and `--swarm`
- Existing `--max-steps`, `--reviewer-provider`/`--reviewer-model`, `--json`, and `-q`/`--quiet` are honored across both modes.

## 6. Offline Validation

All swarm behaviors are verified 100% offline with `FixtureAdapter` and temporary Git repositories:
- Parallel read-only scouts + `ReadOnlyViolation` detection and automatic rollback
- `validate_disjoint_slices` overlap/traversal rejection
- Parallel detached worktree execution + deterministic patch integration
- `SliceScopeViolation` rejection + immediate sibling cancellation + guaranteed worktree teardown
- Aggregate `max_total_tokens` cancellation + usage-before-validation receipt rollup
- `ToolChoicePolicy::FinishOnly` wire encoding across Gemini, OpenAI, Anthropic, and `GatewayAdapter`/`TurnHandler`, plus penultimate `step_budget_notice` and final-step enforcement
- `CommandExecutor::keep_alive` heartbeat ticking during slow model queries
- `CharterSpec::permits_model` fail-closed verification for both lead and worker models
