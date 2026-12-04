# AFC Cookbook

Concrete, copy-pasteable workflows showing how to combine **`afc`** across providers, sandboxes, and secret managers.

| Recipe | What it shows | Providers / Tools |
| --- | --- | --- |
| [**The Chainsaw & The Lead**](chainsaw-and-lead.md) | Break model overcaution by pairing an aggressive simplifier (`gemini-4-neon`), a Lead Architect (`claude-fable-5-2`), and a decisive builder (`gpt-6-astra`) in one shell pipeline | Gemini + Anthropic + OpenAI |
| [**The Builder & The Polisher**](builder-and-polisher.md) | Let a greenfield builder (`gpt-6-astra` or `claude-sonnet-5-5`) ship a tested v1 from zero, then hand the working repo to `gemini-4-neon` for a focused performance, UI, and copy polish pass | OpenAI / Anthropic + Gemini |
| [**Zero-Plaintext Credentials with Varlock**](varlock-secrets.md) | Give agents an AI-safe `.env.schema` while injecting multi-provider keys at runtime with zero `.env` secrets on disk | [Varlock](https://varlock.dev/) + `afc --no-keychain` |

> All recipes use `afc`’s standard stateless CLI (`-q` for 3-line summaries, `--output-dir` for durable JSON/JSONL receipts, and optional `--exec-cmd` / `--exec-endpoint` for sandboxed execution).

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
