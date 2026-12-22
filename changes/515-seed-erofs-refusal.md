# fix(supervision): accept EROFS in the pnpm seed permission check

## What changed

Accept read-only filesystem errors from seed write probes. Permission refusals identify the failing path and policy reason or filesystem error code without exposing file contents. ACL refusals locate the offending path while passing checks retain batched inspection.

## Why

The macOS sealed system volume returns EROFS for its root write probe, causing correctly prepared diagnostic seeds to be refused. Path-specific reasons make remaining permission failures actionable.
