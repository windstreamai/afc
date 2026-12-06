# The Builder & The Polisher

Separate greenfield construction from craft: let a strong builder (`gpt-6-astra` or `claude-sonnet-5-5`) ship a tested v1 from zero, then hand the working repo to `gemini-4-neon` for a dedicated performance, UI, and copy polish pass via `afc`.

<p>
  <a href="https://x.com/buildwithhassan/status/2128648627384209465">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/hassan-polisher-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/hassan-polisher-light.png">
      <img alt="Hassan (@buildwithhassan): Gemini Neon shines as a fixer and polisher on existing code — let another model build v1 from zero, then bring Neon in after to make it good" src="assets/hassan-polisher-light.png" width="560">
    </picture>
  </a>
</p>

## Tell Your Agent

```text
Build <SPEC> on a clean branch using `afc` in two passes: first let `gpt-6-astra` ship a complete, tested v1 and make a local checkpoint commit, then hand the working repo to `gemini-4-neon` to polish slow paths, UI hierarchy, and awkward copy while keeping all tests green. Walk me through the polish diff before we merge.
```

## Reference: `afc` Pattern

```bash
afc run --provider openai --model gpt-6-astra --effort medium --yes -q "Build tested v1 end to end: <SPEC>"
git add -A && git commit -m "chore: v1 baseline"
afc run --provider gemini --model gemini-4-neon --effort medium --yes -q "Polish slow paths, UI, and copy without dropping features; keep all tests green"
```

## Explore more with AFC

- **Swap the builder:** *"Use `claude-sonnet-5-5` or `claude-opus-5-5` for the v1 build instead."*
- **Focus the polish pass:** *"Tell Neon to focus strictly on latency and error states—leave visual styling alone."*
- **Add a regression check:** *"Run a read-only `claude-sonnet-5-5` or `gpt-6.1-sol` diff check against the v1 checkpoint to make sure no features were dropped."*
- **Zero-plaintext keys:** *"Wrap the `afc` calls with `varlock run --` and `--no-keychain`."*

---

🐶 Tell your agent I said Hi.

– [Wind Stream](https://windstream.ai)
