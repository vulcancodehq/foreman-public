# fix(webhook): accept causally linked synchronize after newer metadata event

## What changed

A late `pull_request.synchronize` can advance an open pull request when its `before` SHA matches the stored head. Foreman retains newer pull request metadata, discards stale merge-state evidence, and refreshes the new head.

## Why

GitHub can deliver a newer edit before the webhook that reports the head change. That delivery order could leave Foreman tracking the previous commit and block verification of the new head.

## Decisions

Track the latest head observation for each open pull request in memory. This rejects an older move after a force-push restores its starting SHA. Local conflict checks retain the stored pull request timestamp. Use `after` when the nested head SHA is missing and require the two SHAs to agree when both are supplied for a late move.
