# feat(contract): accept an empty lane touches list

## What changed

Contract 2 accepts an explicit `touches: []` for a lane that edits no file. The key remains required and empty-string entries remain invalid. Synthetic schema, lint, planner and refinement tests cover this footprint.

## Why

Issue-body investigations can declare their actual footprint without placeholder file touches that block unrelated lanes.

## Decisions

Keep contract version 2: this extension only accepts previously invalid blocks. Reads and resource admission rules remain unchanged. Refinement template safeguards are tracked separately in #274.
