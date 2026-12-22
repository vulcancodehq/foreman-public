# fix(diagd): allow macOS 15 seed rename in seed cache test

## What changed

Give the seed fixture owner write permission for the rename, then restore
its read-only mode.

## Why

macOS 15 APFS can return `EACCES` when renaming a directory without owner
write permission.
