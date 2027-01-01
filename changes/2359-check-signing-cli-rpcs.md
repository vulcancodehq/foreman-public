# feat(check): add signed checks, the foreman check CLI and check RPCs

## What changed

`foreman check` creates the founder's Ed25519 key, validates check drafts offline, and signs schedules and cancellations. `--publish` posts them to the repository's `observations_issue` through `foremand`. `foreman check list` and `show` report one state per check, plus every check comment that was ignored.

`foremand` serves `check.list`, `check.show`, `check.publish` and `check.record_outcome` on the founder socket. It verifies each record against the new `check_founder_public_key` setting in `foremand.yml`. Each comment is posted at most once, and its delivery is reported as `delivered`, `failed`, `uncertain` or `skipped`.

## Why

Foreman publishes checks as its GitHub App, and comments can be edited, so neither the author nor the text proves that the founder approved a check. A signature over the whole record does.

## Decisions

- `check.publish` and `check.record_outcome` read the ledger before writing. They refuse a reused `check_id`, a check that is no longer pending, and a target-only retry whose anchor comment is not the accepted result.
- A delivery reports GitHub's status as `http_status`, because `status` names the outcome.
- Checks stay off until `check_founder_public_key` is set.
