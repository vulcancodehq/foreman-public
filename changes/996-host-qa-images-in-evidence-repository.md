# feat(pair)!: host Visual QA images in a private evidence repository

## What changed

Publish commit-pinned inline reference, screenshot and finding-crop images through a separate evidence App. Version 3 receipts bind the image repository, commit, Git blob hashes and sizes; the gate verifies them with a read-only evidence token. Older receipts retain their validation.

## Why

Private-network image URLs cannot render inline in GitHub reviews. A separate private repository makes images visible to authorized viewers while keeping product contents write permission away from the QA App.

## Decisions

The broker scopes evidence tokens to one repository and the QA caller. Publication refuses configuration, privacy, permission, immutable-path, push and verification failures, journals commits for reruns and bounds ref-race retries. Founder provisioning, libexec rollout and manual retention are documented.
