# feat(measure): plumb reviewer_app_id and share workload_digest

## What changed

`broker.ping` now exposes `reviewer_app_id` to privileged roles while lane roles keep the minimal
payload. `ControlPlaneTokenProvider`, `TrackerWriteClient`, `GitHubTrackerWriteClient`,
`GitHubGateway` and `MockTrackerClient` plumb the pinned reviewer App ID and fail closed when it is
absent or zero. Measure candidate verification reads all check runs for the head and accepts only
the latest exact-head `Pair review` run owned by that App. `workload_digest` is exported from
`foreman-contract` and re-exported by `foremand::measure`.

## Why

Performance candidates must be gated on an exact-head `Pair review` check run issued by the pinned
reviewer App; unverified, missing-SHA or shadowed check runs must not approve them. Sharing the
CRLF-normalized workload digest calculation lets `foreman-reviewerd` reuse the contract formula.

## Decisions

- `broker.ping` emits `reviewer_app_id` only to privileged roles and filters zero to `null`.
- `ControlPlaneTokenProvider::discover` keeps the provider available when `reviewer_app_id` is
  missing or zero, leaving fail-closed enforcement to `GitHubGateway` and measure verification.
- `MockTrackerClient::seed_pair_review` stamps the App identity only when configured, preserving
  callers that do not set one.
