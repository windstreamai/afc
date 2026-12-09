# Push Judgment into Determinism (`@poteto`'s 7-Layer Stack)

Push agent judgment down into deterministic code your repository owns—types, AST codemods, dead-code deletion, custom lints, behavioral/property/fuzz checks, and hermetic gates—so agents stop copying legacy patterns, token burn drops, and `AGENTS.md` shrinks to the tiny sliver no compiler or verifier can decide.

<p>
  <a href="https://x.com/poteto/status/2130046873268334977">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/poteto-determinism-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/poteto-determinism-light.png">
      <img alt="Lauren Tan (@poteto): Push agent judgment into determinism — 7 concrete layers from codebase shape and static analysis to behavioral testing, formal methods, runtime invariants, fast feedback loops, and eval-backed agent rules" src="assets/poteto-determinism-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
# 1. Read-only audit against @poteto's 7-layer stack (dead code, illegal states, brittle mocks)
afc run -m gemini-4-neon --read-only -y \
  "Audit this repo against poteto's determinism stack: dead code/legacy APIs agents copy, illegal states representable in types, missing boundary lints, and mock-heavy unit tests replaceable by behavioral/property/contract checks. Rank concrete cuts in finish."

# 2. Purge dead legacy code & replace brittle mock unit tests with behavioral/safety checks
git worktree add -b harden/determinism ../wt-harden HEAD
afc run -m gemini-4-neon -C ../wt-harden -yq \
  "Delete dead code and legacy APIs, tighten types/lints so illegal states fail at compile/lint time, and consolidate brittle unit tests into behavioral, property, or safety checks. Keep build, lints, and tests green; report before/after LOC and test counts in finish."

# 3. Cross-provider read-only parity verification before merge
afc run -m claude-sonnet-5-5 --read-only -C ../wt-harden -y \
  "Verify git diff origin/main...HEAD preserves external behavior and safety coverage while removing dead code and brittle tests."
```

## Tell your agent

```text
Audit and harden this repo using `afc` (`gemini-4-neon`) and `@poteto`'s 7-layer
determinism list: first run a `--read-only` audit to surface dead code/legacy APIs
agents might copy, illegal states in types, missing lint/boundary gates, and
mock-heavy unit tests. Review the ranked cuts with me, execute the approved
cleanup in an isolated worktree (replacing brittle unit tests with behavioral,
property, or safety checks), and report before/after LOC and test counts.
```

## Explore more with AFC

- **Use AST codemods over regex:** *"Run `ast-grep` or compiler unused-item lints inside `afc` so repo-wide refactors edit the syntax tree deterministically."*
- **Prove test strength after cutting unit tests:** *"Run mutation testing (`cargo-mutants` / `stryker`) or [Fuzzer + Coverage + AI](fuzzer-coverage-ai.md) to confirm real bugs still fail."*
- **Enforce crate & import boundaries:** *"Add deterministic workspace/dependency boundary tests (like `afc`'s leaf-crate and `oss_hygiene` gates) so architecture drift fails CI."*
- **Eval the remaining judgment sliver:** *"Trim `AGENTS.md` to rules no static check can enforce, then A/B eval rule changes with `hourglass` + `afc`."*

## The 7-Layer Determinism Stack (`@poteto`)

| Layer | Push out of prompts and into code | Example `gemini-4-neon` outcome (`@BrenBuilds`) |
| --- | --- | --- |
| **1. Codebase shape** | Make illegal states unrepresentable, deep modules, AST codemods, **delete dead code & legacy APIs** so agents cannot copy wrong patterns | **`dead legacy LOC`: `7,400 → 0` (`-100%`)** |
| **2. Static analysis** | Typecheckers, custom lint rules, formatters, import/crate boundary gates, unused-export detection | Compile/lint failures catch drift before any test runs |
| **3. Testing** | Integration/e2e & contract tests over mock unit tests; golden/snapshot, property-based, fuzzing, differential, and mutation testing | **`tests/` count: `1,645 → 250` (`-85%`)**<br>**`tests/` lines: `26,103 → 4,790` (`-82%`)** |
| **4. Formal methods** | TLA+ model checking, Lean/Coq proofs, Z3/SMT solvers, design-by-contract invariants | Exhaustive proof over state transitions |
| **5. Runtime** | Production assertions/invariants, deterministic simulation testing (DST), record & replay, tracing & canaries | Reproducible fault replay from seed |
| **6. Feedback loop** | Hermetic builds, sandboxed execution (`--exec-cmd` / `hourglass`), fast local gates, automated evals | Fast, deterministic `exec` observations per turn |
| **7. Agent judgment** | `AGENTS.md` rules, skills, charters, and cross-provider code review **only** for what Layers 1–6 cannot decide—verified by evals | Minimal token overhead; self-governing repo |

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
