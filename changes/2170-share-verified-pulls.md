# refactor(ipc): share the verified pull request cache between sidecars

## What changed

`foreman-qad` and `foreman-reviewerd` use one `VerifiedPulls` cache from `foreman-ipc`, behind the `async-server` feature. Named-head checks, the 512-entry bound and the observation fence are unchanged.

## Why

Two near-identical copies of a security check could drift apart.
