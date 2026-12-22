# fix(foremand): skip launch-rollback lanes when retire or resume selects by issue

## What changed

- `foreman retire <REPO> <ISSUE>` and `foreman resume <REPO> <ISSUE>` (and `stop` and `park-armed` by issue) pass over lanes retired by a launch that failed before the lane process existed. They act on the issue's latest other lane, and refuse as before when the issue has no other lane.
- The store records how a lane was retired in a new `lanes.retirement` column (migration 0009): `without_process` for a lane retired before its process was created, `closed` for any other retirement. Launch rollback sets `without_process` through a new store transition that only a `starting` lane accepts.
- Migration 0009 classifies lanes retired before it ran. A retired lane with no `capability_id` whose `exit_cause` starts `capability_mint_failed:` or `workspace_provision_failed:` becomes `without_process`; every other retired lane becomes `closed`.

## Why

After a lane ran and ended `exited`, a later launch that failed before its process existed left a newer `retired` lane. Selecting by issue picked that newer lane, so `retire` refused with `lane is already terminal (retired)` and left the charged `exited` lane in place, and `resume` was refused.

## Decisions

- The rule is a typed column set by the code that retires the lane, not a match on `exit_cause` text at selection time. Its enum names the retirement kind so restart recovery can mark a `starting` lane that never reached process creation the same way.
- The one-time backfill marks a lane `without_process` only on conclusive evidence: every launch and resume binds `capability_id` before it spawns and nothing clears it, so a retired lane without one never had a process. The cause prefix keeps the backfill to launch-rollback failures. A wrong `closed` keeps today's selection for that lane, while a wrong `without_process` would change which lane `resume` or `retire` acts on, so the backfill errs towards `closed`.
- `spawn_failed:` is written both before and after a lane process was created, and no stored fact tells the two apart. Lanes that a launch rolled back with `spawn_failed:` before this change therefore stay `closed` and keep the old by-issue selection. Lanes rolled back from now on carry the marker.
- `foreman retire --json` keeps reporting the issue's highest `attempt_num` in `attempts`, even when the retired lane is an earlier one.
- Admission still counts only `exited` lanes.
