# refactor(config): share Pair configuration across Pair and Foreman

## What changed

The Pair CLI and `foremand` now resolve Pair settings with `foreman-host-config`. Pair uses the shared atomic `0600` writer, and `foremand` keeps its trusted ancestor, owner, and mode checks for user config files.

## Why

Both consumers apply the same key and model validation, including the launcher evidence policy required by Contract §2.

## Decisions

Foreman YAML has its own layer. Pair resolves parent components in `--cwd` before opening `.pair.json` and reports the caller's path in its output. The shared reader refuses non-regular `.pair.json` files, including dangling symlinks. Explicit `null` values retain their source when they select the designer defaults.
