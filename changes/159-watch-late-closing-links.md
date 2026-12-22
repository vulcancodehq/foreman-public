# fix(watch): hold pr-opened until GitHub links closing issues

## What changed

Watch holds a newly seen unlinked PR for two further saved polls, then reports it with empty issues if GitHub has not linked them. A later empty-to-linked transition emits `pr-linked`.

## Why

GitHub can index closing issue references after a PR opens, leaving the coordinator with a premature missing-link alert.

## Decisions

Persist the remaining hold polls in `watch.json`; failed polls do not consume the hold. Keep all other PR alerts active during the hold.
