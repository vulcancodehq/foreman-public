# fix(doctor): report reviewer Pair copy content drift

## What changed

Doctor compares the protected reviewer Pair copy's file digests with the registered Claude distribution and blocks readiness on drift or unavailable evidence. Status reports confirmed drift with the same founder refresh commands. Setup and command documentation describe refreshing after upgrades and retaining the prior helper and copy for rollback.

## Why

A protected reviewer copy can silently run old code even when its Pair component version matches the installed release.

## Decisions

Use content and path-set comparison, cap differing-file output at ten with a remaining count, and leave unknown status probes to doctor. Preserve the helper's environment and Node path when repointing it. Advance destination and helper backup suffixes together through `-refresh`, `-refresh-2`, and later refreshes when replacing the active versioned copy. Stop on other destination or backup collisions.
