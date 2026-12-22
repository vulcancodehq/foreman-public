# refactor(eval)!: delete the simulated scenario harness

## What changed

`pnpm scenarios`, its scripted agent, the 59 simulated-only scenarios with their graders, the coverage lists, the regression transforms and the CI scenario shard are gone. `foreman eval` keeps its 30 cases, blinded live comparison, judge, spend cap and version-1 `eval-report.json`; the code it runs now lives under `scripts/eval`. The runner's own `report.json` no longer carries coverage fields (`coverage`, per-scenario `covers`, `metrics.*.covered`) or `workflow.*.transforms`.

CI runs `pnpm typecheck` on the first shared shard, and the two shards are named `shared 1/2` and `shared 2/2`.

The coordinator enforcer inventory no longer accepts `scenario:` entries. Rules that named a scenario now cite an existing command refusal or are marked `unenforced`.

## Why

Simulated scenarios had a scripted agent choose its actions by matching skill text, so they checked prose, which AGENTS.md says is not an enforcer. They cost about 9,000 lines and a CI shard that every skill edit had to satisfy.

## Decisions

- `unenforced` is a new inventory marker for a mechanical rule with no CLI field, refusal, lint rule or open implementation issue. Three rules carry it; no new enforcer was added.
- Tests of the code `foreman eval` still runs (tracker shim refusals, host turn capture, login-shell paths, the three graders) moved to `test/eval-sandbox.test.ts`.
- Lint budgets moved with the five files that moved to `scripts/eval`, then dropped to their new counts.
