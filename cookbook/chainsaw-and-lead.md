# The Chainsaw & The Lead: Multi-Model Code Simplification

One of the biggest advantages of a stateless, multi-provider CLI like **`afc`** is that you are never locked into a single model’s temperament. You can pair a bold simplifier, a rigorous Lead Architect, and a decisive implementer in four shell commands—each receiving only the workspace, the previous artifact, and a bounded `exec` + `finish` loop.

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

## Run It Step by Step

Start from a clean feature branch or worktree, with `GEMINI_API_KEY`, `ANTHROPIC_API_KEY`, and `OPENAI_API_KEY` configured (or loaded via [Varlock](varlock-secrets.md) / macOS Keychain):

```bash
REPO=/path/to/worktree
TARGET="src/legacy_engine/"
RUNS=/tmp/afc-chainsaw
```

### Stage 1 — Neon takes a chainsaw to it (plan only)

```bash
afc run \
  --provider gemini --model gemini-4-neon \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes -q \
  "Inspect $TARGET. Do NOT edit source files. Write an aggressive simplification plan to .afc-plan-neon.md that deletes unnecessary indirection, wrapper layers, and boilerplate while preserving external behavior. List exact files to change and tests to run."
```

### Stage 2 — Fable acts as Lead Architect and sharpens the plan

```bash
afc run \
  --provider anthropic --model claude-fable-5-2 \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes -q \
  "You are the Lead Architect. Inspect $TARGET alongside Neon's chainsaw simplification plan in .afc-plan-neon.md. Do NOT edit source files. Keep the bold structural simplification, catch any broken invariants or missed edge cases, improve the design where it can be cleaner, and write the final implementation spec for the builder to .afc-plan-lead.md."
```

*(If your Anthropic account does not have `claude-fable-5-2` enabled, substitute `--model claude-opus-5-5`.)*

### Stage 3 — Astra implements the Lead's spec and verifies

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes -q \
  "Implement the Lead Architect's specification in .afc-plan-lead.md against $TARGET. Keep changes focused on the spec, run the full build, lint, and test suite, and report exact verification output in finish. Remove temporary .afc-plan-*.md files only if requested."
```

### Stage 4 — Lead & Chainsaw final cross-check (read-only)

```bash
afc run \
  --provider anthropic --model claude-fable-5-2 \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes \
  "As Lead Architect, review git diff against .afc-plan-lead.md. Do not edit any files. Verify invariants, edge cases, and test coverage; report actionable findings (P0/P1/P2) and an Approve / Request Changes verdict in finish."
```

---

## Ready-to-Run Script

Use [`scripts/chainsaw-and-lead.sh`](scripts/chainsaw-and-lead.sh) to run all four stages in one command:

```bash
./cookbook/scripts/chainsaw-and-lead.sh /path/to/worktree "src/legacy_engine/"
```

Run it inside a container while keeping all three provider API keys strictly on the host via `--exec-cmd`:

```bash
AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c" \
  ./cookbook/scripts/chainsaw-and-lead.sh /path/to/worktree "src/legacy_engine/"
```

Override models or effort with environment variables:

```bash
CHAINSAW_MODEL=gemini-4-neon \
LEAD_MODEL=claude-opus-5-5 \
BUILDER_MODEL=gpt-6-astra \
EFFORT=high \
  ./cookbook/scripts/chainsaw-and-lead.sh /path/to/worktree "src/legacy_engine/"
```

---

## Give This Pattern to a Supervising Agent

Paste this snippet into an orchestrator prompt or `AGENTS.md`:

````markdown
When asked to simplify complex or over-abstracted code, run the 3-model `afc` pipeline in a clean worktree:
1. Run `afc run --provider gemini --model gemini-4-neon --yes -q` (plan only) to write an aggressive chainsaw simplification plan to `.afc-plan-neon.md`.
2. Run `afc run --provider anthropic --model claude-fable-5-2 --yes -q` as Lead Architect to critique and elevate `.afc-plan-neon.md` into `.afc-plan-lead.md`.
3. Run `afc run --provider openai --model gpt-6-astra --yes -q` to implement `.afc-plan-lead.md` and run the full test/lint suite.
4. Run a read-only `afc run` review with the Lead model on `git diff`, then delete `.afc-plan-*.md` once approved.
````

---

## Inspecting Every Stage Afterward

Every stage writes a redacted `<run_id>.json` snapshot and `<run_id>.events.jsonl` log into `$RUNS`, including exact model receipts, token usage, and charter SHA-256 provenance:

```bash
for f in /tmp/afc-chainsaw/*.json; do
  echo "=== $(basename "$f") ==="
  afc inspect "$f" -q
done
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
