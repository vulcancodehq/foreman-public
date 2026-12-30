# refactor(coordinator): budget rendered startup skill bytes directly

## What changed

The startup budget test compares the rendered startup skill and reference files with a byte ceiling for each host. `test/fixtures/startup-context.json` is deleted.

## Why

Nothing validated the hand-maintained CLI payloads in the fixture, so they could drift from real output unnoticed.

## Decisions

Each ceiling is the previous 27,500-byte total minus the fixture's rendered bytes for that host, so no host budget is relaxed. Live `bootstrap --startup` and `handover` output sizes are not measured by this test.
