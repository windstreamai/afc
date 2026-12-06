# The Chainsaw & The Lead

Break model overcaution by pairing a bold simplifier (`gemini-4-neon`), a Lead Architect (`claude-fable-5-2`), and a decisive builder (`gpt-6-astra`) via `afc`.

<p>
  <a href="https://x.com/spyced/status/2128678858484256942">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/spyced-chainsaw-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/spyced-chainsaw-light.png">
      <img alt="Jonathan Ellis (@spyced): Fable is ridiculously smart, just (like Opus) overcautious — showing Neon's chainsaw plan unlocks seven ways to make it better" src="assets/spyced-chainsaw-light.png" width="560">
    </picture>
  </a>
</p>

<p>
  <a href="https://x.com/KomaTypedCode/status/2128727511550853283">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/koma-lead-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/koma-lead-light.png">
      <img alt="Koma (@KomaTypedCode): Add Astra there, and make Fable the Lead, and watch how Fable suddenly becomes 10x better" src="assets/koma-lead-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
afc run --provider gemini --model gemini-4-neon --effort medium --yes -q "Plan-only chainsaw simplification of <TARGET> -> .afc-plan-neon.md"
afc run --provider anthropic --model claude-fable-5-2 --effort medium --yes -q "Lead Architect: critique .afc-plan-neon.md -> .afc-plan-lead.md"
afc run --provider openai --model gpt-6-astra --effort medium --yes -q "Implement .afc-plan-lead.md and verify build/lint/tests"
```

## Tell your agent

```text
Simplify <TARGET> on a clean branch using `afc`: first have `gemini-4-neon` draft an
aggressive read-only deletion/simplification plan, then have `claude-fable-5-2` act
as Lead Architect to critique and sharpen that plan without losing invariants. Show
me the Lead’s spec before handing implementation to `gpt-6-astra`.
```

## Explore more with AFC

- **Swap the Lead:** *"Use `claude-opus-5-5` as Lead Architect if `claude-fable-5-2` isn’t enabled."*
- **Review before merging:** *"Have the Lead model run a read-only P0/P1 review on `git diff` once `gpt-6-astra` finishes."*
- **Check receipts:** *"Save every stage to `.afc-chainsaw/` and show me `afc inspect -q` totals and net LOC deleted."*
- **Sandbox it:** *"Run all `afc` calls inside our dev container with `--exec-cmd`."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
