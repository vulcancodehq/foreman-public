# fix(supervision): queue capability revocation atomically when parking a lane

## What changed

- `foremand` records a lane as parked and queues the revocation of its capability in one SQLite transaction. If `foremand` stops or crashes straight after that, it finishes the revocation when it next starts.
- Committing a parked lane wakes the revocation worker, even if the task that parked the lane is cancelled while the commit is running. The worker keeps trying until `foreman-brokerd` confirms or the capability expires.
- If a running lane holds no port lease, for example because the port pool changed, `foremand` stops its process before recording the lane as parked. If that stop fails, the lane is not parked.
- At startup, `foremand` sends queued revocations before it recovers lanes. A recovery error that stops startup no longer delays them.

## Why

Parking committed the lane's new state first and revoked its capability afterwards. If `foremand` stopped in between, the lane stayed parked with a working relay capability, and nothing recorded which capability to revoke.

## Decisions

- The queue is the existing `pending_revocations` table, so there is no migration. Every transition to `parked_armed` queues the lane's capability, including one that restores a parked lane after a failed resume. Revoking a capability twice is harmless.
- `foremand` does not revoke before it records the lane as parked. Lanes could then not park while `foreman-brokerd` is down.
- Before it reads the queue, the worker waits for the writes already sent to SQLite. It therefore also sees a parking commit whose caller was cancelled.
- For a lane with a port lease, stopping the process needed no change. The parking transaction already records the process with its port, and `foremand` stops it after a restart. A process without a port lease cannot be recorded that way, so it is stopped first.
- A lane whose process `foremand` stopped this way stays parked. The exit does not count as a failed one.
- Parking runs in its own task, which `foremand` waits for when it shuts down. If the caller is cancelled halfway, the lane still ends up fully parked.
- The `verify-lane-lifecycle` model has a new invariant and a mutation that reproduces the failure.
