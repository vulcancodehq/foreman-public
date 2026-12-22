# fix(lanes): clean up clones with deleted worktrees

## What changed

Clone cleanup accepts missing worktree directories after checking their resolved location, lock state and unpublished commits. Verification can remove the clone and outputs and record cleanup as done.

## Why

Git can retain a worktree entry after its directory is deleted. Resolving that directory previously failed with realpath ENOENT and left cleanup pending indefinitely.
