# Recursive Self-Improvement (RSI): Ship, Observe, Fix, Review, Repeat

The fastest way to harden a CLI, library, or agent harness is a tight **Observe → Scope → Implement → Cross-Provider Review → Verify** loop where `afc` fixes its own real failure modes in an isolated worktree—never blindly, always against a concrete failing symptom and an explicit test suite.

## How We Built `afc` Using `afc`

Every release of `windstreamai/afc` since `v0.1.0` used this loop:

| Release | Observed friction / fault | Authoring run (`afc`) | Verification & outcome |
| --- | --- | --- | --- |
| `v0.2.0` | Needed transport retries and pre-exec auditing | Built opt-in `--retries` and cross-provider `CommandReviewer` (PR #10) | Full offline contract suite green |
| `v0.3.1` | Verbose stdout cluttered agent-to-agent delegation | `claude-sonnet-5-5` (9 steps) shipped `-q` 3-line summary + `AFC_PROVIDER`/`AFC_MODEL` (PR #18) | Read-only `gpt-6.1-sol` review (7 steps) caught stderr redaction + CRLF bugs before merge |
| `v0.4.0` | Long-horizon benchmark exposed 4 faults: fixed shell timeout causing 50-step polling loops, NUL-byte spawn aborts, `PASS:` redaction false positives, and missing turn telemetry | `gpt-6-astra` (18 steps, 2m42s) fixed all 4 in PR #22 (zero new dependencies) | 118/118 tests green; re-run flipped a 4.8-hour real-time task from a 50-step failure to a 41-step pass |
| `v0.4.1+` | Pairwise model chemistry lab caught `claude-sonnet-5-5` `end_turn` text-only decode failure under adaptive thinking | Added `end_turn` decoding + bounded protocol reminder nudge (PR #37) | Flipped `claude-sonnet-5-5` Review 1 from crash to 2/2 P1 recall in 7.1s |

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) whenever a real workload exposes a bug or friction point:

````markdown
Run a Recursive Self-Improvement (RSI) cycle on this repository for `<OBSERVED_FAULT>`:

1. **Scope the fault:** Write down the concrete failing symptom, owned files, invariants not to break, and exact verification commands before touching code.
2. **Isolate a worktree:** Create a clean git worktree on a new feature branch (`git worktree add -b feat/<slug> ../wt-<slug> origin/main`)—never edit `main` directly.
3. **Delegate implementation via `afc`:** Run `afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --max-steps 25 -C ../wt-<slug> --output-dir /tmp/afc-rsi --yes -q` with the scoped fault spec, requiring deterministic regression tests and full build/lint/test verification.
4. **Cross-provider adversarial review:** Run a read-only `afc run` in the same worktree using a **different provider** (e.g., `anthropic/claude-sonnet-5-5` or `anthropic/claude-opus-5-5`) on `git diff origin/main...HEAD` under a P0/P1-only charter.
5. **Close the loop:** Fix any P0/P1 findings, re-verify the offline test suite, and **re-run the exact real workload that exposed `<OBSERVED_FAULT>`** before opening the PR.
````

---

## Under the Hood (`afc` Commands)

```bash
# 1. Isolate a clean worktree
git worktree add -b feat/fix-timeout ../wt-fix-timeout origin/main

# 2. Delegate scoped fix + verification
afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --max-steps 25 \
  -C ../wt-fix-timeout --output-dir /tmp/afc-rsi --yes -q \
  "$(cat TASK.md)"

# 3. Independent read-only cross-provider review (different provider!)
afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --retries 2 \
  -C ../wt-fix-timeout --output-dir /tmp/afc-rsi --yes \
  "Review git diff origin/main...HEAD against TASK.md and AGENTS.md. Do not edit files. Return P0/P1 findings and VERDICT: APPROVE or REQUEST_CHANGES in finish."
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
