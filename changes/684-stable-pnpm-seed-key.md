# fix(diagnostic): keep pnpm seed keys stable across releases

## What changed

Root and workspace manifest hashes include only the documented dependency fields, so release versions, other metadata, whitespace and top-level field order can reuse a prepared pnpm seed. Dependency material and toolchain changes still select a new key. Raw committed files remain the inputs to validation and preparation.

## Why

Release automation changed the seed key on every version bump, making the founder repeatedly prepare otherwise identical package material.

## Decisions

Seed identity format 3 distinguishes normalized manifest hashes. Existing seeds remain on disk and need preparation once under the new format; the inventory manifest remains version 2.
