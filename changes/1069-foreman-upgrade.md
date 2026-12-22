# feat(cli): upgrade Foreman, Pair and the trusted helpers in one guided command

## What changed

Adds `foreman upgrade [--release <X.Y.Z>] [--dry-run] [--force] [--json]`. It refuses while any ledgers show running lanes or live runners, stops and restarts the running watch services, installs the global CLI, and re-executes the new CLI to upgrade packaged skills, host Pair plugins, the reviewer Pair copy and helper, the QA helpers and `diagnostic.json` `qa_replay.pair`. Root steps run through `sudo` after printing their block; `--dry-run` reports versions, targets and blocks without writing.

`install-distribution` now reports a lane listing refusal as `{stage, code, signal}` on the host report and human reason. `foreman upgrade` retries that refusal once and reports the stage with its remedy.

The reviewer copy block builder is extracted from doctor into `trustedCopyBlock`, which doctor and upgrade share; doctor's fix text is unchanged.

## Why

The 0.188.1 upgrade needed several manual commands and a hand-written script aborted halfway, leaving both watch services stopped and the reviewer and QA copies stale. One command that refuses on active work, asks for sudo only for root steps and always restarts the watch services makes the upgrade repeatable and leaves a clear summary of failures and remedies.

## Decisions

- Phase one keeps the old CLI alive to stop the watch services and restart them in a `finally`, so a failure never leaves one stopped.
- Phase two runs on the newly installed CLI through an internal environment variable and results file, because the old process has already loaded the old modules.
- `--dry-run` reads the registered distributions and helper targets but does not call install-distribution's preview.
