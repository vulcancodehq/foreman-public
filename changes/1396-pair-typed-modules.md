# refactor(pair): split the runner into typed modules

## What changed

`packages/pair/bin/pair.mjs` is now a command table over typed sibling modules for configuration, GitHub access, jobs, arguments, the reviewer harness, performance evidence, reviews, merging and serve. `pnpm typecheck` checks them through `packages/pair/tsconfig.json`. Commands, flags, output, exit codes and the persisted job, result, loop and ledger files are unchanged.

- The run mode is an explicit value passed from the entry instead of a process-wide flag.
- One function, `endJob`, ends a job and records its pending check outcome.
- `gh` access goes through one runner and one page reader in `github.mjs`.
- Subcommand flags are `util.parseArgs` tables in `args.mjs`.
- Per-key configuration checks are read from `config.schema.json`, and `scripts/config-schema.mjs` writes its model lists from the catalogue.
- `merge-plan` decides in a pure `planMerge(facts)`.
- The Codex host README is generated from the Claude Code one when a distribution is built, and is no longer committed.

## Why

The 8,185-line runner carried 197 lint warnings, was not type-checked and repeated its GitHub calls, paging, argument parsing and job endings in several places.

## Decisions

- `gh` reads that return JSON now share a 30 second timeout and a 16 MiB output limit, including reads that had no timeout. Writes sent through `gh` keep none.
- A value that fails a `gh` page check is reported as `gh returned invalid <what>`.
- An installed Pair copy needs the whole `bin` directory: a copy holding only `pair.mjs` fails at import.
- Malformed state that used to end in a `TypeError` now ends in a named error; the exit status is the same.
