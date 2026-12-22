# fix(diagnostic): distinguish setup failures from matched reproductions

## What changed

Add optional `--reproduced-match` fixed-text matching against retained attempt logs. Unmatched nonzero attempts report failed instead of reproduced. Configure per-repository `run_setup` argv in founder-owned diagnostic.json to prepare scratch checkouts once before attempts, with retained preparation logs and blocked outcomes on failure. All diagnostic child steps receive CI=true.

## Why

Package-manager and missing-database failures can otherwise look like reproduced test defects. Diagnostics need scratch database preparation without hand-written command wrappers.

## Decisions

Preserve the existing exit-status criterion and command digests when the optional marker and preparation are absent. Preparation uses the existing credential-free boundary, budget and cancellation channel, with an optional request field enabled by the diagnostic CLI. Existing PR-check and Visual QA callers keep their preparation ordering.
