# fix(package): ship the contract snapshot example that CONTRACT.md links to

## What changed

Include `contract/examples/` in the published package and check that files linked within `contract/CONTRACT.md` are packed. Count example changes as release source.

## Why

Snapshot producers need the linked synthetic example in the installed package, and future edits to shipped examples need a release.

## Decisions

Only links that resolve inside `contract/` are covered. Links to `docs/` and `changes/` remain outside the published contract files.
