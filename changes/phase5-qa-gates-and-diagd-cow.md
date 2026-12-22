# refactor(qa,diagd): share verification gates and diagnostic daemon primitives

## What changed

Visual QA produces shared verification gate statuses, reads cached baselines through confined descriptors, and records PR check elapsed time. The evidence publisher moves PNG bytes through planning and upload and reuses the result of a commit-pinned read.

The diagnostic daemon uses the shared Unix RPC server and caches containment validation for operator-owned dependency seeds. Its process guard keeps the browser group leader available for descendant cleanup.

## Why

The shared gate model lets verification callers add gates while preserving Pair status v1. Cached seed validation shortens repeat CoW provisioning while mutable seeds receive fresh containment checks.

## Decisions

The three positional QA entry points remain available for the parallel QA daemon changes. The seed cache revalidates directory identity and permissions before reusing a successful containment check.

- Cached validation requires a root-owned seed with every write bit cleared on its directories and regular files. Baseline reads use no-follow opens for each cache subdirectory.
