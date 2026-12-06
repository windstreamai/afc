# Fuzzer + Coverage + AI: Coverage-Guided Bug Hunting

Fuzzers are great at exploring millions of mutations per minute, and terrible at crossing semantic walls—magic headers, nested grammars, multi-step state machines, and subtle invariants. **Coverage** tells you *exactly* which branches the fuzzer failed to reach; an **AI agent in a shell** reads those cold lines, crafts targeted seed inputs or sharper fuzz harnesses to unlock them, and turns every crash into a minimized regression test and fix.

**`afc`** fits this loop naturally: a single `exec` call can run a 2-to-5-minute fuzz campaign via model-requested `timeout_secs` (clamped by `--max-exec-timeout-secs`), inspect `llvm-cov` or `go tool cover` output directly, and keep model API keys outside the fuzzing container via `--exec-cmd`.

## The Inspiration

<p>
  <a href="https://x.com/rough__sea/status/2128943307430728149">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/roughsea-fuzz-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/roughsea-fuzz-light.png">
      <img alt="Ryan Dahl (@rough__sea): fuzzer + coverage + ai = powerful testing technique" src="assets/roughsea-fuzz-light.png" width="560">
    </picture>
  </a>
</p>

## The Closed Loop

| Step | Actor | What happens |
| --- | --- | --- |
| **1. Fuzz** | `cargo-fuzz` / `go test -fuzz` / `libFuzzer` / `atheris` | Blasts mutations at the target for a bounded window (`60s`–`300s`) and saves corpus + any crash artifacts |
| **2. Measure coverage** | `llvm-cov` / `go tool cover` / `lcov` | Pinpoints exact uncovered functions and branches where the fuzzer stalled |
| **3. Break open cold branches** | `afc` (`gpt-6-astra` or `gemini-4-carbon`) | Reads the uncovered source lines, adds targeted seed corpus files or tighter structured fuzz harnesses, and re-runs the fuzzer |
| **4. Fix & lock in** | `afc` (builder) + optional cross-provider reviewer | Turns every discovered crash into a deterministic unit regression test, fixes the bug, and verifies the full suite + re-fuzz pass cleanly |

## Real Results on `windstreamai/afc`

Running this exact loop against four `cargo-fuzz` targets in [`fuzz/`](../fuzz/) (`split_shell_words`, `redactor`, `endpoint_policy`, `wire_decoders`) showed how quickly coverage-guided seed synthesis breaks through semantic walls where blind fuzzing stalls:

| Target → Source File | Baseline (20s blind fuzz) | After 1 `afc` pass (20s fuzz) | Delta |
| --- | ---: | ---: | ---: |
| `redactor` → `redact.rs` | 45.40% lines | **98.72% lines** | **+53.3 pp** (2.2×) |
| `endpoint_policy` → `transport.rs` | 38.05% lines | **54.88% lines** | **+16.8 pp** (1.4×) |
| `wire_decoders` → `openai.rs` | 1.73% lines | **44.92% lines** | **+43.2 pp** (26×) |
| `wire_decoders` → `gemini.rs` | 6.99% lines | **35.87% lines** | **+28.9 pp** (5.1×) |
| `wire_decoders` → `anthropic.rs` | 10.22% lines | **26.20% lines** | **+16.0 pp** (2.6×) |
| `wire_decoders` → `protocol.rs` | 1.81% lines | **40.36% lines** | **+38.6 pp** (22×) |

**Real bug caught:** the `redactor` fuzzer found that `SecretRedactor::redact_json_value()` scrubbed string *values* but left active secrets embedded in JSON *object keys* (`{"<secret>": ...}`) unredacted. Fixed in `afc-core` with a deterministic regression test and re-fuzzed cleanly under the stricter invariant.

---

## Tell Your Agent

Paste these instructions into your coding agent (or `AGENTS.md`) to run coverage-guided fuzzing with `afc`:

````markdown
Run a coverage-guided fuzzing pass on `<FUZZ_TARGET>` using `afc`:

1. Invoke `afc run --provider openai --model gpt-6-astra --effort medium --retries 2 --max-steps 25 --max-exec-timeout-secs 600 --output-dir .afc-fuzz --yes -q` (or `--provider gemini --model gemini-4-carbon`).
2. Instruct it to:
   - Run a bounded baseline fuzz pass (`60s`–`120s`, using `exec.timeout_secs`) and collect line/branch coverage (`cargo fuzz coverage` + `llvm-cov`, or `go test -fuzz -coverprofile` + `go tool cover`).
   - Read the coldest uncovered source branches where the fuzzer stalled.
   - Synthesize targeted seed corpus files (or sharper structured fuzz invariants) specifically for those uncovered paths, then re-run the fuzzer and compare before/after coverage.
   - For every crash or invariant failure found, add a minimized deterministic unit regression test, fix the root bug, and verify both the full test suite and a clean re-fuzz pass.
3. For untrusted parsers or native C/C++/unsafe targets, pass `--exec-cmd "docker exec -i <fuzzbox> /bin/bash -c"` (or an `hourglass` wrapper) so API keys stay strictly on the host.
4. Report before/after branch coverage and any bugs fixed.
````

---

## Under the Hood (`afc` Commands)

### Rust (`cargo-fuzz` + `llvm-cov`)

```bash
afc run --provider openai --model gpt-6-astra --effort medium --retries 2 \
  --max-steps 25 --max-exec-timeout-secs 600 \
  -C /path/to/rust-repo --output-dir /tmp/afc-fuzz --yes -q \
  "Run cargo fuzz run parse_frame -- -max_total_time=90 (use exec timeout_secs=180). Collect coverage with cargo fuzz coverage parse_frame, inspect uncovered branches, add targeted corpus seeds, re-fuzz for 90s, turn any crash into a unit regression test + fix, verify cargo test passes, and report before/after coverage in finish."
```

### Go (`go test -fuzz` + `go tool cover`)

```bash
afc run --provider gemini --model gemini-4-carbon --effort medium --retries 2 \
  --max-steps 25 --max-exec-timeout-secs 600 \
  -C /path/to/go-repo --output-dir /tmp/afc-fuzz --yes -q \
  "Run go test ./pkg/wire -fuzz=FuzzDecode -fuzztime=90s -coverprofile=/tmp/fuzz.cov (use exec timeout_secs=180), inspect uncovered lines via go tool cover -func=/tmp/fuzz.cov, add targeted seeds in pkg/wire/testdata/fuzz/FuzzDecode/, re-fuzz 90s, fix any crashes with regression tests, and report before/after coverage in finish."
```

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
