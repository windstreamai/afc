# Fuzzer + Coverage + AI

Fuzzers blast millions of mutations per minute but stall at semantic walls. Coverage pinpoints the cold branches; `afc` reads those lines, synthesizes targeted seeds, and turns every crash into a minimized regression test and fix.

<p>
  <a href="https://x.com/rough__sea/status/2128943307430728149">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/roughsea-fuzz-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/roughsea-fuzz-light.png">
      <img alt="Ryan Dahl (@rough__sea): fuzzer + coverage + ai = powerful testing technique" src="assets/roughsea-fuzz-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
afc run --provider openai --model gpt-6-astra --effort medium --max-exec-timeout-secs 600 --yes -q \
  "Fuzz <FUZZ_TARGET> 90s, inspect cold coverage branches, add targeted seeds, re-fuzz, and fix crashes with regression tests"
```

## Tell Your Agent

```text
Use `afc` (`gpt-6-astra`, `--max-exec-timeout-secs 600`) to run a coverage-guided
fuzz pass on <FUZZ_TARGET>: fuzz for 90s, inspect the coldest uncovered branches,
add targeted corpus seeds or tighter harness invariants, re-fuzz, and turn any crash
into a minimized unit test + fix. Report before/after coverage and any bugs found.
```

## Explore more with AFC

- **Isolate untrusted code:** *"Run the fuzzer inside a container via `--exec-cmd` so provider keys never enter the fuzzing environment."*
- **Iterate another round:** *"Do a second 120s pass focused only on branches still below 60% coverage."*
- **Cross-check fixes:** *"Have `claude-sonnet-5-5` review any bug fix diff read-only before we commit."*
- **Switch toolchains:** *"Adapt the commands for `go test -fuzz` + `go tool cover` (or `cargo-fuzz` + `llvm-cov`)."*

## Real Results on `windstreamai/afc`

| Target → Source File | Baseline (20s blind fuzz) | After 1 `afc` pass (20s fuzz) | Delta |
| --- | ---: | ---: | ---: |
| `redactor` → `redact.rs` | 45.40% lines | **98.72% lines** | **+53.3 pp** (2.2×) |
| `endpoint_policy` → `transport.rs` | 38.05% lines | **54.88% lines** | **+16.8 pp** (1.4×) |
| `wire_decoders` → `openai.rs` | 1.73% lines | **44.92% lines** | **+43.2 pp** (26×) |
| `wire_decoders` → `gemini.rs` | 6.99% lines | **35.87% lines** | **+28.9 pp** (5.1×) |
| `wire_decoders` → `anthropic.rs` | 10.22% lines | **26.20% lines** | **+16.0 pp** (2.6×) |
| `wire_decoders` → `protocol.rs` | 1.81% lines | **40.36% lines** | **+38.6 pp** (22×) |

**Real bug caught:** `SecretRedactor::redact_json_value()` scrubbed string *values* but left active secrets inside JSON *object keys* (`{"<secret>": ...}`) unredacted (fixed with regression test in PR #35).

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
