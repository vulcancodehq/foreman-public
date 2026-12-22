# fix(e2e): repair compact routes parity check

## What changed

The routes parity test verifies compact host listings and checks full entries through `--route`.

## Why

The test expected `writes` on every listing row after #1848 moved that field to full entries, failing both Rust jobs on `main`.
