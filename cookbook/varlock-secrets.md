# Zero-Plaintext Credentials with Varlock + `afc`

Multi-model workflows like [The Chainsaw & The Lead](chainsaw-and-lead.md) often need keys for two or three providers at once. Storing raw keys in local `.env` files creates two risks: plaintext secrets sitting on disk, and coding agents accidentally reading `.env` while inspecting your repository.

[**Varlock**](https://varlock.dev/) solves this cleanly with a committed `.env.schema` file (`@env-spec`) that separates **configuration shape** (safe for agents to read) from **secret values** (resolved dynamically from a vault at runtime and redacted automatically). Combined with `afc`’s host-side `SecretRedactor` and isolated child environments, provider keys never touch disk and never enter the agent’s `exec` shell.

## 1. Commit an AI-safe `.env.schema`

Create `.env.schema` at your repo root. Agents can read this file to understand what variables exist without seeing any key material:

```env
# @defaultSensitive=false @defaultRequired=false
# ---

# @required @sensitive @type=string(startsWith=sk-)
# @docs OpenAI API key for afc runs
OPENAI_API_KEY=op("op://dev/openai/api-key")

# @required @sensitive
# @docs Google Gemini API key for afc runs
GEMINI_API_KEY=op("op://dev/gemini/api-key")

# @required @sensitive @type=string(startsWith=sk-ant-)
# @docs Anthropic API key for afc runs
ANTHROPIC_API_KEY=op("op://dev/anthropic/api-key")

# @sensitive
# @docs Optional bearer token for --exec-endpoint (afc.exec.v1)
AFC_EXEC_TOKEN=op("op://dev/sandbox/exec-token")
```

*(Varlock supports 1Password, AWS Secrets Manager, HashiCorp Vault, Google Secret Manager, and local encrypted stores—swap `op(...)` for your team’s backend.)*

## 2. Run `afc` through `varlock run`

Pass `--no-keychain` so `afc` reads strictly from the validated environment injected by Varlock:

```bash
varlock run -- \
  afc run --no-keychain \
    --provider openai --model gpt-6-astra \
    --reviewer-provider gemini --reviewer-model gemini-4-neon \
    --effort medium --retries 2 \
    -C . --yes -q \
    "Run the test suite and fix any regressions"
```

Or wrap an entire multi-model cookbook script:

```bash
varlock run -- ./cookbook/scripts/chainsaw-and-lead.sh . "src/legacy_engine/"
```

## Defense in Depth Across Both Layers

| Layer | Responsibility |
| --- | --- |
| **Varlock (`.env.schema`)** | Keeps plaintext keys out of `.env` files, validates format/presence before `afc` boots, resolves from your vault, and gives agents schema visibility without secret values. |
| **`afc` (`SecretRedactor` + isolated `exec` env)** | Registers every resolved provider key and `AFC_EXEC_TOKEN` before creating prompts/logs/snapshots, and strips all secret-named variables (`*_KEY`, `*_TOKEN`, `*_SECRET`) before spawning `ShellExecutor` or `WrapperExecutor` (`--exec-cmd`). |

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
