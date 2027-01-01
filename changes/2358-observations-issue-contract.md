# feat(contract): add observations issue config and check schemas

## What changed

`.github/foreman.yml` accepts an optional `observations_issue`, a positive integer other than `control_issue`. The open issue it names is exempt from backlog work when its body has the line `<!-- foreman: observations issue -->`. If the issue is missing, closed or unmarked, lint reports the warning `observations-issue-missing`. The offline `publish-backlog` snapshot accepts the key too.

The contract adds the `foreman-check:v1` and `foreman-check-result:v1` schemas with Rust validators. A schedule carries typed GitHub or telemetry probe inputs, readiness conditions and assertions. The contract also defines the filing authority of a founder-signed check.

## Why

Scheduled observation checks need a permanent ledger that is not the repository's pause switch. An optional key keeps existing Contract v2 repositories valid.

## Decisions

- Upgrade every Foreman host before committing `observations_issue`: older releases refuse unknown configuration keys.
- Check results accept only numbers and booleans as metrics, so they cannot carry prose.
