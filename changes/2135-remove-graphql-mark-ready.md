# fix(relay): remove markPullRequestReadyForReview from lane GraphQL allowlist

## What changed

`foreman-relayd` no longer allowlists the GraphQL `markPullRequestReadyForReview` mutation. Any lane request carrying it fails closed with `disallowed_operation` before fetching a lane token or forwarding to GitHub.

## Why

The relay already enforces per-issue PR ownership for `relay.gh pr ready`, but the GraphQL allowlist let any lane bypass that guard by naming another pull request's node ID directly. No lane caller uses this mutation through `relay.graphql`; lanes mark their own issue's PR ready through the ownership-checked `relay.gh pr ready` path and founder-side `foremand` calls the mutation directly.

## Decisions

Remove the unused mutation from the relay allowlist instead of adding GraphQL ownership lookups, so every target (cross-issue, issue 0, or unresolvable) is refused with no extra GitHub round trip.
