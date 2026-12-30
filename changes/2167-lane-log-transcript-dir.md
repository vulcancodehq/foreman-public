# refactor(foremand): store lane logs through TranscriptDir

## What changed

`LaneLogDir` delegates opening, tail repair, listing and removal of lane logs to
`foreman_ipc::transcript::TranscriptDir`. `TranscriptFile` gains a shrink-only `truncate`.

## Why

Both types implemented the same private-file checks and tail repair.

## Decisions

- `LaneLogDir` still creates a missing `logs/` parent at `0700`, through the opt-in
  `TranscriptDir::with_private_parent`. `TranscriptDir` keeps its `0755` default for other callers.
- `LaneLogDir` refuses a file name that is not a canonical `<uuid>.jsonl`.
