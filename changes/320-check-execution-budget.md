# ci: give the required check a ten-minute budget

## What changed

The `check` job in `.github/workflows/ci.yml` now has a 10-minute limit instead of 5, the same as the `release` job. No step, test or check was removed.

## Why

The `Run pnpm test` step takes 3 to 4.6 minutes on the runner, so the 5-minute job limit cancelled required checks on PRs whose tests had all passed. PR #317 hit the limit on three attempts, and runs 37605930057, 37788230556, 37927742336 and 37930683642 passed only on a re-run. Test files run one after another on the runner. One `test/skill.test.ts` test takes about 110 seconds of the suite because it starts the CLI's help for every documented flag.

## Decisions

Speeding up the help-flag tests is left to a follow-up issue. `test/skill.test.ts` is being edited by the open #312 lane, and that lane cannot land until this change does.
