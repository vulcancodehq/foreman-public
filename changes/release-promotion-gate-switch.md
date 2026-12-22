# feat(release): add RELEASE_PROMOTION_GATE variable to bypass sandbox gate

## What changed

Set the `RELEASE_PROMOTION_GATE` repository variable to `false` to publish new drafts as `latest` and skip sandbox verification. Other values keep candidate prereleases and sandbox verification enabled.

## Why

Operators can continue publishing during a sandbox outage.

## Decisions

The native publish step checks for the exact lowercase value `false` and passes its decision to CI so dispatch and publication use the same setting.
