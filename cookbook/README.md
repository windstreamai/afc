# AFC Cookbook

Agent-first workflows for driving **`afc`** across providers, sandboxes, and secret managers.

Each recipe anchors on the concise **`afc` Reference Pattern**, followed by a copy-pasteable **`Tell your agent`** action and **`Explore more with AFC`** prompts—no opaque wrapper scripts.

| Recipe | What it shows | Providers / Tools |
| --- | --- | --- |
| [**Diagnose a Local Model**](local-model-diagnostics.md) | Compare Bionic and AFC, inspect redacted wire evidence with a capable passive observer, and measure coaching separately | LM Studio or Ollama + a chosen observer + `afc board` |
| [**Observability-Driven Feature Development**](observability-driven-development.md) | Wire lightweight structured tracing/logs up front (`JSONL` / OpenTelemetry / [`trail`](https://github.com/windstreamai/trail)), then have `afc` query live spans, errors, and latencies while building features | Gemini / OpenAI / Anthropic + OTLP / [`trail`](https://github.com/windstreamai/trail) |
| [**Push Judgment into Determinism (`@poteto`'s 7-Layer Stack)**](deterministic-codebase-hardening.md) | Use `gemini-4-neon` + `afc` to delete dead legacy code, encode illegal states in types/lints, and replace brittle mock unit tests with behavioral & safety checks | Gemini (`gemini-4-neon`) + cross-provider verifier |
| [**Real-Time Anti-Sandbagging Monitor**](anti-sandbagging-monitor.md) | Pair your preferred builder with a live `gemini-4-neon` watchdog over `.events.jsonl` + `afc board` to catch polling/`sleep` sandbagging and redirect mid-flight | Gemini (`gemini-4-neon`) + any working model + `afc board` |
| [**Board-Coordinated Parallel Swarms**](board-coordinated-swarm.md) | Fan out `--read-only` `gemini-4-hydrogen-low` scouts and `--worktree --allow-path` slice builders over `afc board` with live mid-flight `@mention` updates | Gemini + Anthropic / OpenAI + `afc board` |
| [**The Multi-Model Design Panel**](design-panel.md) | Fan out 3 `--read-only` panelists in parallel (`gemini-4-neon`, `gpt-6-astra`, `claude-fable-5-2`), then review agreements, disagreements, and tradeoffs together | Gemini + OpenAI + Anthropic |
| [**The Chainsaw & The Lead**](chainsaw-and-lead.md) | Pair an aggressive simplifier (`gemini-4-neon`), a Lead Architect (`claude-fable-5-2`), and a decisive builder (`gpt-6-astra`) | Gemini + Anthropic + OpenAI |
| [**PR Compression with Fable (`7,100 → 200 LOC`)**](pr-compression.md) | Spend spare Claude quota pointing `claude-fable-5-2-high` at a working PR branch in an isolated worktree to collapse diff bloat while keeping all tests green | Gemini (`gemini-4-neon`) + Anthropic (`claude-fable-5-2`) |
| [**The Builder & The Polisher**](builder-and-polisher.md) | Ship a tested v1 from zero (`gpt-6-astra` or `claude-sonnet-5-5`), then hand off to `gemini-4-neon` for performance, UI, and copy polish | OpenAI / Anthropic + Gemini |
| [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md) | Empirical `hourglass` + `afc` precision/recall matrix + shared `AGENTS.md` P0/P1 review guardrails and diff-churn circuit breaker | OpenAI + Gemini + Anthropic + [`hourglass`](https://github.com/windstreamai/hourglass) |
| [**Cross-Provider Adversarial Code Review**](cross-provider-code-review.md) | Point a different provider at `git diff origin/main...HEAD` for a read-only review with real reproducers | Any cross-provider pair |
| [**Recursive Self-Improvement (RSI)**](recursive-self-improvement.md) | Turn real observed faults into isolated worktree fixes, cross-provider reviews, and live re-verification | OpenAI + Gemini / Anthropic |
| [**Fuzzer + Coverage + AI**](fuzzer-coverage-ai.md) | Use coverage reports + `afc` to break open cold fuzz branches, synthesize seeds, and fix root crashes | OpenAI / Gemini + `cargo-fuzz` / `go test -fuzz` |
| [**Zero-Plaintext Credentials with Varlock**](varlock-secrets.md) | AI-safe `.env.schema` + runtime secret injection with automatic `__VARLOCK_ENV` redaction | [Varlock](https://varlock.dev/) + `afc --no-keychain` |

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
