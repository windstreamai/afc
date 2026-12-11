# Cloudflare Hourglass Orchestrator (`afc.code.turn.v1`)

First-principles autonomous coding gateway and Cloudflare Workflows orchestrator pairing **AFC** (`Always Factory Coding`) with **Hourglass** container sandboxes on Cloudflare.

## Architecture

```text
Caller (CLI / CI / Webhook)
   │  Bearer Auth + Idempotency Key (512 KiB turn / 2 MiB job envelope)
   ▼
Cloudflare Worker (`src/worker.ts` / `src/app.ts`)
   ├── POST /v1/turns ──► Governed AFC Turn Engine (`afc.code.turn.v1`)
   │                       ├─ 3-channel prompt separation (`charter` / `protocol` / `AGENTS.md`)
   │                       ├─ Byte-exact `CharterReceipt.sha256` & fail-closed model allowlist
   │                       ├─ Usage recorded to `JobLedgerDO` SQLite BEFORE terminal validation
   │                       └─ Multi-provider adapters (`gpt-6.1-sol`, `claude-opus-5-5`, `gemini-4-neon`)
   │
   └── POST /v1/jobs  ──► `JobLedgerDO` (SQLite Durable Object) + `AutonomousCodingWorkflow`
                           ├─ Stage 1: `scout`    (read-only enforced via workspace tree digest)
                           ├─ Stage 2: `builder`  (implements & runs tests inside `/workspace`)
                           ├─ Stage 3: `reviewer` (cross-provider adversarial diff + test audit, read-only)
                           ├─ Stage 4: `fixer`    (same warm Hourglass sandbox on `REQUEST_CHANGES`)
                           ├─ Candidate unified diff persisted to R2 (`ARTIFACTS`) + SHA-256 receipt
                           └─ Two-phase positive teardown proof (`destroy` + verified `stopped`/`404`)
```

### Key Guarantees

1. **External Compute, Internal Authority:** Model API keys, authoritative `CharterSpec`, token budgets, and ledger state remain inside Cloudflare Workers / SQLite Durable Objects. The Hourglass `SandboxContainer` holds zero credentials and defaults to `enableInternet: false`.
2. **Bounded `code` Space:** Every model turn allows only `exec` and `finish`. Plain text responses without tool calls are rejected, and `finish` must be the sole tool call on its turn with non-empty `summary` and `verification`.
3. **3-Channel Prompt Separation & Provenance:** `charter`, `protocol`, and bounded ancestor `AGENTS.md` (`<= 64 KiB`, root-to-cwd only) are sent as separate privileged blocks and never merged or demoted to user messages. `renderCanonicalCharter` produces byte-identical output and SHA-256 receipts to `afc_charter::CharterSpec::render_canonical`.
4. **Usage Before Terminal Validation:** `TokenUsage` is durably written to `JobLedgerDO` SQLite before checking `model_mismatch`, `stop_reason`, or tool output validity.
5. **Cross-Provider Warm-Sandbox Review Loop:** `reviewer` runs on a distinct provider/model from `builder` (for example, `gpt-6.1-sol` builder audited by `claude-opus-5-5` reviewer). When changes are requested, `fixer` repairs defects in the same warm container without cold re-provisioning.
6. **Positive Teardown & Idempotent Cancel:** Jobs cannot settle as `completed` until `resources_stopped === true` is confirmed. `POST /v1/jobs/:id/cancel` is strictly idempotent (`200 OK`) across all lifecycle states.

## HTTP Endpoints

- `GET /health` — Service and contract version health check.
- `POST /v1/turns` — Direct `afc.code.turn.v1` governed turn gateway.
- `GET /v1/sessions/:session_id/usage` — Durable SQLite turn usage report for standalone `/v1/turns` sessions.
- `POST /v1/jobs` — Submit an idempotent autonomous coding job (`202 Accepted`, or `200 OK` on replay).
- `GET /v1/jobs/:id` — Inspect live or terminal `JobRecord`, per-stage receipts, token usage, and `receipt_sha256`.
- `GET /v1/jobs/:id/diff` — Fetch the candidate unified git diff (`text/x-diff`) from R2 or ledger storage.
- `POST /v1/jobs/:id/cancel` — Idempotently cancel a job, fence stale workflow epochs, and trigger sandbox teardown.

## Local Verification

Run the zero-dependency automated test suite (Node.js 24+):

```bash
node --test test/*.test.ts
```

Run locally inside Cloudflare `workerd` via `wrangler dev` (offline fixture mode):

```bash
npx wrangler dev \
  --local \
  --var GATEWAY_API_KEY:local-dev-gateway-key \
  --var ALLOW_FIXTURE_PROVIDER:1 \
  --var ALLOW_LOCAL_GIT_SANDBOX:1
```

## Managed gateway and evidence configuration

Set `AFC_GATEWAY_URL` and `AFC_GATEWAY_TOKEN` to use an AFC-compatible managed
run gateway. Each stage reserves and closes its own run; returned receipts must
match the run ID and requested terminal state. Transient close failures retry
without replaying model turns. If close retries fail, the job fails and the
provider must reconcile or expire the run; the example does not persist pending
close retries across a process restart. Receipt shape and identity are checked
here; signature verification belongs to a caller with trusted signing keys.

Set `HOURGLASS_URL`, `HOURGLASS_API_KEY`, `HOURGLASS_PROVIDER`, and
`HOURGLASS_IMAGE` for remote sandbox execution. Remote HTTP 409 does not prove
that resources stopped. The teardown gate requires a terminal state or a
not-found/gone response from the sandbox service.

Set `TRAIL_STORE_URL` and `TRAIL_STORE_TOKEN` to retain the summary, candidate
diff, and job receipt in a Trail-compatible store. Jobs with
`metadata.require_trail_evidence: "true"` fail if configuration, source identity,
or publication is missing. The retained diff hash identifies the actual stored
bytes, including for large R2 candidates. When `github.push_branch` is false,
Trail's SHA is the input commit anchor; `source_relation` and
`candidate_diff_sha256` in the job-receipt blob explicitly identify the uncommitted
candidate. It is not a delivered commit. Delivery refuses files containing a
registered active secret or a recognized credential pattern.

All example values and credentials in automated tests are synthetic. Live runs
are opt-in and are not part of the default test command.

Repository archives are limited to 64 MiB. Remote staging requires `wc`,
`sha256sum`, and `gzip` in the guest image and verifies exact length, digest,
and gzip integrity before extraction. Partial HTTP archive responses are rejected.
