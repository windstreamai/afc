# Observability-Driven Feature Development

Without runtime telemetry, coding agents guess at behavior from static source and ship features whose tests pass while hiding N+1 queries, swallowed errors, or latency spikes. Wiring lightweight structured observability up front—even in a small demo (JSONL or OpenTelemetry spans/logs, or [`trail`](https://github.com/windstreamai/trail) for zero-config OTLP trace capture and CLI queries)—turns runtime reality into deterministic `exec` feedback: `afc` exercises the feature, queries live spans and error rates mid-loop, fixes what the traces expose, and cites concrete telemetry evidence in `finish`.

<p>
  <a href="https://x.com/Paul_Kinlan/status/2130684046627962911">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/kinlan-observability-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/kinlan-observability-light.png">
      <img alt="Paul Kinlan (@Paul_Kinlan): Even if it's just a small demo, ask your LLM / Agent Harness to integrate observability into your projects, and then ask them to use that data during development of features. You will thank me later." src="assets/kinlan-observability-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
# 1. Wire structured telemetry once & record how to query it in AGENTS.md
afc run -m gemini-4-neon -yq \
  "Integrate lightweight structured JSONL/OTLP span and error logging (trace_id, operation, status, duration_ms) into .traces/dev.jsonl (or OTLP endpoint), verify spans emit during a smoke test, and document the trace query commands in AGENTS.md."

# 2. Build features using live trace & error data during development
afc run -m gpt-6.1-sol -yq \
  "Implement <FEATURE>, exercise it with realistic requests, inspect emitted spans and errors in .traces/dev.jsonl (checking N+1 calls, error attributes, and duration_ms), fix any anomalies you observe, and report concrete trace metrics in finish."

# 3. Cross-provider review over both git diff AND captured runtime traces
afc run -m claude-sonnet-5-5 --read-only -y \
  "Review git diff origin/main...HEAD alongside .traces/dev.jsonl. Flag any uninstrumented failure paths, redundant span waterfalls, or latency regressions."
```

## Tell your agent

```text
Integrate lightweight structured observability into this project first (even if
it's just a small demo—emit JSONL or OpenTelemetry spans/logs with trace_id,
operation, status, and duration_ms, and document how to query them in AGENTS.md).
Then, for every feature we build with `afc`, exercise the code, query that live
telemetry during development to catch silent errors, N+1 calls, or latency spikes,
and require concrete trace evidence in `finish` verification.
```

## Explore more with AFC

- **Query OTLP spans directly with [`trail`](https://github.com/windstreamai/trail):** *"Point `OTEL_EXPORTER_OTLP_ENDPOINT` at `trail` so `afc` workers query spans, structured logs, and latency percentiles from `exec` without grepping raw stdout."*
- **Lock trace budgets into tests:** *"Assert max span counts (catching N+1 queries) and zero unexpected error spans in integration tests—turning Layer 5 runtime data into [Deterministic Codebase Hardening](deterministic-codebase-hardening.md)."*
- **Close the loop with [Recursive Self-Improvement (RSI)](recursive-self-improvement.md):** *"Hand a failing `trace_id` to `afc run --worktree` so the agent reproduces the exact span sequence before patching."*
- **Correlate harness turns with app traces:** *"Pair `--output-dir .afc-runs` (`.events.jsonl` agent steps) with your app's trace stream to see which edit moved latency or error rate."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
