# Recursive Self-Improvement (RSI)

Harden a CLI, library, or agent harness by turning real observed faults into isolated worktree fixes, cross-provider reviews, and live workload re-verification via `afc`.

**How `windstreamai/afc` evolved from `v0.1.0` to `v0.4.1+`:**

| Release | Observed fault | Outcome |
| --- | --- | --- |
| `v0.2.0` | Needed transport retries & pre-exec auditing | Opt-in `--retries` + advisory `CommandReviewer` (PR #10) |
| `v0.3.1` | Verbose stdout cluttered delegation | `claude-sonnet-5-5` shipped `-q` + env fallbacks; `gpt-6.1-sol` review caught redaction bug before merge (PR #18) |
| `v0.4.0` | Long-horizon benchmark exposed 4 runtime faults | `gpt-6-astra` fixed all 4 in 18 steps; flipped a 4.8h task from failure to pass (PR #22) |
| `v0.4.1+` | Chemistry matrix caught Anthropic `end_turn` decode error | Added `end_turn` decoding + bounded nudge; flipped `claude-sonnet-5-5` R1 from crash to 2/2 P1 recall in 7.1s (PR #37) |
| `v0.4.x` | Upfront waterfall omniscience & final-step `exec` exhaustion | Shipped `--read-only`/`--allow-path`/`--worktree` guards, `afc board` mid-flight updates, `FinishOnly` narrowing, and `-m` model slugs (PR #46) |

## Reference: `afc` Pattern

```bash
git worktree add -b feat/<slug> ../wt-<slug> origin/main
afc run -m gpt-6-astra -C ../wt-<slug> -yq "<SCOPED_FAULT_SPEC>"
afc run -m claude-sonnet-5-5 --read-only -C ../wt-<slug> -y "P0/P1 review of git diff origin/main...HEAD"
```

## Tell your agent

```text
Run an RSI cycle for <OBSERVED_FAULT>: first agree with me on exact owned files,
invariants, and verification commands, then spin up an isolated git worktree and use
`afc` (`gpt-6-astra`) to implement the fix + regression tests. Follow with a
read-only cross-provider review (`claude-sonnet-5-5`), and re-run the original
failing workload before opening a PR.
```

## Explore more with AFC

- **Tighten scope:** *"Keep zero new external dependencies and cap diff size to the owned files."*
- **Pick providers:** *"Swap author/reviewer to `claude-sonnet-5-5` + `gpt-6.1-sol`."*
- **Run offline checks:** *"Verify formatting, lint, and full offline tests before running the live repro."*
- **Record provenance:** *"Save `afc` JSON snapshots under `/tmp/afc-rsi` so we can inspect step counts and token usage."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
