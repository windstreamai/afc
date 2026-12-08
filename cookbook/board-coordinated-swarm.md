# Board-Coordinated Parallel Swarms

Coordinate fast parallel scouts and path-scoped builders (`gemini-4-hydrogen`) under a lead or interactive harness (`gemini-4-neon` / `gemini-4-carbon-high`) using `afc board` and composable `--read-only`, `--allow-path`, and `--worktree` guards—so peers reconcile mid-flight discoveries without upfront waterfall omniscience.

## Reference: `afc` Pattern

```bash
BOARD=.afc/board.jsonl

# 1. Enforced read-only scouts post findings to the shared JSONL board
afc run -m gemini-4-hydrogen-low --read-only --board "$BOARD" --as scout-auth -yq \
  "Map auth types and callers under crates/auth; summarize boundary risks in finish" &
afc run -m gemini-4-hydrogen-low --read-only --board "$BOARD" --as scout-api  -yq \
  "Map auth call sites under crates/api; summarize boundary risks in finish" &
wait

# 2. Coordinator posts shared interface contract; workers receive mid-flight @mentions automatically
afc board post --board "$BOARD" --as lead --kind brief \
  "@all Keep SessionError variants backwards-compatible across crates/auth and crates/api."

afc run -m gemini-4-hydrogen --board "$BOARD" --as w-auth --worktree --allow-path "crates/auth/**" -yq \
  "Implement token expiry check in crates/auth and run cargo test -p auth" &
afc run -m gemini-4-hydrogen --board "$BOARD" --as w-api  --worktree --allow-path "crates/api/**"  -yq \
  "Map expired tokens to HTTP 401 in crates/api and run cargo test -p api" &
wait

# 3. Cross-provider read-only verification of the integrated tree
afc run -m claude-sonnet-5-5 --read-only -y \
  "Run cargo test --workspace and review git diff HEAD for P0/P1 seam bugs"
```

## Tell your agent

```text
Coordinate <TASK> across disjoint modules using `afc` and a shared `.afc/board.jsonl`
board: first fan out `--read-only` `gemini-4-hydrogen-low` scouts to map boundaries,
post the shared interface brief with `afc board post`, then run parallel
`--worktree --allow-path` `gemini-4-hydrogen` workers (`--max-tokens 250000` each) so
mid-flight `@mentions` arrive automatically in `board_updates`. Finish with a
`--read-only` cross-provider verification pass (`claude-sonnet-5-5` or `gpt-6.1-sol`).
```

## Explore more with AFC

- **Course-correct mid-flight:** *"Post `@w-api New variant renamed to SessionError::TokenExpired` via `afc board post` while `w-api` is running."*
- **Skip worktrees for single-slice scopes:** *"Drop `--worktree` and use `--allow-path crates/auth/**` directly on a warm build cache when running one scoped builder."*
- **Inspect active locks & history:** *"Run `afc board claims --board .afc/board.jsonl` and `afc board read --board .afc/board.jsonl` to audit ownership and finishes."*
- **Pair inside `hourglass`:** *"Delegate each worker into an isolated `--egress none` `hourglass` container via `--exec-cmd`."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
