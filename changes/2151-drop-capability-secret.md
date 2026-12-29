# refactor(foremand): drop the unused lane capability secret

## What changed

`foremand` no longer accepts a capability signing secret, which only tests supplied. After a restart, an active lane still authenticates by the token digest stored in its row. Repeating `pair land --park-armed` succeeds only while the `foremand` process that parked the lane keeps running. After a restart it is refused with `forbidden`.

## Why

The documentation promised park retries without that limit, but production never configured the secret that would have allowed them after a restart.

## Decisions

- Park retries after a restart are not supported, by founder decision.
- The `LaneLifecycle` model drops the signing-key path. A local revocation that is not persisted now leaves the stored digest in place, so the `#1832` mutation still fails on `RevokedCapFailClosed`.
