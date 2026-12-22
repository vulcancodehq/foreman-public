# chore(lint): enforce AI code rules with a per-file warning budget

## What changed

`pnpm lint:code` now runs type-aware Oxlint (`oxlint-tsgolint`) in one pass with rules aimed at common faults in AI-written code: `any` and unsafe `any` flows, unchecked and non-null assertions, conditions the types already decide, non-exhaustive switches, and limits on complexity, nesting, parameters, function and file length. `scripts/lint-budget.json` records each file's current warning count. Lint fails when a file gains a warning, printing only that file's warnings, and when a file drops below its count until `pnpm lint:budget` records the lower count. `pnpm lint:budget` only lowers counts. The separate assertion lint pass joined the main configuration.

## Why

Lanes write most of the code and repeat the patterns the 2026-12-07 simplification review found. A lint failure stops a pattern on the line that adds it, and the per-file budget lets the rules apply now while existing debt can only shrink.

## Decisions

- Per-file counts instead of one global number, so a failure names the file and a new warning cannot be traded for a fix elsewhere.
- Type-aware rules apply to TypeScript only; untyped Pair and workflow JavaScript gets the other rules.
- CI is unchanged: lanes already run `pnpm lint:code` before every push.
