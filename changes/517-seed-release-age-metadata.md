# fix(supervision): seed pnpm release-age metadata for offline diagnostic setup

## What changed

Diagnostic seeds include the pnpm registry metadata cache alongside the package store. Offline setup uses independent, hash-verified private copies of both and retains the repository's release-age policy.

## Why

Frozen offline installs need publish-time metadata to enforce minimumReleaseAge. Store-only seeds left setup blocked with ERR_PNPM_NO_OFFLINE_META.

## Decisions

Seed format 2 adds a cache inventory and selects new keys. Existing seeds remain unused and need explicit preparation once. Online pnpm fetch populates the metadata; setup never refills or disables the policy.
