# PR Compression with Fable (`7,100 → 200 LOC`)

When daily feature work runs on `gemini-4-neon` (or `gpt-6-astra`), spare Claude quota pays its highest dividend right before merge: point `claude-fable-5-2-high` at a working PR branch inside an isolated worktree via `afc` to collapse thousands of lines of scaffolding down to the smallest idiomatic diff against `origin/main`—while keeping every test green and preserving your original branch untouched for side-by-side comparison.

<p>
  <a href="https://x.com/JinjingLiang/status/2130446631535550932">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/jinjing-fable-compress-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/jinjing-fable-compress-light.png">
      <img alt="Jinjing Liang (@JinjingLiang): Are you using more Neon? Use your excess Claude usage for Fable. Fable converted a 7,100 line PR into 200 lines." src="assets/jinjing-fable-compress-light.png" width="560">
    </picture>
  </a>
</p>

<p>
  <a href="https://x.com/JinjingLiang/status/2130447688567279719">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/jinjing-codex-scope-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/jinjing-codex-scope-light.png">
      <img alt="Jinjing Liang (@JinjingLiang): To be fair, btw, Codex has a hand in the 7k line PR lol. It's true it can expand the scope." src="assets/jinjing-codex-scope-light.png" width="560">
    </picture>
  </a>
</p>

## Reference: `afc` Pattern

```bash
# Keep the working PR branch intact; spin up an isolated compression worktree
git worktree add -b compress/$(git branch --show-current) ../wt-compress HEAD

afc run -m claude-fable-5-2-high -C ../wt-compress -yq \
  "Collapse git diff origin/main...HEAD to the smallest idiomatic implementation without dropping behavior or test coverage. Delete redundant abstractions, reuse existing repo primitives, run the full test suite, and report before/after git diff --shortstat origin/main...HEAD in finish."
```

## Tell your agent

```text
Before we merge this branch, spin up a separate `compress/<branch>` git worktree
and use `afc` with `claude-fable-5-2-high` to compress `git diff origin/main...HEAD`
to its smallest idiomatic form without losing behavior or test coverage. Keep our
original branch untouched, verify all tests pass in the compressed worktree, and
show me before/after `git diff --shortstat` plus key structural cuts so I can pick.
```

## Explore more with AFC

- **Lock the behavioral tests:** *"Add `--allow-path src/**` so Fable must pass the exact test suite our builder wrote under `tests/**` without weakening assertions."*
- **Neon daily, Fable pre-merge:** *"Iterate fast on the feature in `gemini-4-neon`, then spend spare Claude usage on one `claude-fable-5-2-high` compression pass per PR."*
- **Fallback when Fable isn't enabled:** *"Run the same compression pass with `-m claude-opus-5-5-high` and compare net LOC deleted."*
- **Audit behavioral parity:** *"Run `-m gpt-6.1-sol --read-only` to compare `compress/<branch>` against the original branch for any dropped edge cases before swapping (see [Anti-Scope-Creep Review Loops](anti-scope-creep-review.md) to stop the 7k-line expansion up front)."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
