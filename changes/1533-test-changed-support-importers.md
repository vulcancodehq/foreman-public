# fix(testing): select direct importers of changed test support

## What changed

`pnpm test:changed` includes Foreman and Pair tests that directly import changed support files, including Pair fixtures, dynamic literal imports and deleted support paths. Importer selection joins the existing deduplicated test list.

## Why

Support changes could pass branch checks without running their consumers, leaving regressions to surface on main.

## Decisions

Read current top-level suite test sources only when support paths change. Resolve only literal relative imports, including reexports, against the importing file; keep selection pure and the existing selector argument compatible.
