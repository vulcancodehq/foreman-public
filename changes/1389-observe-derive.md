# refactor(status): derive status, reconcile and handover from one observation

## What changed

`status`, `reconcile` and `handover` gather one `Observation` (`src/observation/observe.ts`) and render one pure `derive` result (`src/observation/derive.ts`): plan, PR attention, main health and alerts. `deriveStatus` and `deriveHandover` no longer plan, parse the config or compute attention themselves, and reconcile plans once instead of twice.

PR attention reasons, their order and the gate labels are defined once in `src/watch/pr-attention.ts`. Lane facts are one `LaneView` record per lane instead of six parallel maps. Watch takes its refinement count and issue states from one planning call and samples stalled and overdue lanes through the helper the commands use.

Command JSON, watch events, attention fingerprints and the saved `watch.json` are unchanged.

## Why

The three commands and watch each gathered the same inputs and recomputed attention, health and alerts with their own copies of the reason order and gate labels, so a rule change had to be made in several places.

## Decisions

- `watch.json` keeps its six lane fields, written by one projection (`savedWatchState`); a restored baseline carries no lane views, because nothing reads lane facts from the previous state.
- Watch shares the vocabulary, `LaneView`, the lane sampling and the planning call, but does not call `derive`: it feeds attention its own clock, the lanes after this poll's exits and the occupied-issue set, and `derive` over the snapshot would change its events.
- `Observation.release` is null when the release source was not read; status then detects it from the configuration as before.
- Operator-only alerts (seeds, distribution and reviewer-copy drift, Visual QA watch) are appended after the derived alerts, which is their existing position.
- The repeated watch test setup moved to `test/support/watch-harness.ts`, and PR attention cases became one table in `test/pr-attention.test.ts` whose fingerprints were produced by `main`.
