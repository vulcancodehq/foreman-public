# refactor(github): delete the unused commit publisher

## What changed

`foreman-github` no longer has the `commit` module, its `GitHubClient` wrappers or `GitHubError::HeadOidMismatch`. `foreman-reviewerd` drops the matching arm in `was_refused`.

## Why

Nothing called the publisher. Lanes publish commits through `pair push` and the relay, which are unchanged.

## Decisions

The tests for GHE GraphQL routing and for shared installation quota, mutation pacing and ETag isolation stay. They now call `graphql_mutation` directly, and the quota test moved to `rate_limit_governor.rs`.
