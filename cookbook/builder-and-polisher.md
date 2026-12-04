# The Builder & The Polisher: Build from Zero, Then Hand Off to Neon

Greenfield implementation and polish are two completely different cognitive tasks. Asking a single model to scaffold a complete working v1 **and** obsess over performance bottlenecks, UI layout, and crisp microcopy usually leaves one half undercooked.

With **`afc`**, you can separate the two passes cleanly: let a strong greenfield builder ship a tested, end-to-end v1 first, then hand the exact working directory to **`gemini-4-neon`** for a dedicated polish pass—while preserving every passing test.

## The Inspiration

<p>
  <a href="https://x.com/buildwithhassan/status/2128648627384209465">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/hassan-polisher-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/hassan-polisher-light.png">
      <img alt="Hassan (@buildwithhassan): Gemini Neon shines as a fixer and polisher on existing code — let another model build v1 from zero, then bring Neon in after to make it good" src="assets/hassan-polisher-light.png" width="560">
    </picture>
  </a>
</p>

## Why This Pattern Works

| Stage | Model | What it owns |
| --- | --- | --- |
| **1. The Builder** | `gpt-6-astra` *(or `claude-sonnet-5-5` / `claude-opus-5-5`)* | Ships a complete, end-to-end working v1 from zero with real tests, error handling, and zero stubbed-out corners |
| **2. The Polisher** | `gemini-4-neon` | Profiles and fixes slow paths, tightens UI layout and responsiveness, rewrites awkward copy, and removes rough edges without breaking v1 tests |
| **3. Regression Check** *(optional)* | `gpt-6.1-sol` *(read-only)* | Reviews `git diff` from the polish pass to confirm no features were quietly dropped and all tests still pass |

---

## Run It Step by Step

Start from a clean feature branch or worktree with `OPENAI_API_KEY` (or `ANTHROPIC_API_KEY`) and `GEMINI_API_KEY` configured (or injected via [Varlock](varlock-secrets.md)):

```bash
REPO=/path/to/worktree
SPEC="Build a local SQLite-backed bookmarks web app with instant search, tag filtering, keyboard shortcuts, and integration tests."
RUNS=/tmp/afc-builder-polisher
```

### Stage 1 — Build a complete, tested v1 from zero

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes -q \
  "Build v1 end to end: $SPEC. Do not leave placeholder stubs or half-wired flows. Add automated tests covering core paths, run the full build and test suite, and report exact verification output in finish."
```

*(Prefer Anthropic for greenfield builds? Swap `--provider anthropic --model claude-sonnet-5-5` or `claude-opus-5-5`.)*

### Stage 2 — Hand the working repo to Neon to polish it

```bash
afc run \
  --provider gemini --model gemini-4-neon \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes -q \
  "Inspect the existing working implementation in this repo and run a focused polish pass: (1) find and eliminate slow paths, redundant renders, or N+1 queries, (2) tighten UI hierarchy, spacing, states, and awkward copy/labels, (3) clean up rough edge cases without removing features. Run the full build and test suite after your edits and report before/after improvements and exact verification output in finish."
```

### Stage 3 — Optional fast regression check (read-only)

```bash
afc run \
  --provider openai --model gpt-6.1-sol \
  --effort medium --retries 2 \
  -C "$REPO" --output-dir "$RUNS" --yes \
  "Inspect git diff from the polish pass. Do not edit any files. Confirm no functionality was dropped, check for regressions, verify tests pass, and report an Approve / Request Changes verdict in finish."
```

---

## Ready-to-Run Script

Use [`scripts/builder-and-polisher.sh`](scripts/builder-and-polisher.sh) to run the build-then-polish handoff in one command (it commits a local checkpoint after Stage 1 so you can diff Neon’s polish pass cleanly):

```bash
./cookbook/scripts/builder-and-polisher.sh \
  /path/to/worktree \
  "Build a local SQLite-backed bookmarks web app with instant search, tag filtering, and tests."
```

Swap the builder to Claude or run inside a container with keys kept strictly on the host:

```bash
BUILDER_PROVIDER=anthropic BUILDER_MODEL=claude-sonnet-5-5 \
AFC_EXEC_CMD="docker exec -i devbox /bin/bash -c" \
  ./cookbook/scripts/builder-and-polisher.sh /path/to/worktree "Build ..."
```

Or run with zero plaintext keys on disk via [Varlock](varlock-secrets.md):

```bash
varlock run -- ./cookbook/scripts/builder-and-polisher.sh /path/to/worktree "Build ..."
```

---

## Give This Pattern to a Supervising Agent

Paste this snippet into an orchestrator prompt or `AGENTS.md`:

````markdown
For greenfield features or apps that need high craft, run a 2-pass `afc` handoff in a clean worktree:
1. Build a complete, tested v1 from zero with `afc run --provider openai --model gpt-6-astra --yes -q` (or Anthropic `claude-sonnet-5-5` / `claude-opus-5-5`). Commit a local v1 checkpoint.
2. Run a dedicated polish pass with `afc run --provider gemini --model gemini-4-neon --yes -q` targeting slow paths, UI/UX tightness, copy clarity, and rough edge cases while keeping all tests green.
3. Inspect `git diff` (or run a read-only `gpt-6.1-sol` check) before squashing/merging.
````

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
