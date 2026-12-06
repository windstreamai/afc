# Cross-Provider Adversarial Code Review

Models reviewing their own output share the same blind spots that produced the code. Pointing a **different provider** at `git diff origin/main...HEAD` inside `afc` turns code review into a fast, repeatable, read-only gate—and because `afc` has a real shell, the reviewer doesn’t just skim the diff: it runs targeted reproducers, checks edge cases, and reports concrete findings with proof in `finish`.

## Why It Pays Off (Real Catches on `afc` Itself)

We run this exact workflow on `windstreamai/afc` before merging PRs:

- **PR #18** (`-q` quiet mode + `AFC_PROVIDER`/`AFC_MODEL`, authored by `claude-sonnet-5-5`): a 7-step read-only review by **`gpt-6.1-sol`** caught a P2 secret-hygiene bug where an invalid `AFC_PROVIDER` value was echoed to `stderr` before `SecretRedactor` could scrub it, plus a CRLF double-spacing bug and missing blank-env tests.
- **PR #23** (RFC 0002 `--exec-cmd`, `teardown()`, and `ExecGateway`): a 12-step read-only review by **`gpt-6-astra`** spun up local loopback HTTP and PTY reproducers and caught **3 P1s** (`AFC_EXEC_TOKEN` registered after cloning the redactor into the approval prompt, `SIGTERM` hanging during interactive PTY approval, and unredacted `ExecGatewayConfig` `Debug`/error diagnostics) plus **3 P2s**—all fixed and regression-tested before merge.

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) to make cross-provider review your default pre-merge gate:

````markdown
Before opening or merging any non-trivial PR, run an independent read-only cross-provider code review using `afc` (pick a **different provider** than the model that wrote the code):

1. Run `afc run --provider <DIFFERENT_PROVIDER> --model <AUDITOR_MODEL> --effort medium --retries 2 --max-steps 15 --output-dir .afc-reviews --yes` against the repo root (so the reviewer shares `AGENTS.md`).
   - Good defaults: `anthropic/claude-sonnet-5-5` or `anthropic/claude-opus-5-5` when OpenAI or Gemini authored the diff; `openai/gpt-6.1-sol` or `openai/gpt-6-astra` when Anthropic or Gemini authored the diff; `gemini/gemini-4-neon` when OpenAI or Anthropic authored the diff.
2. Instruct the reviewer strictly:
   - Inspect `git diff origin/main...HEAD` and relevant changed files. Do **not** modify any files.
   - Check for bugs, security/redaction leaks, edge cases, concurrency/signal hazards, and missing tests; run read-only checks or ephemeral reproducers if helpful.
   - Enforce `AGENTS.md` and fight scope creep: return `VERDICT: REQUEST_CHANGES` only for real P0/P1 defects, otherwise `VERDICT: APPROVE`.
3. Confirm `git status --short` is unchanged after the review finishes.
4. Fix all valid P0/P1 findings (with regression tests), re-run the test suite, and report the review verdict and fixes before merging.
````

> **Tip:** Omit `--yes` when running `afc` interactively yourself so `afc` prompts `[Y/n/a]` before every shell command. In an isolated sandbox (`--exec-cmd`) or agent delegation, pass `--yes`.

---

## Under the Hood (`afc` Commands)

```bash
# Review with Claude Sonnet 5.5
afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --retries 2 \
  -C /path/to/worktree --output-dir /tmp/afc-reviews --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Inspect every changed file for bugs, security/redaction leaks, edge cases, and missing tests. Report P0/P1/P2 findings with file:line references and VERDICT: APPROVE or REQUEST_CHANGES in finish."

# Or review with OpenAI GPT-6.1 Sol / Gemini 4 Neon
afc run --provider openai --model gpt-6.1-sol --effort medium --retries 2 \
  -C /path/to/worktree --output-dir /tmp/afc-reviews --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Report P0/P1/P2 findings and VERDICT: APPROVE or REQUEST_CHANGES in finish."
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
