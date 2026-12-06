# Zero-Plaintext Credentials with Varlock + `afc`

Keep multi-provider API keys out of local `.env` files while giving agents schema visibility via [Varlock](https://varlock.dev/). When launched through `varlock run -- afc run --no-keychain ...`, `afc` automatically ingests every `@sensitive` value from `__VARLOCK_ENV` into `SecretRedactor` and strips `__VARLOCK_ENV` from every `exec` subprocess.

## Reference: `.env.schema` & `varlock run`

```env
# @defaultSensitive=false @defaultRequired=false
# ---
APP_NAME=my-service

# @required @sensitive @type=string(startsWith=sk-)
OPENAI_API_KEY=exec('op read "op://dev/openai/api-key"')

# @required @sensitive
GEMINI_API_KEY=exec('op read "op://dev/gemini/api-key"')

# @required @sensitive @type=string(startsWith=sk-ant-)
ANTHROPIC_API_KEY=exec('op read "op://dev/anthropic/api-key"')

# @sensitive
PRIMARY_DSN=exec('op read "op://dev/db/dsn"')
```

```bash
varlock load --agent --format json-full
varlock run -- afc run --no-keychain --provider openai --model gpt-6-astra --effort medium -C . --yes -q "Run tests and fix regressions"
```

## Tell your agent

```text
Set up a Varlock `.env.schema` for this repo declaring `OPENAI_API_KEY`,
`GEMINI_API_KEY`, `ANTHROPIC_API_KEY`, and any `@sensitive` project secrets backed
by my vault (no plaintext `.env`). Validate it safely with `varlock load --agent
--format json-full`, and wrap our `afc run` calls with `varlock run -- afc run
--no-keychain ...`.
```

## Explore more with AFC

- **Pick your vault backend:** *"Use 1Password (`op read`), AWS Secrets Manager, or local encrypted Varlock plugins."*
- **Protect non-key secrets:** *"Mark `PRIMARY_DSN` as `@sensitive` so `afc` redacts it automatically even though its name has no `KEY`/`TOKEN`."*
- **Combine with sandboxes:** *"Also declare `AFC_EXEC_TOKEN` as `@sensitive` for `--exec-endpoint` runs."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
