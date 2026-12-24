# fix(git): reclaim read-only shared replay workspaces without EACCES

## What changed

`WorkspaceReaper` moves read-only (`0o555`) workspace directories into trash and removes them in the background. When the kernel refuses the move with `EACCES`, the reaper adds owner write to the workspace root through a pinned, no-follow, same-device directory descriptor and retries the rename once. If the retry fails, it restores the original mode.

## Why

Moving a directory to a different parent requires write permission on the directory itself. Every finished shared replay checkout in `foreman-diagd` therefore stayed on disk until a daemon restart swept its parent directory.

## Decisions

The adjustment lives in the shared rename path, so every reaper caller gets it and shared replay checkouts stay read-only while leased. It touches only the workspace root, which keeps the exit path O(1); the background removal already handles read-only descendants. Workspaces that are already writable incur no extra system calls.
