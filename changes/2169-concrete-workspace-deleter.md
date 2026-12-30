# refactor(foremand): replace the workspace deleter trait with a test UID lookup

## What changed

`OsRestrictedWorkspaceDeleter` is now used directly by the daemon builder, lane lifecycle and workspace reclaim. The `RestrictedWorkspaceDeleter` trait and its re-exports are gone. Tests inject UID results through a lookup hook that exists only with the `test-support` feature.

## Why

The trait had one real implementation and existed so that one test could override user lookup.

## Decisions

A test lookup makes startup UID verification run against the hook. Commands issued through an injected runner still skip the operating system lookup, so tests can keep using fake user names. Production lookup and ownership checks are unchanged.
