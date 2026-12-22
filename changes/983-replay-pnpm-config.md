# fix(pair): carry pnpm setup configuration into replay recipe commands

## What changed

When `qa-replay run|session --setup-argv` runs a pnpm install, the runner now exports that argv's `--offline`, `--store-dir` and `--config.*` settings as `pnpm_config_*` variables to setup, launch, doctor, drive and cleanup. Other setup executables add nothing.

## Why

The pilot repository's replay recipe runs its serve command, which runs `pnpm build`. Inside the replay's scrubbed environment, pnpm checked dependencies against its default store, saw `node_modules` installed from the boundary's private store, tried to purge it and aborted without a TTY. Every UI replay then waited until its budget expired, so no pilot UI PR could pass the required Visual QA check.

## Decisions

- The fix lives in qa-replay, not the diagnostic boundary, because qa-replay builds the recipe environment from a fixed set of keys and drops the boundary's environment.
- Export matching configuration instead of turning off pnpm's dependency check, so a recipe's own pnpm calls stay verified and offline.
