# refactor(store): prune dead Store methods, fix governance/index bugs, and export sql helpers

## What changed

Removed unused Store APIs and gated test fixtures. Removing `list_active_authority_grants` leaves `list_authority_grants` with the same fail-closed expiry check as `foremand` enforcement. Alert prefix lookups use the primary-key index, findings deduplicate through their unique index, and PR cache pruning uses set-based deletes in one transaction. Lane decoding validates stored boolean flags.

## Why

The store exposes the operations its consumers use and shares SQLite decoding and WAL checkpoint scheduling with sidecars.

## Decisions

Pruning removes both file and attention rows and returns the number of file rows removed. Checked authority writes advance the policy revision in the same transaction.
