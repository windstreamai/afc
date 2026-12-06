# Cross-Provider Adversarial Code Review

Point a **different provider** at `git diff origin/main...HEAD` via `afc` for a read-only review that runs real reproducers and catches bugs the authoring model missed.

**Real catches on `windstreamai/afc`:**
- **PR #18** (`claude-sonnet-5-5` author): read-only `gpt-6.1-sol` review caught an unredacted `stderr` echo of invalid `AFC_PROVIDER`, a CRLF double-spacing bug, and missing blank-env tests.
- **PR #23** (RFC 0002 `--exec-cmd` + `ExecGateway`): read-only `gpt-6-astra` review ran local loopback HTTP and PTY reproducers and caught **3 P1s** (`AFC_EXEC_TOKEN` redaction ordering, `SIGTERM` PTY hang, unredacted `Debug` output) plus **3 P2s**.

## Reference: `afc` Pattern

```bash
afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --retries 2 --yes \
  "Review git diff origin/main...HEAD against AGENTS.md. Do not modify files. Report P0/P1/P2 findings with file:line references and VERDICT: APPROVE or REQUEST_CHANGES in finish."
```

## Tell Your Agent

```text
Use `afc` to run an independent read-only code review of `git diff origin/main...HEAD` with a different provider than what wrote this branch (e.g., `claude-sonnet-5-5`, `claude-opus-5-5`, or `gpt-6.1-sol`). Have it check bugs, security/redaction leaks, edge cases, and test gaps—running read-only reproducers if helpful—and report P0/P1/P2 findings for us to triage before merging.
```

## Explore more with AFC

- **Guard against bloat:** *"Restrict blocking findings to P0/P1 defects per `AGENTS.md` (see [Anti-Scope-Creep Review Loops](anti-scope-creep-review.md))."*
- **Get a second opinion:** *"Run a parallel review with `gemini-4-neon` as well and compare findings."*
- **Interactive approval:** *"Skip `--yes` so I can approve each shell command interactively."*
- **Verify clean tree:** *"Confirm `git status --short` is untouched after the review."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
