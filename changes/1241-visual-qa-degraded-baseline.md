# fix(visual-qa): capture degraded merge-base baselines after wait expiry

## What changed

Replay waits are bounded by 30 seconds and the remaining session budget less the cleanup reserve. Merge-base replays can continue capturing after wait expiry and record degraded wait names. Foreman uses those captures for existing regional comparisons and records degraded baselines in QA rounds and run reasons. Head replays remain strict, and other failures keep their existing handling.

## Why

A redesigned screen can wait on markup absent from the merge-base. Capturing after that bounded wait lets unchanged shared regions remain pre-existing warnings while changed regions still produce new findings.

## Decisions

The run-only replay flag and optional manifest field ship together. Degraded captures serve only the merge-base comparison; a failed or refused reassessment retains the original head result and an unavailable baseline reason.
