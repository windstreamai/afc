# Zero-Plaintext Credentials with Varlock + `afc`

Multi-model workflows like [The Chainsaw & The Lead](chainsaw-and-lead.md) often need keys for two or three providers at once. Storing raw keys in local `.env` files creates two risks: plaintext secrets sitting on disk, and coding agents accidentally reading `.env` while inspecting your repository.

[**Varlock**](https://varlock.dev/) solves this cleanly with a committed `.env.schema` file (`@env-spec`) that separates **configuration shape** (safe for agents to read) from **secret values** (resolved dynamically from a vault at runtime). **`afc` has built-in `__VARLOCK_ENV` awareness**: when launched via `varlock run -- afc run ...`, `afc` automatically ingests every `@sensitive` value from `__VARLOCK_ENV` into `SecretRedactor` (even for variables whose names do not contain `KEY` or `TOKEN`, such as `PRIMARY_DSN`) and strips `__VARLOCK_ENV` from every `exec` subprocess.

## 1. Commit an AI-safe `.env.schema`

Create `.env.schema` at your repo root. Agents can inspect this schema to see required configuration without ever seeing secret values:

```env
# @defaultSensitive=false @defaultRequired=false
# ---

# Public application name (never redacted)
APP_NAME=my-service

# @required @sensitive @type=string(startsWith=sk-)
# OpenAI API key for afc runs
OPENAI_API_KEY=exec('op read "op://dev/openai/api-key"')

# @required @sensitive
# Google Gemini API key for afc runs
GEMINI_API_KEY=exec('op read "op://dev/gemini/api-key"')

# @required @sensitive @type=string(startsWith=sk-ant-)
# Anthropic API key for afc runs
ANTHROPIC_API_KEY=exec('op read "op://dev/anthropic/api-key"')

# @sensitive
# Optional bearer token for --exec-endpoint (afc.exec.v1)
AFC_EXEC_TOKEN=exec('op read "op://dev/sandbox/exec-token"')

# @sensitive
# Non-key-named application secret (still auto-redacted by afc via __VARLOCK_ENV)
PRIMARY_DSN=exec('op read "op://dev/db/dsn"')
```

*(Varlock also supports native plugins for 1Password, AWS Secrets Manager, HashiCorp Vault, Google Secret Manager, and local encrypted stores—swap `exec(...)` for your team’s backend.)*

Validate your schema locally at any time (or let an agent inspect it safely with `--agent`):

```bash
varlock load --agent --format json-full
```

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
| **Varlock (`.env.schema` + `varlock run`)** | Keeps plaintext keys out of `.env` files, validates format/presence before `afc` starts, resolves from your vault, and gives agents schema visibility via `.env.schema` / `varlock load --agent`. |
| **`afc` (native `__VARLOCK_ENV` + `SecretRedactor`)** | Automatically registers all `@sensitive` values from `__VARLOCK_ENV` alongside provider keys and `AFC_EXEC_TOKEN` before creating prompts, progress sinks, reviewers, observations, or JSON/JSONL run logs—so `@sensitive` project secrets never leak to the LLM or disk. |
| **`afc` (`ShellExecutor` / `WrapperExecutor`)** | Explicitly treats `__VARLOCK_ENV`, `__VARLOCK_ENV_KEY`, and all secret-named variables (`*_KEY`, `*_TOKEN`, `*_SECRET`) as stripped so they can never enter `exec` child processes. |

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
