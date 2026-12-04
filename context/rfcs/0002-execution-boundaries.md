# RFC 0002: Execution Boundaries & Sandbox-Agnostic Delegation

- **Status**: Implemented (`v0.4.0`)
- **License**: Apache-2.0
- **Related**: [RFC 0001: AFC v0.1.0 Architecture](0001-v0.1.0-architecture.md), Issue #11

## 1. Summary

AFC is a headless coding harness designed primarily to run in sandboxed, autonomous environments. In `v0.1.0`–`v0.2.0`, AFC ships one built-in `CommandExecutor` implementation (`ShellExecutor`), which intentionally runs `/bin/bash -c` directly on the local host with environment allowlisting, active-secret redaction, and hard timeouts — **not** an OS sandbox.

Rather than tightly coupling `afc` to any single sandbox vendor, container runtime, or sandbox router (e.g., Docker, microVMs, Modal, Fly.io, or `windstreamai/hourglass`) with provider-specific wire schemas and CLI flags, this RFC defines **the smallest possible sandbox-agnostic execution surface** across **three complementary usage models** that all stack cleanly on `afc-core`'s single `CommandExecutor` trait.

This mirrors how [RFC 0001](0001-v0.1.0-architecture.md) kept model inference vendor-neutral via `ModelClient` plus a single generic `GatewayAdapter`.

---

## 2. Three Usage Models

These are **usage models**, not mutually exclusive architectural choices. Different deployments naturally fit different models depending on where credentials, approval gates, and untrusted workloads must live.

| Usage model | Where `afc` runs | Where `exec` runs | Where model keys & charter live | Surface required in `afc` |
| --- | --- | --- | --- | --- |
| **1. In-sandbox headless** *(supported today)* | Inside the container / microVM | Same sandbox via `ShellExecutor` | Behind a remote `GatewayAdapter` proxy (preferred) or scoped env | **None** — already works in `v0.2.0` |
| **2. Host CLI -> sandbox CLI** | Host / CI runner | Inside external sandbox via CLI wrapper | Strictly on host (never enter sandbox) | **1 flag (`--exec-cmd`)** + `WrapperExecutor` |
| **3. Controller -> remote exec service** | Factory / orchestration service | Remote sandbox host or router | Strictly in controller (never enter sandbox) | **1 generic `ExecGateway`** (`POST /exec`) + optional `teardown()` lifecycle hook |

### Model 1: In-Sandbox Headless (`ShellExecutor`)

An external orchestrator (container runtime, CI job, or sandbox router such as `hourglass`) provisions an isolated environment, mounts or clones the workspace, and invokes `afc run --yes ...` directly inside the sandbox.

- **Strengths**: Zero extra surface area in `afc`; `ShellExecutor` inherits the full OS/container/microVM isolation boundary automatically; works identically on Linux and macOS.
- **Credential boundary**: Because untrusted `exec` commands run in the same sandbox as the `afc` process, operators should avoid placing raw long-lived provider API keys inside the sandbox environment when running untrusted code. Prefer routing inference through `GatewayAdapter` to a host- or service-side `TurnHandler` holding short-lived session capabilities.

### Model 2: Host-Side CLI Delegating to Sandbox CLI (`--exec-cmd`)

`afc` runs on the developer workstation or CI controller, while each approved `exec` command is forwarded into a pre-provisioned sandbox via a single generic wrapper command:

```bash
# Docker container
afc run --provider openai --model gpt-6-astra \
  --exec-cmd "docker exec -i devbox /bin/bash -c" \
  "Fix the failing unit test"

# External sandbox router CLI (e.g., hourglass)
afc run --provider openai --model gpt-6.1-sol \
  --exec-cmd "hourglass exec --sandbox sbx_123 -- /bin/bash -c" \
  "Fix the failing unit test"

# Local Linux namespace / argv-preserving wrapper script
afc run --provider gemini --model gemini-4-hydrogen \
  --exec-cmd "bwrap --ro-bind /usr /usr --bind . /work --chdir /work /bin/bash -c" \
  "Inspect the test suite"
```

- **Strengths**:
  - **Strongest practical secret boundary for CLI users**: Model API keys, Keychain access, charter resolution, interactive `[Y/n/a]` approval, advisory `CommandReviewer` calls, and durable `RunState` snapshots **never enter the sandbox**. Only the proposed command string crosses the boundary, and only bounded, redacted `Observation` output returns.
  - **Zero vendor coupling**: Works with Docker, Podman, Firecracker, SSH, `bwrap`, `hourglass`, or any custom wrapper script without `afc` knowing any runtime's CLI schema or API.
  - **Clear lifecycle ownership**: Whoever provisioned the sandbox owns its image, egress policy, mounts, and teardown.
- **Contract**:
  - `WrapperExecutor` parses the wrapper argv (explicit argv vector in Rust library API; deterministic shell-word splitting in CLI), appends the proposed command string as the single final argument, executes with a clean allowlisted host environment and hard timeout, scrubs output through `SecretRedactor`, and truncates safely to `max_output_bytes`.
  - Never invokes an extra shell around the wrapper itself (prevents host-side shell injection from model-generated commands).

### Model 3: Controller Delegating to Remote Execution Service (`ExecGateway`)

For managed factories and long-running services where no sandbox CLI is installed on the controller, `afc-adapters` can expose a single, provider-neutral HTTP executor (`ExecGateway`, CLI flag `--exec-endpoint <URL>`) mirroring `GatewayAdapter` for model inference:

- **Minimal wire contract (`afc.exec.v1`)**:
  - `POST {endpoint}` (with `Authorization: Bearer <token>` header when configured, validated by `EndpointPolicy`, zero URL query secrets):
    ```json
    {
      "contract_version": "afc.exec.v1",
      "command": "cargo test --workspace",
      "cwd": "/workspace",
      "timeout_ms": 120000
    }
    ```
  - Response:
    ```json
    {
      "contract_version": "afc.exec.v1",
      "output": "...",
      "exit_code": 0,
      "timed_out": false
    }
    ```
  - Optional lifecycle teardown (`POST {teardown_endpoint}` or `DELETE {session_endpoint}` when configured) returning `{ "destroyed": true }`.
- **Where sandbox routers (such as `windstreamai/hourglass`) fit**:
  - Instead of embedding Hourglass's `CreateSandboxApiRequest`, routing strategies, egress enums, and `Vec<u8>` `ExecOutput` wire format inside `afc`'s core CLI, an external adapter crate (e.g., `afc-hourglass`) or a thin HTTP bridge translates `afc.exec.v1` (or implements `afc_core::CommandExecutor` directly!) against `hourglass serve`'s `/v1/sandboxes` API.
  - `afc` remains completely agnostic to Docker, Modal, Fly.io, Cloudflare Containers, or Hourglass schema revisions.

---

## 3. Lifecycle & Teardown-on-Abort Contract

Remote and delegated sandboxes leak resources if a coding run terminates abnormally. To support clean teardown without forcing sandbox provisioning into `afc-core`:

1. **Optional `teardown()` hook on `CommandExecutor`**:
   - Add a default no-op async method to `afc_core::CommandExecutor`:
     ```rust
     async fn teardown(&self) -> AfcResult<()> {
         Ok(())
     }
     ```
   - Existing implementations (`ShellExecutor`, test doubles, `WrapperExecutor`) require zero changes.
2. **Guaranteed invocation on all exit paths**:
   - Callers (including `afc run`) invoke `executor.teardown().await` with a bounded timeout on **every** exit path: normal `finish`, step limit, approval denial, model/protocol error, and operator abort (`SIGINT` / `SIGTERM` on Unix).
   - `teardown()` must be **idempotent** so repeated calls (e.g., signal handler + normal drop/unwind cleanup) succeed cleanly.

---

## 4. Non-Goals & Anti-Patterns to Avoid

- **Do not add vendor-specific sandbox flags to `afc run`**: Avoid `--hourglass-*`, `--docker-*`, `--modal-*`, `--fly-*`, or `--e2b-*` flags in `crates/afc`. Each sandbox platform has its own image, egress, networking, mount, and billing model; baking them into `afc`'s CLI bloats the core and creates brittle coupling.
- **Do not conflate `ShellExecutor` with a sandbox**: `afc` must continue to document honestly that `ShellExecutor` provides workspace scoping, env isolation, redaction, and timeouts — not OS isolation — and that real isolation comes from the outer sandbox (Model 1) or delegated executor (Models 2 & 3).
- **Do not leak host credentials across the execution boundary**: Whether using `--exec-cmd` or `ExecGateway`, host model API keys (`OPENAI_API_KEY`, `GEMINI_API_KEY`) must never be forwarded into the delegated execution environment and must remain registered in `SecretRedactor`.

---

## 5. Staged Rollout (v0.3.0)

1. **Stage 1 — `WrapperExecutor` & `--exec-cmd` (Model 2)**:
   - Implement `WrapperExecutor` in `afc-core` (argv-based, zero extra host shell, hard timeout, active-secret redaction, UTF-8 truncation) and expose `--exec-cmd` on `afc run`.
   - Offline tests verifying argv forwarding without host shell injection, timeout handling, secret redaction, and end-to-end `CodeSpaceRunner` execution.
2. **Stage 2 — `CommandExecutor::teardown()` & Signal Handling**:
   - Add default no-op `teardown()` to `CommandExecutor` and wire `SIGINT`/`SIGTERM` cleanup into `afc run` with a bounded teardown timeout.
3. **Stage 3 — Generic `ExecGateway` (`--exec-endpoint`) (Model 3)**:
   - Add `ExecGateway` in `afc-adapters` implementing `afc.exec.v1` over injectable `HttpTransport` + `EndpointPolicy` + `teardown()`, plus a neutral bridge example showing how an external sandbox router (such as `hourglass`) plugs in cleanly without modifying `afc` core.
