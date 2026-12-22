# refactor(visual): run Visual QA pipelines through one pinning step, transport and runner

## What changed

The three Visual QA runners (`run-visual-qa`, `run-visual-default`, `visual-recapture`) share one pinning step, one founder-side and one lane-side helper transport, and one runner harness for signals, slot leases and cleanup. `run-visual-qa` returns typed outcomes over a `Screen` union. The contract schema defines the `visual_qa` and `visual_default` ledger rows, and one function claims them. Watch schedules held rows by a hold kind derived from the reason. Published checks, statuses, JSON output and error strings are unchanged, and ledgers written by earlier releases still load.

## Why

The runners repeated the same pinning, transport, signal and claim code with small differences, and the ledger validators restated the row shapes by hand. One path each makes the Visual QA pipeline easier to change.

## Decisions

- The hold kind is derived from the reason text and never persisted, so rows already on disk keep their meaning.
- The ledger row definitions live in `command-results.schema.json` behind `validateLedgerRow`; cross-row rules (unique heads, commits and run ids) stay in code.
- Every gate answer is validated before the run keeps it, so a malformed dry-run answer fails the run with `Malformed QA gate answer` without leaking into the recorded result, as the publishing call already did.
