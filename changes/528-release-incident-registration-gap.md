# fix(health): hold release incidents through check registration

## What changed

Release recovery waits when a newer commit has checks but no release result yet, including when its checks have all finished. The latest release status remains `none`. Checkless commits, Pair review-only commits and commits with failed release prerequisites remain skipped.

## Why

An older stale-skipped publication success could clear a release incident while the newest commit was validating. Config-declared incidents now keep ordinary admission stopped through that registration window; detected incidents remain advisory.

## Decisions

Checks from any issuer and outside the policy count as registration evidence. The hold has no time bound, so unrelated checks can hold an incident open until the next commit. Only the gap before a workflow registers any checks remains uncovered. No config key, schema, lint rule, persisted format or JSON output changes; the contract remains at version 2.
