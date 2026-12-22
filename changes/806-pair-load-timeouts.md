# docs(pair): record concurrent-load timeout evidence

## What changed

Recorded the coordinator's bounded diagnostic evidence for the four merge-plan and rebase cases reported in #806. No test, helper or production change is needed under the issue's D2 decision.

| Commit           | Test runner bound | Concurrent load                                              | Completed runs | Reproductions | Diagnostic run                         |
| ---------------- | ----------------- | ------------------------------------------------------------ | -------------- | ------------- | -------------------------------------- |
| `218616e` (head) | 120000 ms         | Foreman shared suite                                         | 10/10 passed   | 0/10          | `0e952931-e394-4e08-92c7-7ee2c5f796d6` |
| `df604d1` (base) | 10000 ms          | Foreman shared suite                                         | 10/10 passed   | 0/10          | `09ed8496-81e6-4cc1-9c02-e61ade3906b7` |
| `df604d1` (base) | 10000 ms          | Foreman shared suite plus busy loops at twice the core count | 10/10 passed   | 0/10          | `104c3709-caf8-4c96-9e60-e42602b9e0c1` |

All three diagnostics returned `not-observed`. Each used a 10-run, 60-minute bound. From `packages/pair`, the targeted command was `node --test --import ./test/hermetic.mjs --test-concurrency=3 test/pair-merge-plan.test.mjs test/pair-rebase.test.mjs`, through `scripts/test-runner.ts` at head, with `CI=true` and `pnpm test:foreman:shared` as concurrent load. The coordinator used these files because the planned full `pnpm test:pair` command encountered 20 unrelated macOS sandbox and private-home failures in the credential-free account; the four named cases passed in that run.

## Why

The original failures returned `status: null` or empty stderr under other lanes' concurrent load. At the historical base, `reviewRun` bounded its synthetic `spawnSync` child at 10000 ms; killing that child can produce those symptoms. #823 (`e518ef4`) already replaced this test-side bound with `HANG_TIMEOUT_MS` (120000 ms). This mechanism fits the symptoms, but the diagnostics did not reproduce the original failure, including at base, so they do not establish its cause conclusively.

## Decisions

Follow #806 D2's evidence-only branch: preserve the four cases' assertions, production timeouts and required checks. The coordinator ran the diagnostics under the founder's configured diagnostic account after D1 resolved the lane's missing configuration. No further reproduction runs are required. The original shared-machine load could not be recreated on demand; zero reproductions within these bounds does not prove absence of the intermittent defect.
