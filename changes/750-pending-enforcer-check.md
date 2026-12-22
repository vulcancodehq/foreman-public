# feat(ci): report pending enforcers backed by closed issues

## What changed

Add `node scripts/check-pending-enforcers.ts [owner/repo]` to report each coordinator enforcer row referencing a closed or missing issue, and malformed pending references. Open issues produce no row findings. The read-only check exits 0 when clear, 1 for findings and 2 for usage or runtime errors.

## Why

Pending enforcers must not remain hidden behind finished implementation issues. GitHub reads are injected for offline tests; this operator check stays outside CI and `pnpm check`.
