# The Chainsaw & The Lead: Multi-Model Code Simplification

One of the biggest advantages of a stateless, multi-provider CLI like **`afc`** is that you are never locked into a single model’s temperament. Your coding agent can orchestrate a bold simplifier, a rigorous Lead Architect, and a decisive implementer in four clean `afc run` calls—each receiving only the workspace, the previous artifact, and a bounded `exec` + `finish` loop.

## The Inspiration

<p>
  <a href="https://x.com/spyced/status/2128678858484256942">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/spyced-chainsaw-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/spyced-chainsaw-light.png">
      <img alt="Jonathan Ellis (@spyced): Fable is ridiculously smart, just (like Opus) overcautious — showing Neon's chainsaw plan unlocks seven ways to make it better" src="assets/spyced-chainsaw-light.png" width="560">
    </picture>
  </a>
</p>

<p>
  <a href="https://x.com/KomaTypedCode/status/2128727511550853283">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/koma-lead-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/koma-lead-light.png">
      <img alt="Koma (@KomaTypedCode): Add Astra there, and make Fable the Lead, and watch how Fable suddenly becomes 10x better" src="assets/koma-lead-light.png" width="560">
    </picture>
  </a>
</p>

## Why This Pattern Works

Different frontier models fail in opposite directions:

| Role | Model | Strength | Failure mode on its own |
| --- | --- | --- | --- |
| **1. The Chainsaw** | `gemini-4-neon` | Spots structural bloat and proposes radical deletions | Can trim an invariant or edge case too aggressively |
| **2. The Lead Architect** | `claude-fable-5-2` *(or `claude-opus-5-5`)* | Deep architectural taste, edge-case rigor, seven ways to sharpen a plan | Overcautious when asked cold ("it's already close to optimal") |
| **3. The Builder** | `gpt-6-astra` | Executes multi-file refactors cleanly and verifies tests | Needs a crisp target architecture rather than an open-ended critique |

Handing **Fable** a bold concrete plan from **Neon** breaks the initial inertia—Fable immediately shifts from defending the status quo to elevating the redesign. Giving Fable explicit **Lead** authority and handing the refined plan to **Astra** turns that architecture into verified code.

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) and point `<TARGET>` at the over-abstracted module or directory you want simplified:

````markdown
Run the 3-model "Chainsaw & Lead" simplification pipeline on `<TARGET>` using `afc` in a clean feature branch or worktree (saving receipts under `.afc-chainsaw/`):

1. **Stage 1 — The Chainsaw (plan only):** Run `afc run --provider gemini --model gemini-4-neon --effort medium --retries 2 --output-dir .afc-chainsaw --yes -q` instructing it NOT to edit source files and to write an aggressive simplification plan to `.afc-plan-neon.md` deleting unnecessary indirection, wrapper layers, and boilerplate while preserving external behavior.
2. **Stage 2 — The Lead Architect (sharpen plan):** Run `afc run --provider anthropic --model claude-fable-5-2 --effort medium --retries 2 --output-dir .afc-chainsaw --yes -q` (or `claude-opus-5-5`) as Lead Architect to inspect `<TARGET>` alongside `.afc-plan-neon.md`, preserve the bold simplification, catch any broken invariants or edge cases, and write the final implementation spec to `.afc-plan-lead.md`.
3. **Stage 3 — The Builder (implement & verify):** Run `afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --output-dir .afc-chainsaw --yes -q` to implement `.afc-plan-lead.md` against `<TARGET>` and run the full build, lint, and test suite.
4. **Stage 4 — Lead final review (read-only):** Run a read-only `afc run` with the Lead model on `git diff` against `.afc-plan-lead.md` for P0/P1 invariants and regressions. Fix any P0/P1 findings, remove temporary `.afc-plan-*.md` files once approved, and report before/after line counts and test results.
````

---

## Under the Hood (`afc` Commands)

Here are the exact four `afc` invocations your agent runs:

```bash
# Stage 1 — Neon writes the chainsaw plan (no source edits)
afc run --provider gemini --model gemini-4-neon --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-chainsaw --yes -q \
  "Inspect $TARGET. Do NOT edit source files. Write an aggressive simplification plan to .afc-plan-neon.md deleting unnecessary indirection and boilerplate while preserving external behavior."

# Stage 2 — Fable (Lead Architect) sharpens the plan
afc run --provider anthropic --model claude-fable-5-2 --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-chainsaw --yes -q \
  "You are the Lead Architect. Inspect $TARGET alongside .afc-plan-neon.md. Do NOT edit source files. Keep the bold simplification, catch broken invariants or edge cases, and write the final spec to .afc-plan-lead.md."

# Stage 3 — Astra implements and verifies
afc run --provider openai --model gpt-6-astra --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-chainsaw --yes -q \
  "Implement .afc-plan-lead.md against $TARGET, run the full build/lint/test suite, and report exact verification output in finish."

# Stage 4 — Lead read-only cross-check
afc run --provider anthropic --model claude-fable-5-2 --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-chainsaw --yes \
  "As Lead Architect, review git diff against .afc-plan-lead.md. Do not edit files. Report P0/P1 findings and Approve or Request Changes in finish."
```

Inspect every stage’s redacted receipt, token usage, and charter provenance afterward:

```bash
for f in /tmp/afc-chainsaw/*.json; do afc inspect "$f" -q; done
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
