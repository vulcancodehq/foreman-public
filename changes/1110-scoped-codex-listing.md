# fix(upgrade): scope the Codex Pair listing to the local marketplace

## What changed

`install-distribution` (and so `foreman upgrade`) and doctor's `lane-pair` check list the Codex Pair plugin with `codex plugin list --marketplace vulcancode-local --json`.

## Why

An unscoped `codex plugin list --json` also requests Codex's remote plugin catalog. Through the lane boundary that request took about 60 seconds, the boundary killed the call after 30 seconds, and the upgrade's lane Codex host was refused at `plugin-list` on every retry.

## Decisions

Doctor's founder `codex-plugin` check and `foreman routes` still list every marketplace, because they check an arbitrary configured plugin rather than Pair.
