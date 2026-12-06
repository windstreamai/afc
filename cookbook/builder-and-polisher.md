# The Builder & The Polisher: Build from Zero, Then Hand Off to Neon

Greenfield implementation and polish are two completely different cognitive tasks. Asking a single model to scaffold a complete working v1 **and** obsess over performance bottlenecks, UI layout, and crisp microcopy usually leaves one half undercooked.

With **`afc`**, your coding agent can separate the two passes cleanly: let a strong greenfield builder ship a tested, end-to-end v1 first, commit a clean checkpoint, and then hand the exact working tree to **`gemini-4-neon`** for a dedicated polish pass—while preserving every passing test.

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
| **3. Regression Check** *(optional)* | `claude-sonnet-5-5` or `gpt-6.1-sol` *(read-only)* | Reviews `git diff` from the polish pass to confirm no features were quietly dropped and all tests still pass |

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) for greenfield features or apps that need high craft:

````markdown
Build `<SPEC>` using the 2-pass "Builder & Polisher" `afc` workflow on a clean feature branch (saving receipts in `.afc-builder-polisher/`):

1. **Pass 1 — Build v1 from zero:** Run `afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --output-dir .afc-builder-polisher --yes -q` (or `--provider anthropic --model claude-sonnet-5-5`) to build a complete, end-to-end working v1 with automated tests and zero placeholder stubs. Verify the build and test suite pass, then make a local checkpoint commit (`v1 baseline`).
2. **Pass 2 — Hand off to Neon to polish:** Run `afc run --provider gemini --model gemini-4-neon --effort medium --retries 2 --output-dir .afc-builder-polisher --yes -q` against the working repo to:
   - Eliminate slow paths, redundant renders, or N+1 queries
   - Tighten UI hierarchy, spacing, states, and awkward copy/labels
   - Smooth rough edge cases without dropping any v1 functionality
   Require it to keep the full build and test suite green and summarize before/after improvements.
3. **Pass 3 — Quick regression check (read-only):** Inspect `git diff` against the v1 checkpoint (or run a read-only `afc run --provider anthropic --model claude-sonnet-5-5` P0/P1 check) to verify no features were lost before presenting the finished branch.
````

---

## Under the Hood (`afc` Commands)

```bash
# Stage 1 — Greenfield Builder ships tested v1
afc run --provider openai --model gpt-6-astra --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-builder-polisher --yes -q \
  "Build v1 end to end: $SPEC. No placeholder stubs. Add automated tests covering core paths, run build and tests, and report verification in finish."

# Stage 2 — Gemini 4 Neon polishes the working repo
afc run --provider gemini --model gemini-4-neon --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-builder-polisher --yes -q \
  "Run a focused polish pass on this working repo: eliminate slow paths, tighten UI hierarchy and copy, fix rough edge cases without dropping features, keep all tests green, and report before/after improvements in finish."

# Stage 3 — Optional read-only regression check
afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --retries 2 \
  -C "$REPO" --output-dir /tmp/afc-builder-polisher --yes \
  "Inspect git diff from the polish pass. Do not edit files. Confirm no v1 features were dropped and tests pass; report P0/P1 findings and Approve or Request Changes in finish."
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
