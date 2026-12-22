# feat(pair): honor a repository policy for repeating refactor and risky-change evidence

## What changed

A repository can set `pair.evidence_repeat` in `.github/foreman.yml` to `every-head` (the default, today's cadence) or `once-per-pr`. Under `once-per-pr`, a lane runs the refactor characterization on the base and its first implementation head, and the risky-change command at its first PR head. Later review-fix, CI-fix and rebase pushes repeat a command only when a review finding asks for it or the command's latest result failed. Pair validates the setting, `foreman refine` passes it to the drafter, and the implement skill records each skipped repeat as `not repeated: once-per-pr`. Under `once-per-pr`, Pair `merge-plan` and Foreman `rearm` count each command's latest `Evidence result:` on any head, so an earlier failure blocks arming until a later pass. Under `every-head` both keep the current-head rule exactly.

## Why

Repeating a slow characterization or scale check after a one-line review fix cost a pilot lane about 27 minutes. Repositories that accept once-per-PR evidence needed a declared policy that refinement, the implementer and the merge gates all read the same way.

## Decisions

While `PAIR_LAUNCHER_FILE` is set, Pair takes `evidence_repeat` only from the launcher, which Foreman builds from the default branch. A branch's `.pair.json`, a user file or a flag therefore cannot relax a lane's evidence. The contract stays at version 2, because Pair already refused the unknown key everywhere a lane could run.
