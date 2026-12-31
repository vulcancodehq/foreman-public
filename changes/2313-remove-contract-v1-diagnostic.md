# refactor(contract): remove the contract 1 migration diagnostic

## What changed

`contract: 1` now fails with the generic unsupported-contract error instead of a dedicated migration message. The contract no longer carries version 1 migration guidance, and the macOS end-to-end fixtures no longer emit the deprecated `min_credits_usd` key.

## Why

Contract version 1 is unsupported, so its migration branch and prose only added maintenance.

## Decisions

Keep the negative `contract: 1` fixture, and keep accepting the deprecated contract 2 keys so existing files stay valid and Visual QA policy digests do not change.
