# fix(planner): accept verification Tasks for goal production resolutions

## What changed

Goal closure reviews accept production links to verification Tasks carrying the Foreman verification marker, alongside the existing human-verification issues. Tasks closed as not planned and implementation issues without either form remain refused.

## Why

Goal reviews could not use the tracked production confirmations that Epic reviews already accepted, forcing coordinators to record observations without that link.

## Decisions

Reuse the existing marker parser and already-read issue bodies. Marker-based resolution does not require complete labels; the human-verification path retains that requirement.
