# The Multi-Model Design Panel: Parallel Architecture & Spec Synthesis

Single-model planning carries a single model’s blind spots—and sequential multi-round review loops can spiral into scope creep (see [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md)). A **Parallel Read-Only Design Panel** gets you cross-provider diversity *before* a single line of production code is written:

1. **Fan-out in parallel (read-only):** Your agent launches three frontier models from three providers simultaneously against the same codebase via `afc run`, each owning an orthogonal specialist lens.
2. **Synthesize in one pass:** Your agent reads all three independent memos and writes a unified `DESIGN_SPEC.md` capturing **agreements**, **explicit disagreements/tradeoffs**, a **scoped build roadmap**, and **non-goals**.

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
| **Panelist 3** | `claude-fable-5-2` *(or `claude-opus-5-5`)* | Anthropic | Read-only (parallel) | **Validation & Rigor** — invariants, bias/leakage audit, verification & kill-switches |
| **Orchestrator** | *Your coding agent* *(or `afc`)* | Any | Synthesis | **Unified Spec** — agreements, explicit disagreements, prioritized build roadmap |

---

## Tell Your Agent

Paste these instructions into your coding agent (or save them in `AGENTS.md`) and replace `<GOAL>` with what you are designing:

````markdown
Convene a 3-model read-only Design Panel using `afc` to audit this repository and design `<GOAL>`:

1. Run three read-only `afc run` processes **in parallel** against this repo (`--effort medium --retries 2 --max-steps 10 --yes --json --output-dir .afc-design-panel/panel-<n>`), each with a distinct specialist lens and strict instruction NOT to edit any files:
   - **Panelist 1 (`--provider gemini --model gemini-4-neon`)** — *System & Core Architecture*: abstractions, boundaries, data flow, and opportunities to simplify without losing rigor.
   - **Panelist 2 (`--provider openai --model gpt-6-astra`)** — *Risk, Execution & Failure Modes*: subtle edge cases, concurrency/performance bounds, failure recovery, and operational discipline.
   - **Panelist 3 (`--provider anthropic --model claude-fable-5-2`, or `claude-opus-5-5`)** — *Validation & Rigor*: invariants, data/bias leakage audit, deterministic verification gates, and kill-switches.
   *(Adapt the three lenses to the domain of `<GOAL>`—e.g. Alpha/Macro, Portfolio/Risk, and Validation/Statistical Rigor for a trading system.)*
2. Verify `git status --short` is unchanged after all three panelists finish.
3. Read all three panelists’ `finish.summary` outputs and synthesize `.afc-design-panel/DESIGN_SPEC.md` with four sections:
   - **Where the Panel Agrees** (high-confidence decisions backed by 2–3 panelists)
   - **Where the Panel Disagrees & Recommended Tradeoffs** (preserve real tensions and make an explicit call)
   - **Unified Build Roadmap** (ordered, tightly scoped milestones with target files and verification commands)
   - **Explicit Non-Goals** (scope fences to prevent over-engineering during implementation)
4. Present a concise summary of the spec and ask for my approval before writing any code.
````

> **Optional hardening:** Tell your agent to add `--exec-cmd "<sandbox-wrapper>"` (for network-isolated [`hourglass`](https://github.com/windstreamai/hourglass) containers) or prefix each `afc run` with `varlock run --` + `--no-keychain` for [zero-plaintext credentials](varlock-secrets.md).

---

## Under the Hood (`afc` Commands)

Here is the exact stateless `afc` invocation pattern your agent runs in parallel:

```bash
mkdir -p .afc-design-panel

afc run --provider gemini --model gemini-4-neon --effort medium --retries 2 --max-steps 10 \
  --output-dir .afc-design-panel/panel-1 --yes --json \
  "Read-only audit (System & Core Architecture lens): inspect the repo for <GOAL>. Do not edit files. Cite concrete file paths and return P0/P1/P2 architectural recommendations and non-goals in finish." \
  > .afc-design-panel/panel-1.json &

afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --max-steps 10 \
  --output-dir .afc-design-panel/panel-2 --yes --json \
  "Read-only audit (Risk, Execution & Failure Modes lens): inspect the repo for <GOAL>. Do not edit files. Cite concrete file paths and return P0/P1/P2 execution/risk recommendations and non-goals in finish." \
  > .afc-design-panel/panel-2.json &

afc run --provider anthropic --model claude-fable-5-2 --effort medium --retries 2 --max-steps 10 \
  --output-dir .afc-design-panel/panel-3 --yes --json \
  "Read-only audit (Validation & Rigor lens): inspect the repo for <GOAL>. Do not edit files. Cite concrete file paths and return P0/P1/P2 validation/invariant recommendations and non-goals in finish." \
  > .afc-design-panel/panel-3.json &

wait
```

Once you approve `DESIGN_SPEC.md`, hand it straight to [**The Builder & The Polisher**](builder-and-polisher.md) or [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md) to build and verify.

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
