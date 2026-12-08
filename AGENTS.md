# AGENTS.md

Repository conventions and engineering guardrails for `afc` (Apache-2.0).

## Workspace Architecture & Crate Boundaries

- **`crates/afc-core`** and **`crates/afc-charter`** are independent leaf crates:
  - Neither crate may depend on the other or on `crates/afc-adapters`.
  - Keep `afc-core` provider-neutral (no vendor wire schema types in core IR, `guards`, or `board`).
  - Keep `afc-charter` reusable in both client-side and server-side deployments.
- **`crates/afc-adapters`** bridges `afc-core` and `afc-charter` to concrete wire formats (`OpenAiResponsesAdapter`, `GeminiGenerateContentAdapter`, `AnthropicMessagesAdapter`), generic HTTP gateways (`GatewayAdapter`, `ExecGateway`), server handlers (`TurnHandler`), and offline test doubles (`FixtureAdapter`).
- **`crates/afc`** is the public facade crate (`CodeSpaceRunner`) and minimal reference CLI (`run`, `board`, `demo`, `inspect`).
- **`examples/charter-deployment`** demonstrates external charter deployment with neutral fictional data.

## Critical Invariants (Do Not Break)

1. **Bounded `code` space**: Only `exec` and `finish` tools exist in `CodeToolCall`. `finish` MUST be the sole tool call on its turn, require non-empty `summary` and `verification`, and never spawn a shell. Plain text/Markdown is never executable.
2. **Honest `exec` boundary**: `ShellExecutor` provides workspace `cwd` scoping, env allowlisting, secret redaction, timeouts, and approval/review hooks, and is **not** an OS sandbox in v0.1.0. Never claim OS/container isolation where none exists.
3. **3-channel prompt separation**: Keep `charter`, `protocol`, and `project_context` (`AGENTS.md`) separate across IR, composer, gateway client, and `TurnHandler`. Never duplicate charters or silently demote `system` to `user`.
4. **Charter provenance & advisory review**: `CharterReceipt.sha256` MUST hash the canonical resolved charter text paired with `(id, revision)`. `CommandReviewer` is strictly advisory and MUST NOT grant execution authority.
5. **Fail-closed `ReasoningEffort` & model confirmation**: Unsupported `ReasoningEffort` MUST return `AfcError::UnsupportedReasoningEffort`; model mismatches MUST fail closed (never silently substitute).
6. **Usage before terminal validation**: `run_code_agent` (`TurnReceipt` / `TokenBudget`) and `TurnHandler` MUST record `TokenUsage` before validating terminal `stop_reason` / response structure so truncated or invalid outputs remain accounted for.
7. **Bounded `AGENTS.md` loading**: Walk only exact ancestor `AGENTS.md` paths (root -> `cwd`) plus an optional explicit path, capped at 64 KiB total; never recursively scan sibling directories or worktrees.

## Offline Validation Commands

`rust-toolchain.toml` pins `channel = "1.100.1"`. In offline or sandboxed environments where the installed `stable` channel is `1.100.1`, run with `+stable --offline`:

```bash
cargo +stable fmt --all -- --check
cargo +stable clippy --workspace --all-targets --offline -- -D warnings
cargo +stable test --workspace --offline
cargo +stable run -p afc --offline -- demo
cargo +stable run -p charter-deployment --offline
```

- Do not add external dependencies that are unavailable in the offline Cargo cache.
- Do not make live network or model API calls in tests or default CLI commands.

## Strict OSS Hygiene Rule

This repository is Apache-2.0 open source. **Never** commit or embed:

- Proprietary organizational charter prose, persona definitions, or non-public trait wording.
- Internal or proprietary first-party service hostnames, tenant-specific endpoint rules, or hardcoded proprietary session formats.
- Internal API keys, bearer tokens, or proprietary token prefixes.

Describe external/first-party charter deployments and managed gateways generically, and keep the automated OSS hygiene integration test (`crates/afc/tests/oss_hygiene.rs`) passing at all times.

## Model Reference Hygiene

- Keep model references across `README.md`, RFCs, examples, comments, and non-legacy tests in **current-generation public API models** (e.g., OpenAI `gpt-6-astra` / `gpt-6.1-sol`, Google `gemini-4-carbon` / `gemini-4-neon` / `gemini-4-hydrogen`, Anthropic `claude-opus-5-5` / `claude-sonnet-5-5` / `claude-haiku-5-5`).
- Only retain older model versions where they serve a concrete illustrative or backward-compatibility need (such as testing pre-4.6 Anthropic budget-based thinking fallback).
