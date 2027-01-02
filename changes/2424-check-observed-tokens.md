# feat(contract): accept observed tokens, sample provenance and schedule context in check records

## What changed

`foreman-check-result:v1` accepts bounded lowercase tokens in `observed` and an optional `sample` that records where the evidence came from. `foreman-check:v1` schedules accept an optional `summary` and `refs` that grant no authority. `foremand` refuses, and the ledger fold reports as an anomaly, a result whose tokens or `sample` do not fit its schedule. Nothing emits or renders the new fields yet.

## Why

Checks of string metrics recorded no observed values, no result recorded which sample settled it, and a schedule could not say why it exists.

## Decisions

- Both formats stay at version 1 and existing records stay valid. Earlier releases refuse the new fields, so upgrade every `foremand`, `foreman-coordinatord` and signing workstation before using them (contract §2).
- A token must belong to an asserted metric. `sample.run_id` is accepted only for a GitHub `check_run` target.
