# feat(cli): report counts in compact refine apply JSON

## What changed

`foreman refine --apply --json` reports `kept`, `added`, and `dropped` choice counts for dry runs and live applies. Add `--diff` to include the full choice text and removal reasons.

## Why

Repeated choice text can dominate apply results and consume coordinator context.

## Decisions

Output format 1 accepts both choice forms. The CLI computes counts from the full daemon response.
