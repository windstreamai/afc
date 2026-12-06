# The Multi-Model Design Panel: Parallel Architecture & Spec Synthesis

Single-model planning carries a single model's blind spots—and sequential multi-round review loops can spiral into scope creep (see [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md)). A **Parallel Read-Only Design Panel** gets you cross-provider diversity *before* a single line of production code is written:

1. **Fan-out in parallel (read-only):** Run three frontier models from three providers simultaneously against the same codebase, each owning a distinct, non-overlapping specialist lens.
2. **Synthesize in one turn:** Hand all three independent memos to an orchestrator that maps **where they agree**, **where they disagree (with explicit tradeoffs)**, and a **unified, scope-bounded build roadmap**.

Because the panelists run independently in read-only mode—and never block an author in an unbounded back-and-forth—you capture sharp multi-model critique with zero appeasement bloat.

## The Inspiration

<p>
  <a href="https://x.com/geoffwoo/status/2129419543588356579">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/geoffwoo-panel-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/geoffwoo-panel-light.png">
      <img alt="Geoff Woo (@geoffwoo): rebuilding my stock trading ai with neon as orchestrator and panel of neon, astra, and fable for architecture and specs" src="assets/geoffwoo-panel-light.png" width="560">
    </picture>
  </a>
</p>

## The Panel Architecture

| Role | Default Model | Provider | Mode | Specialist Lens |
| :--- | :--- | :--- | :--- | :--- |
| **Panelist 1** | `gemini-4-neon` | Gemini | Read-only (parallel) | **System & Core Architecture** — abstractions, data flow, composability, simplification |
| **Panelist 2** | `gpt-6-astra` | OpenAI | Read-only (parallel) | **Risk, Execution & Failure Modes** — edge cases, latency/resource bounds, failure recovery |
| **Panelist 3** | `claude-fable-5-2` | Anthropic | Read-only (parallel) | **Validation & Rigor** — invariants, bias/leakage audit, verification & kill-switches |
| **Orchestrator** | `gemini-4-neon` | Gemini | Synthesis (1 turn) | **Unified Spec** — agreements, explicit disagreements, prioritized build roadmap |

> Prefer `claude-opus-5-5` or `claude-sonnet-5-5` for Panelist 3, or `gpt-6-astra` as Orchestrator? Every role is overridable via CLI flags or environment variables—no code changes needed.

---

## Run It with One Script

Use [`scripts/design-panel.sh`](scripts/design-panel.sh) to convene all three panelists in parallel and synthesize a unified spec at `.afc-design-panel/DESIGN_SPEC.md`:

```sh
./cookbook/scripts/design-panel.sh \
  --goal "Audit this codebase and propose a more rigorous architecture and implementation roadmap"
```

Customize the three domain lenses for any domain (for example, trading/quant systems, distributed infrastructure, or security-sensitive APIs):

```sh
./cookbook/scripts/design-panel.sh \
  --goal "Propose a rigorous v2 trading model architecture" \
  --lens-1 "Alpha & Macro Architecture: regime modeling, signal orthogonality, and clean pipeline boundaries" \
  --lens-2 "Portfolio Construction & Risk: expected-return calibration, convex sizing, hedging, and execution discipline" \
  --lens-3 "Validation & Statistical Rigor: lookahead/leakage audit, purged walk-forward backtesting, and live decay kill-switches" \
  --output-dir .afc-design-panel
```

### Run Inside an Isolated Sandbox (`hourglass`) or with Zero-Plaintext Keys (`varlock`)

Delegate every panelist's read-only shell commands into a network-isolated [`hourglass`](https://github.com/windstreamai/hourglass) container via `--exec-cmd`, or wrap the entire script in [Varlock](varlock-secrets.md) so API keys never touch disk:

```sh
varlock run -- ./cookbook/scripts/design-panel.sh \
  --goal "Audit authentication boundaries and propose a hardened v2 spec" \
  --no-keychain \
  --exec-cmd "./scripts/hg-exec $SANDBOX_ID .hourglass/receipts.db"
```

---

## Why This Works Well in `afc`

- **True shell-native parallelism:** Three stateless `afc run` processes execute concurrently (`&` + `wait`), each writing durable JSON snapshots and JSONL event logs under `--output-dir`.
- **Orthogonal prompts prevent groupthink:** Each panelist inspects the actual files and tests independently from its own lens before seeing any other model's opinion.
- **Explicit disagreement surfacing:** The orchestrator is instructed to preserve unresolved conflicts as concrete decision points instead of averaging them into mush.
- **Clean handoff to execution:** Once you approve `DESIGN_SPEC.md`, hand it straight to [**The Builder & The Polisher**](builder-and-polisher.md) or [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md) to build and verify.

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
