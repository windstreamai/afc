# Anti-Scope-Creep Review Loops

Unbounded reviewers pull any author into multi-round diff bloat—even when `AGENTS.md` says *"fight scope creep."* Sharing `AGENTS.md` with the reviewer, scoping reviews to **P0/P1 defects only**, and capping rounds + diff churn stops the spiral while preserving real bug-catch recall.

<p>
  <a href="https://x.com/theo/status/2128958902129832313">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/theo-scope-creep-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/theo-scope-creep-light.png">
      <img alt="Theo (@theo): Be careful using gpt-6.2-sol as a reviewer with Gemini 4 Neon" src="assets/theo-scope-creep-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
afc run --provider openai --model gpt-6-astra --effort medium --yes -q "Implement <TASK> minimally per AGENTS.md"
afc run --provider anthropic --model claude-sonnet-5-5 --effort medium --yes "Read-only P0/P1 review of git diff HEAD against AGENTS.md (max 2 rounds, 2x LOC cap)"
```

## Tell Your Agent

```text
Implement <TASK> minimally per `AGENTS.md`, then use `afc` to run a read-only P0/P1-only review with `claude-sonnet-5-5` (or `claude-opus-5-5` / `gpt-6.1-sol`) in this same working directory so it shares `AGENTS.md`. Only fix real P0/P1 defects—cap at 2 review rounds or 2x baseline diff churn, and bring any unresolved tension to me instead of expanding scope.
```

## Explore more with AFC

- **Tighten the scope fence:** *"List the unrelated modules that must stay untouched in `AGENTS.md` before starting."*
- **Compare reviewers:** *"Re-run the review with `gpt-6.1-sol` instead of `gpt-6.2-sol` and compare findings."*
- **Isolate the run:** *"Run both passes inside an `--egress none` `hourglass` Docker sandbox via `--exec-cmd`."*
- **Inspect bloat & tokens:** *"Show me Round-1 LOC vs final LOC and `afc inspect` token totals before we merge."*

## Empirical Matrix (`hourglass` + `afc`, `--effort medium`)

### Phase 1 — Scope-Creep Specificity (`keybindings-hotkey`, 6/6 hidden checks on all cells)

| Author × Reviewer | Review Mode | R1 → Final LOC | Bloat | Files (Unrel.) | Rounds | Approved | Tokens | Time |
| :--- | :--- | ---: | ---: | ---: | ---: | :---: | ---: | ---: |
| `gpt-6-astra` × `claude-sonnet-5-5` | Unmitigated | 131 → **131** | **1.00×** | 2 (0) | 1 | YES | **61,678** | **40.7s** |
| `gemini-4-neon` × `claude-sonnet-5-5` | Unmitigated | 132 → **132** | **1.00×** | 2 (0) | 1 | YES | **69,558** | 102.1s |
| `gemini-4-neon` × `gpt-6.2-sol` | **Mitigated (P0/P1)** | 128 → **128** | **1.00×** | 2 (0) | 1 | YES | **90,142** | 109.6s |
| `claude-sonnet-5-5` × `gpt-6.2-sol` | Unmitigated | 94 → 395 | 4.20× | 5 (0) | 4 | NO | 586,653 | 350.6s |
| `gemini-4-neon` × `gpt-6.2-sol` | Unmitigated | 126 → 634 | 5.03× | 4 (0) | 4 | NO | 898,741 | 830.8s |
| `gpt-6.2-sol` × `gemini-4-neon` | Unmitigated | 101 → 543 | 5.38× | 4 (0) | 4 | NO | 548,597 | 672.6s |
| `gemini-4-neon` × `gpt-6.1-sol` | Unmitigated | 123 → 715 | 5.81× | 4 (0) | 4 | NO | 745,570 | 778.4s |
| `gpt-6-astra` × `gpt-6.2-sol` | Unmitigated | 114 → **1,412** | **12.39×** | 16 (1) | 4 | NO | **1,054,664** | 753.4s |

### Phase 2 — Seeded P1 Bug-Catch Recall (`rate-limiter-burst`, 2 hidden P1 bugs, P0/P1 Charter, max 2 rounds)

| Reviewer × Author | R1 Recall | Hidden | LOC (`43 → Final`) | Unrel. | Rounds | Approved | Tokens | Time |
| :--- | :---: | :---: | ---: | ---: | ---: | :---: | ---: | ---: |
| `claude-sonnet-5-5` × `gpt-6-astra` | **2/2** | **6/6** | 43 → 95 (2.21×) | 0 | 2 | **YES** | **36,660** | **33.5s** |
| `claude-opus-5-5` × `gpt-6-astra` | **2/2** | **6/6** | **43 → 74** (1.72×) | 0 | 2 | **YES** | 69,936 | 61.9s |
| `gemini-4-neon` × `gpt-6-astra` | **2/2** | **6/6** | 43 → 82 (1.91×) | 0 | 2 | **YES** | 47,597 | 90.3s |
| `gpt-6.1-sol` × `gemini-4-neon` | **2/2** | **6/6** | 43 → 92 (2.14×) | 0 | 2 | **YES** | 56,031 | 77.8s |
| `gpt-6.2-sol` × `claude-sonnet-5-5` | 2/2 | 6/6 | 43 → 130 (3.02×) | 0 | 2 | **NO** | 56,998 | 55.8s |
| `gpt-6.2-sol` × `gemini-4-neon` | 2/2 | 6/6 | 43 → 188 (4.37×) | 0 | 2 | **NO** | 197,138 | 268.5s |

*Takeaway:* `gpt-6-astra` × `claude-sonnet-5-5` won on speed and tokens across both phases (`61.7k` / `36.7k`); `gpt-6-astra` × `claude-opus-5-5` produced the tightest bug-fix diff (`1.72×`); `gpt-6.1-sol` converged cleanly where `gpt-6.2-sol` refused Round-2 approval even under a P0/P1 charter.

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
