# refactor(qa): delete the dead PR check pipeline

## What changed

- `foreman-qa` no longer has `run_pr_check`, its request and outcome types, or `CaptureWorkKind::PrCheck`. The live capture types moved to the `capture` module and keep their crate-root exports.
- `foreman-store` no longer has the `PrCheck*` types or the `claim_pr_check`, `update_pr_check_for_run` and `get_pr_check` methods.
- `foreman-qad` sends every capture as `diag.replay`.

## Why

Nothing called this pipeline. `foremand` schedules PR checks and `foreman-diagd` runs them.

## Decisions

- The `pr_checks` table, its migration and the startup recovery of its running rows stay, so existing databases behave as before.
