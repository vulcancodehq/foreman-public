# chore(style): enforce blank-line spacing alongside Prettier

## What changed

Added ESLint Stylistic blank-line rules through Oxlint for functions, classes, test clauses and hooks, and return statements. `pnpm format` applies spacing fixes before Prettier; `pnpm lint:code` reports missing spacing. Applied the rules to existing sources and documented the workflow.

## Why

Prettier preserves existing blank lines but does not insert them, leaving dense code even after formatting.

## Decisions

Keep the existing Oxlint runner and Prettier defaults. Enable only the requested spacing rule from the plugin. Ordinary consecutive declarations and assertions stay grouped. The format command enables only the spacing rule so unrelated lint findings do not block Prettier. Imported files that receive spacing changes are marked adapted in their provenance inventories.
