# feat(lanes): report repository toolchain mismatches

## What changed

Doctor checks default-branch Node and pnpm pins against the lane login shell's tools. Launch reports the same comparison in JSON, human output and the lane prompt, without refusing mismatched tools.

## Why

Make toolchain differences visible before a lane starts. No pins means no probe and no prompt change. Probes run outside the checkout with provisioning disabled and before the ledger lock.
