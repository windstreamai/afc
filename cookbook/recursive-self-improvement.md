# Recursive Self-Improvement (RSI): Ship, Observe, Fix, Review, Repeat

The fastest way to harden a CLI, library, or agent harness is a tight **Observe → Scope → Implement → Cross-Provider Review → Verify** loop where `afc` fixes its own real failure modes in an isolated worktree—never blindly, always against a concrete failing symptom and an explicit test suite.

## How We Built `afc` Using `afc`

Every minor release of `windstreamai/afc` since `v0.1.0` used this loop:

| Release | Observed friction / fault | Authoring run (`afc`) | Verification & outcome |
| --- | --- | --- | --- |
| `v0.2.0` | Needed transport retries and pre-exec auditing | Built opt-in `--retries` and cross-provider `CommandReviewer` (PR #10) | Full offline contract suite green |
| `v0.3.1` | Verbose stdout cluttered agent-to-agent delegation | `claude-sonnet-5-5` (9 steps) shipped `-q` 3-line summary + `AFC_PROVIDER`/`AFC_MODEL` (PR #18) | Read-only `gpt-6.1-sol` review (7 steps) caught stderr redaction + CRLF bugs before merge |
| `v0.4.0` | Long-horizon benchmark exposed 4 faults: fixed shell timeout causing 50-step polling loops, NUL-byte spawn aborts, `PASS:` redaction false positives, and missing turn telemetry | `gpt-6-astra` (18 steps, 2m42s) fixed all 4 in PR #22 (zero new dependencies) | 118/118 tests green; re-run flipped a 4.8-hour real-time task from a 50-step failure to a 41-step pass |

---

## The 4-Step RSI Loop

### Step 1 — Capture a concrete symptom (not a vague wish)

Write down the exact failing behavior, owned files, invariants not to break, and exact verification commands (e.g., as a GitHub issue or local `TASK.md`):

```text
Fault: Fixed 60s shell timeout forces polling loops on long builds/waits.
Owned files: crates/afc-core/src/exec.rs, crates/afc-core/src/protocol.rs, crates/afc/src/main.rs
Invariants:
- Operator ceiling (--max-exec-timeout-secs) strictly clamps model requests.
- Zero new external Cargo dependencies.
Verify:
- cargo +stable fmt --all -- --check
- cargo +stable clippy --workspace --all-targets --offline -- -D warnings
- cargo +stable test --workspace --offline
```

### Step 2 — Isolate a clean git worktree and delegate the fix

Never run autonomous edits on `main`. Spin up a fresh worktree and let `afc` implement and verify the fix with `-q` (strict 3-line stdout):

```bash
git worktree add -b feat/fix-timeout ../wt-fix-timeout origin/main

afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 --max-steps 25 \
  -C ../wt-fix-timeout --output-dir /tmp/afc-rsi --yes -q \
  "$(cat TASK.md)"
```

### Step 3 — Cross-provider adversarial review (different provider!)

Have a **different provider** inspect `git diff origin/main...HEAD` read-only and surface any P0/P1/P2 bugs before you open or merge the PR (see [Cross-Provider Adversarial Code Review](cross-provider-code-review.md)):

```bash
REVIEW_PROVIDER=gemini REVIEW_MODEL=gemini-4-carbon \
  ./cookbook/scripts/review-pr.sh ../wt-fix-timeout origin/main
```

If the reviewer flags P0/P1 issues, feed those exact findings straight back to the builder in the same worktree and re-verify.

### Step 4 — Re-run the original failing workload and ship

Once offline tests and the cross-provider review are clean, re-run the real workload that exposed the fault in Step 1, merge via PR, and tag the release.

---

## Ready-to-Run Script

Use [`scripts/rsi-loop.sh`](scripts/rsi-loop.sh) to run Steps 2 and 3 (isolated branch worktree → Builder `afc run` → Cross-Provider Reviewer `afc run`) in one command:

```bash
./cookbook/scripts/rsi-loop.sh /path/to/repo feat/fix-timeout ./TASK.md
```

Swap builder/reviewer providers, delegate `exec` into a container (`AFC_EXEC_CMD`), or wrap with [Varlock](varlock-secrets.md):

```bash
BUILDER_PROVIDER=anthropic BUILDER_MODEL=claude-sonnet-5-5 \
REVIEW_PROVIDER=openai REVIEW_MODEL=gpt-6-astra \
varlock run -- ./cookbook/scripts/rsi-loop.sh /path/to/repo feat/fix-timeout ./TASK.md
```

---

## Give This Pattern to a Supervising Agent

Paste this snippet into an `AGENTS.md` or factory orchestrator prompt:

````markdown
When running a recursive self-improvement (RSI) cycle on a repo:
1. Anchor the run to a concrete observed fault or GitHub issue with explicit owned files, invariants, and exact verification commands.
2. Create an isolated git worktree on a feature branch (never edit `main` directly).
3. Delegate implementation to `afc run --provider <AUTHOR_PROVIDER> --model <AUTHOR_MODEL> --yes -q --output-dir /tmp/afc-rsi`.
4. Run a read-only cross-provider review on `git diff origin/main...HEAD` using a different provider (`afc run --provider <REVIEW_PROVIDER> --model <REVIEW_MODEL> --yes`).
5. Fix any P0/P1 findings, confirm tests pass, and re-run the original failing workload before merging.
````

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
