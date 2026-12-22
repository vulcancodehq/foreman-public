# feat(ci-profile): report a stale release skip as skipped instead of success

## What changed

Generated release workflows use template v2: `release-run` guards and publishes under the release environment and concurrency slot, and the watched `release` job reports successful stale skips as `SKIPPED`. Real publications report `SUCCESS`; failed or cancelled publication jobs produce a failing reporter.

Intact v1 release files plan as updates and change only on apply. Modified files are retained. Title and non-release workflows stay v1.

## Why

A stale no-op previously concluded `SUCCESS`, indistinguishable from publishing. The skipped watched check now uses the existing release classification to neither clear nor reopen an incident. Legacy workflows retain their earlier signal until reapplied.
