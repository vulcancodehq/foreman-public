# refactor(lanes): model lane state as one union and share one session path

## What changed

Lane code reads a ledger row as one state: reserved, running, stopped or ended. The stored row is unchanged. Launch, resume and notify start a harness through one session step with three spawn-failure endings, and watch, start checks and resume evidence classify exits with one function and one order. The ledger, notices, route exhaustion marks and launcher files share one lock and atomic write. `verify`'s merged-PR pass now treats a lane with an unresolved attempt reservation as possibly live and leaves it unchanged with `#N unresolved attempt reservation <id>`.

## Why

Each command repeated its own status checks, start sequence, exit classifier and file locking, and verify's merged-PR pass could release a lane whose reserved start might still be running.

## Decisions

- Resume's tail evidence now follows the shared order, so a model-host message in the tails is no longer also read as a transport failure.
- A launch refused under the ledger lock no longer moves the earlier attempt's files aside; files move only when the harness is about to start.
