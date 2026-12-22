# fix(foremand): activate spawned lanes atomically and supervise failed rollbacks

## What changed

Launch and resume now commit the process identity, capability, route and thread, port lease, and running state together. If a failed start leaves a live child, Foreman watches it and reserves its ports and private temporary directory until exit.

## Why

A failed database write could leave a partially recorded lane. If the child survived rollback, another lane could reuse its ports while it was still running.

## Decisions

Recovery and exit handling reclaim workspaces from failed launches and return interrupted resumes with a PR to the parked, armed state. Foreman logs failed rollback transitions and uses the existing process fields for restart recovery.

Parking now records its timestamp atomically. An older process exiting late cannot undo a later resume's restored PR state. Foreman revokes a surviving child's capability immediately and refuses parking requests while the child remains live.

When configured to stop lanes, shutdown revokes the current process’s capability as soon as it stops, even if an older process refuses to exit. Shutdown retries any missing process identity before releasing ports and reports a failure if it cannot save the survivor. Startup stops before admitting launches if Foreman cannot determine whether a recorded process is still alive.

Cancelling a caller leaves admitted starts under daemon supervision. Shutdown waits for activation or rollback to finish. If a stop succeeds for the current process but fails for an older one, Foreman records the current exit, keeps watching the older process, and returns the stop error.
