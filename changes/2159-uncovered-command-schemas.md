# fix(contract): match nine more command schemas to v2 output

## What changed

The output format 2 schemas for `alert`, `decide`, `hold`, `design`, `issue-write`, `pr-close`, `pr-ready`, `measure-claim` and `measure-import` now accept the JSON that Foreman v2 emits. They reject retired v1 fields such as `argv`, `reland` and the `founder in session` authority string. CLI end-to-end tests validate real output from all nine commands.

## Why

The schemas still described v1 shapes, so consumers validating real command output would reject valid results.

## Decisions

The four tracker commands that report authority share one `v2-tracker-authority` definition. CLI output is unchanged.
