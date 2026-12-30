# fix(foremand): make lint wait for the startup sync and fail when it did not succeed

## What changed

- `foreman lint <REPO>` waits for the repository's startup sync. It exits `2` if that sync failed or is paused because the GitHub quota is exhausted, until a later sync of the repository succeeds.
- The Tracker workflow relies on that wait instead of searching the daemon log for a message that no longer exists. It prints the log and exits `2` on a runtime failure or a failed catch-up sync.

## Why

The workflow linted an empty ledger while the startup sync was still running or after it had failed, so it reported a missing configuration instead of the tracker's findings or the sync failure.

## Decisions

- `launch`, `launch.queue`, `bootstrap` and `bootstrap.startup` still continue after a failed or paused startup sync. Only `lint` refuses.
- A sync that fails after the repository has synced since startup does not make `lint` refuse.
