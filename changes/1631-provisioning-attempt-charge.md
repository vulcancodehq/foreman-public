# fix(foremand): stop charging launches that fail before the lane starts

## What changed

- A launch that fails before the lane process is created (capability mint, workspace provisioning, private tmpdir or launcher file preparation, or a runtime error raised before the process exists) now leaves its lane `retired` instead of `exited`. The record keeps the failure in `exit_cause`, so `foreman lanes --all` still shows it.
- Launch admission still counts only `exited` lanes, so these failures no longer spend one of the issue's three automatic attempts. A lane whose process was created still ends `exited` and counts, including when the runtime or `foremand` then fails to supervise or record it and kills it.
- The lane runtime reports a spawn failure raised after the process was created (reading its start time, registering its pipes, signal authority or supervision) as a distinct error, so `foremand` can tell it from one raised before.
- The store's retire transition can record an exit cause; without one it keeps the lane's existing cause.
- `foreman verify` now reclaims a workspace that a failed provisioning left behind, because the lane is `retired`. Before, it leaked on the `exited` row.

## Why

Two launches on 2026-12-15 failed during workspace provisioning and left three `exited` records per issue, so host setup problems alone refused the issues with `attempt limit reached (3/3)` (#1631).

## Decisions

- A created lane process always counts as an attempt (decision D1 on #1631), so only failures before the process exists are uncharged.
- The never-created lane is retired in the same transaction that records its cause, rather than adding a lane state or parsing exit causes. A retired lane cannot be resumed, which suits a lane whose workspace was already reclaimed.
- Records written before this change stay `exited` and still count.
