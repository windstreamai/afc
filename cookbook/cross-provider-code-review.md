# Cross-Provider Adversarial Code Review

Models reviewing their own output share the same blind spots that produced the code. Pointing a **different provider** at `git diff origin/main...HEAD` inside `afc` turns code review into a fast, repeatable, read-only gate—and because `afc` has a real shell, the reviewer doesn’t just skim the diff: it runs targeted reproducers, checks edge cases, and reports concrete findings with proof in `finish`.

## Why It Pays Off (Real Catches on `afc` Itself)

We run this exact workflow on `windstreamai/afc` before merging PRs:

- **PR #18** (`-q` quiet mode + `AFC_PROVIDER`/`AFC_MODEL`, authored by `claude-sonnet-5-5`): a 7-step read-only review by **`gpt-6.1-sol`** caught a P2 secret-hygiene bug where an invalid `AFC_PROVIDER` value was echoed to `stderr` before `SecretRedactor` could scrub it, plus a CRLF double-spacing bug and missing blank-env tests.
- **PR #23** (RFC 0002 `--exec-cmd`, `teardown()`, and `ExecGateway`): a 12-step read-only review by **`gpt-6-astra`** spun up local loopback HTTP and PTY reproducers and caught **3 P1s** (`AFC_EXEC_TOKEN` registered after cloning the redactor into the approval prompt, `SIGTERM` hanging during interactive PTY approval, and unredacted `ExecGatewayConfig` `Debug`/error diagnostics) plus **3 P2s**—all fixed and regression-tested before merge.

---

## Run a Review in One Command

Pick a provider **different from the author** (for example, if OpenAI wrote the branch, review with Gemini or Anthropic; if Anthropic or Gemini wrote it, review with OpenAI):

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 \
  -C /path/to/worktree \
  --output-dir /tmp/afc-reviews \
  --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Inspect every changed file for bugs, security/redaction leaks, edge cases, concurrency/signal hazards, and missing tests. Run read-only checks or ephemeral reproducers if helpful, confirm git status --short is clean, and report scope, actionable findings ranked P0/P1/P2 with file:line references, and an Approve / Request Changes verdict in finish."
```

Switch to Gemini or Anthropic just by changing `--provider` and `--model`:

```bash
# Review with Gemini 4 Carbon
afc run --provider gemini --model gemini-4-carbon --effort medium --retries 2 \
  -C /path/to/worktree --output-dir /tmp/afc-reviews --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Report P0/P1/P2 findings and an Approve / Request Changes verdict in finish."

# Review with Claude Opus 5.5
afc run --provider anthropic --model claude-opus-5-5 --effort medium --retries 2 \
  -C /path/to/worktree --output-dir /tmp/afc-reviews --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Report P0/P1/P2 findings and an Approve / Request Changes verdict in finish."
```

> **Tip:** Without `--yes`, `afc` prompts `[Y/n/a]` before every `exec` command so you can inspect every read-only `git diff` or test command interactively. In CI or an isolated sandbox/container (`--exec-cmd`), pass `--yes`.

---

## Ready-to-Run Script

Use [`scripts/review-pr.sh`](scripts/review-pr.sh) to review any branch against a base ref (`origin/main` by default), verify the reviewer left the working tree untouched, and save the redacted review receipt:

```bash
./cookbook/scripts/review-pr.sh /path/to/worktree
```

Override provider, model, base ref, or sandbox wrapper:

```bash
REVIEW_PROVIDER=gemini REVIEW_MODEL=gemini-4-carbon \
BASE_REF=origin/main \
  ./cookbook/scripts/review-pr.sh /path/to/worktree
```

Run with zero plaintext keys on disk via [Varlock](varlock-secrets.md):

```bash
varlock run -- ./cookbook/scripts/review-pr.sh /path/to/worktree
```

---

## Give This Pattern to a Supervising Agent

Paste this block into an `AGENTS.md` or orchestrator prompt:

````markdown
Before merging any non-trivial PR, run an independent read-only cross-provider code review using `afc` (choose a different provider than the authoring model):
```bash
afc run \
  --provider <DIFFERENT_PROVIDER> --model <AUDITOR_MODEL> \
  --effort medium --retries 2 --max-steps 15 \
  -C /path/to/worktree --output-dir /tmp/afc-reviews --yes \
  "Review git diff origin/main...HEAD. Do not modify any files. Check for correctness, security/redaction leaks, edge cases, and test gaps. Confirm git diff --quiet before calling finish with P0/P1/P2 findings and Approve or Request Changes."
```
Fix all P0 and P1 findings (and add regression tests) before merging.
````

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
