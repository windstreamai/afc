# Real-Time Anti-Sandbagging Monitor

Long-horizon working models can burn over half their tool budget on `sleep`, status polling, and wait ceremony while barely touching code. Pairing your preferred builder with a real-time `gemini-4-neon` monitor over `afc`'s live `.events.jsonl` stream and `afc board` catches sandbagging mid-flight—injecting `@worker` course corrections into the worker's next tool result and reporting issues back in real time without killing the run.

<p>
  <a href="https://x.com/dshaw/status/2130543454552015304">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/dshaw-sandbagging-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/dshaw-sandbagging-light.png">
      <img alt="Dan Shaw (@dshaw) quoting Stefan Penner (@stefanpenner): AKA sandbagging. Use AFC to have Neon monitor your preferred working model and report issues in real time" src="assets/dshaw-sandbagging-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
BOARD=/tmp/afc-board.jsonl
RUNS=/tmp/afc-runs

# 1. Preferred working model streams live step events & receives mid-flight @worker nudges
afc run -m gpt-6-astra --output-dir "$RUNS" --board "$BOARD" --as worker -yq "<TASK>" &
WORKER_PID=$!

# 2. Neon monitors edit-to-poll ratio in real time and posts @worker blockers + live reports
while kill -0 "$WORKER_PID" 2>/dev/null; do
  sleep 20
  kill -0 "$WORKER_PID" 2>/dev/null || break
  afc run -m gemini-4-neon --board "$BOARD" --as neon-monitor --max-steps 4 -yq \
    "Audit $RUNS/*.events.jsonl and git diff --stat. If @worker is sandbagging (sleep/poll loops or >3 non-editing steps without progress), post a @worker blocker on $BOARD with the exact next edit and report the issue in finish."
done
wait "$WORKER_PID"
```

## Tell your agent

```text
Keep our working model on track on <TASK> by running a real-time `gemini-4-neon`
monitor via `afc` (`--max-steps 4`) against the live `.events.jsonl` command log
and `git diff --stat`. Have Neon flag sandbagging immediately—`sleep`/wait loops,
polling ceremony, or >3 non-editing steps without progress—posting mid-flight
`@worker` course corrections over `afc board` and reporting issues back to me in
real time.
```

## Explore more with AFC

- **Diagnose a local model:** Follow [Diagnose a Local Model](local-model-diagnostics.md) to compare Bionic and AFC with a passive observer before introducing coaching. Use a separate evidence workspace for the observer, especially while the worker is editing.

- **Monitor your interactive harness directly:** *"Run a periodic `afc run -m gemini-4-neon --read-only -yq` check on `git diff --stat` and our command log while you work, and surface any wheel-spinning immediately."*
- **Enforce an edit-ratio circuit breaker:** *"If polling or wait commands exceed 30% of steps with zero `git diff` growth across two Neon checks, stop and bring the blocker to me."*
- **Supervise a parallel swarm:** *"Have one `neon-monitor` watch all `--worktree` workers on `.afc/board.jsonl` and nudge whichever slice stalls."*
- **Cap runaway polling budgets:** *"Combine `--board` monitoring with `--max-tokens 250000` so stalled loops fail closed on token ceiling."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
