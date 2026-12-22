# fix(visual-qa): keep clean passes for unchanged replay inputs

## What changed

Foreman offers prior passed rounds from the same PR and merge-base. Pair reuses a clean pass only when the declaration apart from the head commit and all retained screenshot pixels and measurement values match. Reused rounds retain the current head's identity and evidence and identify their source. Older helpers get one retry without candidates.

Browser replays fix Date at 2026-01-01T12:00:00.000Z before navigation, keeping timers running. Missing clock support refuses replay.

## Why

An assessor can judge identical evidence differently on a later head. Reusing an eligible pass avoids spending a lane attempt on that changed reading. A fixed browser clock also stabilizes time-dependent head and merge-base evidence.

## Decisions

Keep exact pixel comparisons, existing merge-base classification and attempt accounting. Product server times and live data require product fixture pinning; live confirmation belongs to the coordinator after Pair deployment.
