# fix(macos-e2e): align loopback scenarios with positive PR provenance

## What changed

- Pass `--confirm-unlinked` to `foreman rearm --pr` in `loopback-lifecycle-and-arm` when the scenario reviews a held PR as the founder instead of through the lane capability.
- Have the `hand-back` loopback lane driver run one `request_changes` review round through `foreman-reviewerd` before handing back its open PR, so `loopback-races-conflicts-and-catchup` establishes positive local `origin_attempt_id` provenance without arming the PR.

## Why

PR #2097 requires positive local `foreman-reviewerd` `origin_attempt_id` provenance for PR binding, exit adoption, and unconfirmed `rearm --pr`, which broke the `macos-e2e` loopback scenarios on `main`.
