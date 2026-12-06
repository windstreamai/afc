# The Multi-Model Design Panel

Fan out three read-only frontier models in parallel via `afc`—each with a distinct specialist lens—then discuss their agreements, disagreements, and tradeoffs with your agent before writing code.

<p>
  <a href="https://x.com/geoffwoo/status/2129419543588356579">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/geoffwoo-panel-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/geoffwoo-panel-light.png">
      <img alt="Geoff Woo (@geoffwoo): rebuilding my stock trading ai with neon as orchestrator and panel of neon, astra, and fable for architecture and specs" src="assets/geoffwoo-panel-light.png" width="560">
    </picture>
  </a>
</p>

## Tell Your Agent

```text
Use `afc` to run a parallel read-only design panel on this repo for <GOAL> with `gemini-4-neon` (architecture), `gpt-6-astra` (risk & execution), and `claude-fable-5-2` (validation & rigor). Synthesize where they agree, where they disagree, and a scoped build roadmap—then let’s review the tradeoffs together before writing code.
```

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/design-panel-reel-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/design-panel-reel-light.svg">
    <img alt="loupe reel walkthrough: afc parallel 3-model read-only design panel" src="assets/design-panel-reel-dark.svg" width="820">
  </picture>
</p>

## Reference: `afc` Pattern

```bash
afc run --provider gemini --model gemini-4-neon --effort medium --yes --json "Read-only architecture audit for <GOAL>..." &
afc run --provider openai --model gpt-6-astra --effort medium --yes --json "Read-only risk & execution audit for <GOAL>..." &
afc run --provider anthropic --model claude-fable-5-2 --effort medium --yes --json "Read-only validation & rigor audit for <GOAL>..." &
wait
```

## Explore more with AFC

- **Tailor the lenses:** *"Swap the three lenses to Alpha/Macro, Portfolio/Risk, and Statistical Validation."*
- **Swap a panelist:** *"Use `claude-opus-5-5` instead of `claude-fable-5-2`, and keep receipts in `.afc-panel/`."*
- **Isolate execution:** *"Run the panelists inside an `--egress none` `hourglass` sandbox via `--exec-cmd`, or wrap `afc` with `varlock run --`."*
- **Move to build:** *"We agree on option B—save the spec and build it using the Builder & Polisher pattern."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
