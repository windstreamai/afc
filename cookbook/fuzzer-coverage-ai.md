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

## Run It Step by Step

### Example A — Rust (`cargo-fuzz` + `cargo-llvm-cov`)

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 \
  --max-steps 25 --max-exec-timeout-secs 600 \
  -C /path/to/rust-repo --output-dir /tmp/afc-fuzz --yes -q \
  "Run cargo fuzz run parse_frame -- -max_total_time=90 (use exec timeout_secs=180). Then run cargo fuzz coverage parse_frame and inspect the uncovered branches in src/parser.rs. Add targeted seed inputs to fuzz/corpus/parse_frame/ (and tighten fuzz/fuzz_targets/parse_frame.rs if needed) to cover those cold branches, then re-fuzz for 90s. If any crash is found, add a deterministic unit regression test, fix the root bug, and verify cargo test passes. Report before/after branch coverage and any bugs fixed in finish."
```

### Example B — Go (`go test -fuzz` + `go tool cover`)

```bash
afc run \
  --provider gemini --model gemini-4-carbon \
  --effort medium --retries 2 \
  --max-steps 25 --max-exec-timeout-secs 600 \
  -C /path/to/go-repo --output-dir /tmp/afc-fuzz --yes -q \
  "Run go test ./pkg/wire -fuzz=FuzzDecode -fuzztime=90s -coverprofile=/tmp/fuzz.cov (use exec timeout_secs=180) and inspect uncovered lines via go tool cover -func=/tmp/fuzz.cov. Add targeted seed corpus entries in pkg/wire/testdata/fuzz/FuzzDecode/ to unlock cold branches, re-run the fuzzer for 90s, turn any failure into a regression test + fix, and verify go test ./... passes. Report before/after coverage and fixes in finish."
```

### Keep Keys Outside the Fuzzing Sandbox

Fuzz targets deliberately exercise malformed inputs and crash paths. Run `afc` on the host and delegate every command into a fuzzing container via `--exec-cmd`:

```bash
afc run \
  --provider openai --model gpt-6-astra \
  --effort medium --retries 2 --max-exec-timeout-secs 600 \
  --exec-cmd "docker exec -i fuzzbox /bin/bash -c" \
  --output-dir /tmp/afc-fuzz --yes -q \
  "Run the fuzz target, inspect uncovered branches, expand the seed corpus, fix any crashes with regression tests, and report coverage before/after in finish."
```

---

## Ready-to-Run Script

Use [`scripts/fuzz-coverage-loop.sh`](scripts/fuzz-coverage-loop.sh) to run multiple coverage-guided fuzzing rounds against any repo and fuzz/coverage commands:

```bash
./cookbook/scripts/fuzz-coverage-loop.sh \
  /path/to/repo \
  "go test ./pkg/wire -fuzz=FuzzDecode -fuzztime=90s -coverprofile=/tmp/fuzz.cov" \
  "go tool cover -func=/tmp/fuzz.cov" \
  "go test ./..."
```

Run 3 iterative rounds inside a container with keys loaded via [Varlock](varlock-secrets.md):

```bash
ROUNDS=3 \
FUZZ_PROVIDER=openai FUZZ_MODEL=gpt-6-astra \
AFC_EXEC_CMD="docker exec -i fuzzbox /bin/bash -c" \
varlock run -- ./cookbook/scripts/fuzz-coverage-loop.sh \
  /path/to/repo \
  "cargo fuzz run parse_frame -- -max_total_time=90" \
  "cargo fuzz coverage parse_frame" \
  "cargo test --workspace"
```

---

## Give This Pattern to a Supervising Agent

Paste this snippet into an `AGENTS.md` or factory orchestrator prompt:

````markdown
To hunt deep parser, protocol, or state-machine bugs with coverage-guided fuzzing via `afc`:
1. Run `afc run --max-exec-timeout-secs 600 --yes -q` instructing the model to execute a bounded fuzz run (`60s`–`120s` using `exec.timeout_secs`), collect branch/line coverage, and inspect the coldest uncovered paths.
2. Have the agent synthesize targeted seed corpus entries (or structured fuzz invariants) specifically for those uncovered branches, then re-run the fuzzer and compare coverage before/after.
3. For every crash or invariant violation found, require a minimized deterministic unit regression test, a root-cause fix, and a clean re-fuzz + full test suite verification before calling `finish`.
4. Use `--exec-cmd "docker exec -i <container> /bin/bash -c"` when fuzzing untrusted or native C/C++/unsafe code so API keys remain on the host.
````

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
