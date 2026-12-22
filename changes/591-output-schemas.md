# feat(contract)!: define versioned command and watch output formats

## What changed

Output format 1 defines closed schemas for watch events, coordinator-read command results and JSON runtime errors. Watch producers use a discriminated union. Producer tests enforce the schemas and require coverage decisions for new JSON commands.

All preview-capable command results now require `dry_run`, including live results. Preview actions and statuses use the live vocabulary. Consumers must read the flag before interpreting the proposed outcome. Human renderers label previews explicitly, and runnable check previews retain exit 0. Runtime failures under `--json` return `{error, exit: 2}` on stdout while preserving stderr diagnostics, usage handling and exit status semantics.

## Why

The coordinator needs checked payload shapes and one reliable preview signal. Schema links replace field lists in the command reference so documentation and consumers share the contract.

## Decisions

Output format 1 is independent of tracker contract 2 and snapshot format 1. Production does not validate output at runtime. Internal diagnostic boundary frames retain their existing wire format and translate at the command result boundary. Verify previews stop at the first Epic without assuming it was closed.

Legacy alert imports retain unknown historical check names instead of borrowing current-head evidence. Live seed preparation reports its required mode flag. Output schema loading and validator compilation are deferred until validation is requested, with each document parsed once.
