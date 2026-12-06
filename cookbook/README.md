# AFC Cookbook

Concrete, copy-pasteable workflows showing how to combine **`afc`** across providers, sandboxes, and secret managers.

| Recipe | What it shows | Providers / Tools |
| --- | --- | --- |
| [**The Multi-Model Design Panel**](design-panel.md) | Convene 3 read-only panelists in parallel (`gemini-4-neon`, `gpt-6-astra`, `claude-fable-5-2`) across orthogonal specialist lenses, then synthesize agreements, disagreements, and a unified build spec | Gemini + OpenAI + Anthropic |
| [**The Chainsaw & The Lead**](chainsaw-and-lead.md) | Break model overcaution by pairing an aggressive simplifier (`gemini-4-neon`), a Lead Architect (`claude-fable-5-2`), and a decisive builder (`gpt-6-astra`) in one shell pipeline | Gemini + Anthropic + OpenAI |
| [**The Builder & The Polisher**](builder-and-polisher.md) | Let a greenfield builder (`gpt-6-astra` or `claude-sonnet-5-5`) ship a tested v1 from zero, then hand the working repo to `gemini-4-neon` for a focused performance, UI, and copy polish pass | OpenAI / Anthropic + Gemini |
| [**Anti-Scope-Creep Review Loops**](anti-scope-creep-review.md) | Empirical 8-cell `hourglass` + `afc` matrix showing how unbounded reviewers bloat diffs up to 12.4×—and how a shared P0/P1 charter + circuit breaker cuts bloat to 1.00× (−90% tokens) | OpenAI + Gemini + Anthropic + [`hourglass`](https://github.com/windstreamai/hourglass) |
| [**Cross-Provider Adversarial Code Review**](cross-provider-code-review.md) | Point a different model provider at `git diff origin/main...HEAD` for a read-only review that runs real reproducers and catches P0/P1 bugs before merge | Any cross-provider pair |
| [**Recursive Self-Improvement (RSI)**](recursive-self-improvement.md) | Turn real observed faults into isolated worktree fixes, cross-provider reviews, and verified releases—the exact loop we used to evolve `afc` from `v0.1.0` to `v0.4.0` | OpenAI + Gemini / Anthropic |
| [**Fuzzer + Coverage + AI**](fuzzer-coverage-ai.md) | Pair a fuzzer and coverage report with `afc` to crack open cold branches with targeted seeds, minimize crashes into regression tests, and fix root bugs | OpenAI / Gemini + `cargo-fuzz` / `go test -fuzz` |
| [**Zero-Plaintext Credentials with Varlock**](varlock-secrets.md) | Give agents an AI-safe `.env.schema` while injecting multi-provider keys at runtime with zero `.env` secrets on disk | [Varlock](https://varlock.dev/) + `afc --no-keychain` |

> All recipes use `afc`’s standard stateless CLI (`-q` for 3-line summaries, `--output-dir` for durable JSON/JSONL receipts, and optional `--exec-cmd` / `--exec-endpoint` for sandboxed execution).

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
