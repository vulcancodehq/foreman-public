# feat(supervision): separate daemon park disposition and inline lane result schema

## What changed

- Each lane generation has a `park_disposition`: `auto_parked`, `manual_parked` or `null`. `observability.list_generations`, `observability.lane_detail` and `foreman telemetry export` report it. A result that the lane wrote, the exit code and the exit cause keep their own values. A generation parked on request whose lane left no valid result no longer reports `failed`; its outcome is `null`, as for an automatic park.
- Launch and resume prompts, and the Pair implement and land skills, state the accepted `$FOREMAN_RESULT` fields and values.

## Why

A parked lane usually ends with `exited(143)` and no outcome, which looked the same as a lane killed from outside. Lanes also had to guess the result values in repositories that do not carry the contract.

## Decisions

- The park transaction records the disposition, so it survives a restart and is never inferred from an exit code. Generations parked before this change stay `null`.
- There is no migration. The store keeps the disposition as a prefix of `lane_generations.exit_cause`, removes it on read, and drops the same prefix from any cause it is given.
- Lanes still report only the five contract outcomes. A reported `parked_armed` is invalid.
