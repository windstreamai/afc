# Contributing to AFC

Welcome, and thank you for your interest in contributing to **AFC** (Always Factory Coding)!

The best way to find a good contribution is to use `afc` for something—running headless coding loops inside a container or sandbox, deploying a custom `CharterSpec`, wiring a new `ModelClient` or `CommandExecutor` adapter, or reviewing run snapshots with `afc inspect`—and take notes on any rough edges, missing protocol guards, or documentation gaps.

Before spending significant time on larger changes—such as adding a new `ModelClient` provider adapter, adding a sandboxed `CommandExecutor` backend, extending `TurnRequest`/`TurnResponse` IR, changing the `CharterSpec`/`CharterReceipt` contract, or modifying the `TurnHandler` gateway surface—please talk to the maintainers early in a GitHub issue. Aligning on the design upfront ensures your effort isn't wasted.

---

## Initial setup

To build, test, and verify `afc` locally, set up the following tools:

- **Rust stable toolchain (`cargo`, `rustfmt`, `clippy`):** Install via [rustup](https://rustup.rs/). `rust-toolchain.toml` pins the tested stable version (`1.100.1`):
  ```bash
  rustup toolchain install stable
  rustup component add --toolchain stable rustfmt clippy
  ```
- **Unix shell (`/bin/bash`):** Local shell execution tests run `/bin/bash -c` inside temporary directories with an allowlisted environment and active-secret redaction.
- **Zero live API keys required:** Every unit test, contract test, OSS hygiene check, `afc demo`, and `examples/charter-deployment` runs 100% offline against local fixtures.
- **Git fork & upstream repository:**
  1. Fork [`https://github.com/windstreamai/afc`](https://github.com/windstreamai/afc) to your GitHub account.
  2. Clone your fork and add the canonical `upstream` remote:
     ```bash
     git clone https://github.com/<your-github-username>/afc.git
     cd afc
     git remote add upstream https://github.com/windstreamai/afc.git
     git fetch upstream
     ```

---

## Contribution workflow

### 1. Claim an issue

1. Browse [open issues](https://github.com/windstreamai/afc/issues) to find a bounded task, bug fix, or adapter request—or open a new issue using one of our templates:
   - [Task harness (autonomous / RSI)](https://github.com/windstreamai/afc/issues/new?template=task-harness.yml) for bounded engineering tasks with explicit scope, invariants, and verification commands.
   - [Model provider / gateway request](https://github.com/windstreamai/afc/issues/new?template=provider-request.yml) for new LLM providers or gateway wire adapters.
   - [Sandbox executor request](https://github.com/windstreamai/afc/issues/new?template=sandbox-executor.yml) for new sandboxed `CommandExecutor` backends (containers, microVMs, sandbox routers).
2. Comment on the issue to let others know you plan to work on it.
3. Check whether anyone else is already assigned or working on the issue so work isn't duplicated.

### 2. Communicate & preserve invariants

For small bug fixes or documentation clarifications, a quick comment on the issue is enough before diving into code.

For larger or architectural changes, align with maintainers on the issue **before** writing full implementations—especially around AFC's core invariants (see [`AGENTS.md`](./AGENTS.md) and [`context/rfcs/0001-v0.1.0-architecture.md`](./context/rfcs/0001-v0.1.0-architecture.md)):

- **Crate boundaries:** `crates/afc-core` and `crates/afc-charter` are independent leaf crates; neither may depend on the other or on `crates/afc-adapters`. Keep `afc-core` provider-neutral and `afc-charter` reusable in both client-side and server-side deployments.
- **Bounded `code` functional space:** Only `exec` and `finish` exist in `CodeToolCall`. `finish` must be the sole tool call on its turn, require non-empty `summary` and `verification`, and never spawn a shell. Plain text and Markdown are never executable.
- **Honest `exec` boundary:** `ShellExecutor` provides workspace `cwd` scoping, environment allowlisting, active-secret redaction, timeouts, and approval/review hooks—it is **not** an OS sandbox. Never claim OS/container isolation where none exists; plug in a sandboxed `CommandExecutor` backend when host isolation is required.
- **3-channel prompt separation:** Keep `charter`, `protocol`, and `project_context` (`AGENTS.md`) distinct across IR, composer, gateway client, and `TurnHandler`. Never duplicate charters or silently demote `system` to `user`.
- **Fail-closed `ModelClient` adapters:** New adapters must enforce `EndpointPolicy`, authenticate via headers (never URL query parameters), preserve `OpaqueReasoning` round-trip, fail closed on `ModelMismatch`, and return `AfcError::UnsupportedReasoningEffort` rather than silently ignoring or approximating an unsupported effort level.
- **Advisory review & accounting:** `CommandReviewer` is strictly advisory and can never grant execution authority. `TurnHandler` must record `TokenUsage` before validating terminal `stop_reason` / response structure.
- **Strict OSS hygiene:** Never commit proprietary organizational charter prose, internal hostnames, or internal token prefixes. Keep `crates/afc/tests/oss_hygiene.rs` passing at all times.

### 3. Develop

Create a feature branch from `upstream/main`:

```bash
git fetch upstream
git checkout -b <your-branch-name> upstream/main
```

Iterate locally and verify your work using the workspace test and smoke-check commands (use `--offline` in sandboxed or offline environments):

- **Format and lint:**
  ```bash
  cargo +stable fmt --all -- --check
  cargo +stable clippy --workspace --all-targets -- -D warnings
  ```

- **Full Rust workspace tests (includes `oss_hygiene` and CLI tests):**
  ```bash
  cargo +stable test --workspace
  ```

- **Scoped crate tests:**
  ```bash
  cargo +stable test -p afc-core
  cargo +stable test -p afc-charter
  cargo +stable test -p afc-adapters
  cargo +stable test -p afc
  ```

- **Zero-API-key local smoke checks:**
  ```bash
  cargo +stable run -p afc -- demo
  cargo +stable run -p charter-deployment
  ```

### 4. Prepare your pull request

Before opening your pull request for review, walk through this checklist:

- [ ] **All offline checks pass with zero warnings:** `cargo +stable fmt --all -- --check`, `cargo +stable clippy --workspace --all-targets -- -D warnings`, and `cargo +stable test --workspace` all pass cleanly.
- [ ] **Smoke checks pass without live credentials:** `cargo +stable run -p afc -- demo` and `cargo +stable run -p charter-deployment` succeed with zero live model calls.
- [ ] **OSS hygiene preserved:** `cargo +stable test -p afc --test oss_hygiene` passes, and no proprietary prose, credentials, or internal hostnames were introduced.
- [ ] **Docs & RFC kept in sync:** Update `README.md`, `AGENTS.md`, or `context/rfcs/` when CLI flags, crate boundaries, or protocol invariants change.
- [ ] **Write clear, scoped commits:** Explain *what* changed and *why* in concise imperative language; keep unrelated changes in separate PRs.
- [ ] **Apache License 2.0:** All contributions to `afc` are made under the [Apache License, Version 2.0](./LICENSE) (`Apache-2.0`).
- [ ] **Sign off every commit (Required DCO):** Every commit **must** carry a valid [Developer Certificate of Origin (DCO)](https://developercertificate.org) sign-off (`git commit -s`).

#### Developer Certificate of Origin (DCO)

> [!IMPORTANT]
> Every commit in your pull request **must** include a `Signed-off-by` trailer matching your **real name** (not a pseudonym, GitHub handle, or bot alias). Pull requests with unsigned commits cannot be merged.

By signing off on your commits, you certify the [Developer Certificate of Origin (DCO) v1.1](https://developercertificate.org)—confirming that you created the contribution or otherwise have the right to submit it under the project's `Apache-2.0` license.

A valid sign-off trailer looks like this at the end of each commit message:

```text
Signed-off-by: Real Name <email@example.com>
```

Make sure your Git author configuration uses your real name and email address:

```bash
git config user.name "Real Name"
git config user.email "email@example.com"
```

Use Git's built-in sign-off flags (`-s` / `--signoff`) to add the trailer automatically:

```bash
# Sign off a new commit
git commit -s -m "feat(adapters): add retry wrapper for retryable transport errors"

# Add a missing DCO sign-off to your most recent commit
git commit --amend --no-edit -s

# Sign off commits across your branch while rebasing onto upstream/main
git rebase --signoff upstream/main
```

### 5. Submit your pull request

1. Push your signed-off branch to your GitHub fork:
   ```bash
   git push -u origin <your-branch-name>
   ```
2. Open a pull request against the `main` branch of [`windstreamai/afc`](https://github.com/windstreamai/afc) (or the active `release/*` branch when targeting a release train).
3. Link the issue your pull request resolves (for example, `Closes #3`), summarize your changes and exact verification commands/results, and call out any protocol or CLI flag changes.

If your work is not ready for final review yet—for example, if you want early design feedback before completing every item in Step 4—open a **Draft** pull request and describe the feedback you are looking for.

### 6. Review process

A maintainer will review your pull request, verify invariants, tests, OSS hygiene, and DCO sign-offs, and either approve and merge your contribution or request adjustments.

If `upstream/main` advances while your pull request is under review or merge conflicts arise, rebase your branch cleanly onto `upstream/main` while preserving `-s` DCO sign-offs on every commit:

```bash
git fetch upstream
git rebase --signoff upstream/main
git push --force-with-lease origin <your-branch-name>
```

Thank you for contributing to `afc`!
