# feat(reviewerd): make low review findings non-blocking advisories

## What changed

A Pair review without `medium` or more severe findings approves the pull request. `low` findings stay in `findings[]`, and the posted review lists them under `Advisories (non-blocking)` instead of inline. They are never open, so closing the last blocking finding approves the pull request, and `pair discuss` refuses them. `pair respond` still accepts a note on one.

## Why

Reviews with only `low` findings withheld the approval, which cost extra pushes, review rounds and discussions over minor notes.

## Decisions

- `low` findings keep their place, IDs and order in the stored payload, so no schema or migration changes. Stored `comment` verdicts still approve nothing.
- The advisory section is limited to about 8,000 bytes.
