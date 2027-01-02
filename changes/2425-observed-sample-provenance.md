# feat(coordinatord): record observed tokens and sample provenance of scheduled checks

## What changed

`foreman-coordinatord` records asserted string tokens in `observed` and a `sample` that tells where the evidence came from, including the `run_id` of a GitHub check run. `inspect` shows the `sample`. `foremand` renders `summary`, `refs` and `sample` in check comments and filed Bugs, `foreman check show` prints them, and `/foreman-schedule` drafts `summary` and `refs`.

## Why

Checks of string metrics recorded no value, and no record said which run, data day or deployment settled a check or why the check existed.

## Decisions

- Upgrade every `foremand` and `foreman-coordinatord` that reads a repository to a release with #2437 before a coordinator with this change runs, because earlier releases refuse the new fields.
- A malformed optional `sample` field or a string that is not a token is left out, and the check still settles.
- The summary on a target issue shows only `sampled_at`, `data_day`, `run_id` and `deployed_sha`, and no `summary` or `refs`.
