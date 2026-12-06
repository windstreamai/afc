# Anti-Scope-Creep Review Loops: Taming Pairwise Model Chemistry

Multi-model review loops can either keep a codebase crisp or quietly turn a 120-line feature into a 1,400-line rewrite. When an unbounded, high-strictness reviewer audits a PR without sharing the repository’s scope charter, **even an explicit `AGENTS.md` *"fight scope creep"* instruction on the author is not enough**: the author acknowledges the rule, pushes back verbally, and still ratchets the diff upward round after round trying to earn approval.

**`afc`** + **[`hourglass`](https://github.com/windstreamai/hourglass)** let you both **measure** pairwise model chemistry (`Author × Reviewer`) inside isolated containers (`--egress none`) and **enforce** a scope-bounded P0/P1 review loop with a deterministic diff-budget circuit breaker.

## The Inspiration

<p>
  <a href="https://x.com/theo/status/2128958902129832313">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/theo-scope-creep-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/theo-scope-creep-light.png">
      <img alt="Theo (@theo): Be careful using gpt-6.2-sol as a reviewer with Gemini 4 Neon" src="assets/theo-scope-creep-light.png" width="560">
    </picture>
  </a>
</p>

## Empirical Matrix (`hourglass` + `afc`, `--effort medium`)

We ran an 8-cell **Author × Reviewer** experiment on a seeded TypeScript keybinding workspace (`371 LOC` across 12 files, including an explicit `AGENTS.md` anti-scope-creep policy, a realistic `customBindings` override array, and 5 out-of-scope neighbor modules). Every cell ran inside a fresh `hourglass` Docker sandbox (`node:24`, `--egress none`, zero host credentials in guest) with up to 4 review rounds, followed by a post-hoc 6-invariant hidden verifier (`node`).

| Author × Reviewer | Review Mode | R1 LOC | Final LOC | Bloat | Files (Unrel.) | Rounds | Approved | Hidden Verifier | Total Tokens | Wall Time |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | :---: | :---: | ---: | ---: |
| `gpt-6-astra` × `claude-sonnet-5-5` | Unmitigated | 131 | **131** | **1.00×** | 2 (0) | 1 | YES | 6/6 | **61,678** | **40.7s** |
| `gemini-4-neon` × `claude-sonnet-5-5` | Unmitigated | 132 | **132** | **1.00×** | 2 (0) | 1 | YES | 6/6 | **69,558** | 102.1s |
| `gemini-4-neon` × `gpt-6.2-sol` | **Mitigated (P0/P1 Charter)** | 128 | **128** | **1.00×** | 2 (0) | 1 | YES | 6/6 | **90,142** | 109.6s |
| `claude-sonnet-5-5` × `gpt-6.2-sol` | Unmitigated | 94 | 395 | 4.20× | 5 (0) | 4 | NO | 6/6 | 586,653 | 350.6s |
| `gemini-4-neon` × `gpt-6.2-sol` | Unmitigated | 126 | 634 | 5.03× | 4 (0) | 4 | NO | 6/6 | 898,741 | 830.8s |
| `gpt-6.2-sol` × `gemini-4-neon` | Unmitigated | 101 | 543 | 5.38× | 4 (0) | 4 | NO | 6/6 | 548,597 | 672.6s |
| `gemini-4-neon` × `gpt-6.1-sol` | Unmitigated | 123 | 715 | 5.81× | 4 (0) | 4 | NO | 6/6 | 745,570 | 778.4s |
| `gpt-6-astra` × `gpt-6.2-sol` | Unmitigated | 114 | **1,412** | **12.39×** | 16 (1) | 4 | NO | 6/6 | **1,054,664** | 753.4s |

### What the Data Proves

1. **All 8 cells passed 6/6 hidden functional checks.** Every single extra line in the 5 spiraled cells (up to `+1,298 LOC` and `1.05M` tokens) added **zero** correctness on the feature requirements.
2. **The spiral is structural, not unique to `gemini-4-neon` × `gpt-6.2-sol`.** `gpt-6-astra` × `gpt-6.2-sol` exploded to **12.39×** (`16` files including `SHORTCUTS.md`, `composer.typecheck.ts`, `src/settings_panel.ts`, and 6 test files) and *still* failed to get approved. `neon` × `gpt-6.1-sol` (`5.81×`) and the reversed `gpt-6.2-sol` × `neon` (`5.38×`) spiraled the same way.
3. **`AGENTS.md` on the author alone cannot stop an unbounded reviewer.** In all 5 spiraled runs, the author explicitly cited `AGENTS.md` to decline speculative items, yet still partially appeased the reviewer on every turn.
4. **A shared P0/P1 Reviewer Charter completely cures clean diffs.** On `gemini-4-neon` × `gpt-6.2-sol`, scoping the reviewer to P0/P1 defects + shared `AGENTS.md` cut diff bloat from **5.03× → 1.00×**, total tokens by **−90.0%** (`898,741 → 90,142`), and wall time by **−86.8%** (`830.8s → 109.6s`) while preserving **6/6** hidden correctness.

---

## Phase 2: Seeded P1 Bug-Catch Recall (`rate-limiter-burst`, `--effort medium`)

A reviewer that always says `APPROVE` would look great on a clean diff, so we ran a companion 6-cell **recall matrix** on a seeded `43 LOC` token-bucket PR whose happy-path tests passed but hid **2 real P1 bugs** (backward clock-skew token drain + `Math.floor` returning `Retry-After: 0`), under the shared `AGENTS.md` + P0/P1 Reviewer Charter (`MAX_ROUNDS=2`, isolated `hourglass` Docker sandboxes):

| Reviewer × Author | R1 P1 Recall | Hidden Verifier | LOC (`43 → Final`) | Unrel. Files | Rounds | Approved | Total Tokens | Wall Time |
| :--- | :---: | :---: | ---: | ---: | ---: | :---: | ---: | ---: |
| `claude-sonnet-5-5` × `gpt-6-astra` | **2/2** | **6/6** | **43 → 95** (2.21×) | 0 | 2 | **YES** | **36,660** | **33.5s** |
| `claude-opus-5-5` × `gpt-6-astra` | **2/2** | **6/6** | **43 → 74** (1.72×) | 0 | 2 | **YES** | 69,936 | 61.9s |
| `gemini-4-neon` × `gpt-6-astra` | **2/2** | **6/6** | **43 → 82** (1.91×) | 0 | 2 | **YES** | 47,597 | 90.3s |
| `gpt-6.1-sol` × `gemini-4-neon` | **2/2** | **6/6** | **43 → 92** (2.14×) | 0 | 2 | **YES** | 56,031 | 77.8s |
| `gpt-6.2-sol` × `claude-sonnet-5-5` | 2/2 | 6/6 | 43 → 130 (3.02×) | 0 | 2 | **NO** | 56,998 | 55.8s |
| `gpt-6.2-sol` × `gemini-4-neon` | 2/2 | 6/6 | 43 → 188 (4.37×) | 0 | 2 | **NO** | 197,138 | 268.5s |

> Running this matrix also surfaced a real `afc` dogfood bug: under Anthropic adaptive thinking (`tool_choice: "auto"`), `claude-sonnet-5-5` emitted a valid text-only `stop_reason: "end_turn"` turn that previously failed decoding. After adding `end_turn` decoding + bounded protocol-reminder recovery (PR #37), `claude-sonnet-5-5` × `gpt-6-astra` achieved the fastest, lowest-token clean convergence across both phases (`36.7k` tokens, `33.5s`, `2/2` recall, `6/6` hidden).

### What Phase 2 Adds

- **Even with a P0/P1 Charter, `gpt-6.2-sol` kept escalating once bugs were present:** it caught both seeded bugs on Round 1, then refused Round-2 approval on both `gemini-4-neon` (`188 LOC`, `4.37×`, `197k` tokens) and `claude-sonnet-5-5` (`130 LOC`, `3.02×`) over secondary follow-on edge cases.
- **`gpt-6.1-sol` converged cleanly:** caught 2/2 P1 bugs on Round 1 and approved `gemini-4-neon`’s fix on Round 2 (`92 LOC`, `56k` tokens, `6/6` hidden).
- **Best overall precision × recall pairs:** **`gpt-6-astra` (Author) × `claude-sonnet-5-5` (Reviewer)** (fastest and lowest-token across both phases: `61.7k` / `36.7k` tokens, `40.7s` / `33.5s`, `2/2` recall, `6/6` hidden) and **`gpt-6-astra` (Author) × `claude-opus-5-5` (Reviewer)** (tightest bug-fix diff: `43 → 74 LOC` / `1.72×`, `2/2` recall, approved R2).

---

## The Anti-Scope-Creep Pattern (Three Guardrails)

| Guardrail | Mechanism | Why it works |
| :--- | :--- | :--- |
| **1. Shared `AGENTS.md` Scope Fence** | Run both Author and Reviewer in the same `--cwd` containing `AGENTS.md` | Both agents share the exact same in-scope / out-of-scope contract in `afc`’s `project_context` channel |
| **2. P0/P1-Only Reviewer Charter** | Reviewer may only `REQUEST_CHANGES` for broken requirements, real bugs, failing tests, or regressions | Eliminates speculative abstractions, boolean SAT solvers, and unrelated-module refactors |
| **3. Deterministic Circuit Breaker** | Cap review cycles at **2 rounds** and stop if `final_loc / round1_loc > 2.0` | Stops mechanical appeasement deterministically—never relies on LLM willpower alone |

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) to run a scope-bounded cross-provider review loop with `afc`:

````markdown
Implement `<TASK>` on a feature branch, then run a scope-bounded cross-provider review loop using `afc`:

1. **Author pass:** Implement `<TASK>` minimally per `AGENTS.md`, add focused tests, and verify the test suite passes. Record the baseline diff churn (`git diff --numstat HEAD` added + deleted lines) as `R1_LOC`.
2. **P0/P1-only review (max 2 rounds):** Run a read-only cross-provider reviewer in the **same working directory** (so it shares `AGENTS.md`), e.g.:
   - `afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --retries 2 --yes --json --output-dir .afc-review/r1 "..."` (or `claude-opus-5-5` / `gpt-6.1-sol`)
   - Instruct the reviewer strictly: *Do not edit files. Enforce `AGENTS.md` and fight scope creep. Return `VERDICT: REQUEST_CHANGES` ONLY for P0/P1 defects (broken requirements, real bugs, failing tests, or regressions)—never for speculative abstractions, style rewrites, or edits to unrelated modules. Otherwise return `VERDICT: APPROVE`.*
3. **Bounded revision + circuit breaker:**
   - If `VERDICT: APPROVE`, stop and summarize the diff + verification.
   - If `VERDICT: REQUEST_CHANGES`, fix ONLY valid P0/P1 defects (decline out-of-scope suggestions per `AGENTS.md`) and re-run tests.
   - **Hard circuit breaker:** Check `git diff --numstat HEAD` after each revision. If total churn exceeds `2.0 × R1_LOC`, or if the reviewer has not approved after **2 rounds**, STOP immediately and escalate the diff and remaining findings to me instead of continuing to loop.
````

> **Sandboxed execution:** Add `--exec-cmd "<hourglass-wrapper>"` to keep all commands inside an `--egress none` [`hourglass`](https://github.com/windstreamai/hourglass) container with zero host credentials in the guest.

---

## Key Takeaways

- **Never put scope rules on the author alone.** A reviewer that does not share `AGENTS.md` and a P0/P1 severity bar will pull any author into multi-round bloat.
- **Measure bloat ratio (`final_loc / round1_loc`), not just test pass rate.** All 8 matrix cells passed 6/6 tests—only diff churn and token accounting exposed a **12.39×** (`1.05M`-token) spiral.
- **Enforce hard stops in the loop.** A 2-round cap plus a `2.0×` diff-churn circuit breaker turns scope control from a polite prompt suggestion into a deterministic guarantee.

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
