# fix(foremand): retire restart-interrupted lanes uncharged when no process was spawned

## What changed

- When `foremand` restarts and finds a lane still `starting`, it now retires the lane without spending an attempt if it had not yet asked the runtime to create the lane process. The lane records `daemon_restart_before_spawn` in `exit_cause` and is marked `without_process`, like a launch that failed before its process existed.
- A `starting` lane that may have created a process still ends `exited` and counts, with `daemon_restart_before_running` in `exit_cause`. A `resuming` lane interrupted by a restart without a pull request now records the same cause.
- `foremand` records, in a new `lanes.spawn_attempted` column (migration 0010), that a lane's process may exist immediately before it calls the runtime, and it records the process identity as soon as the runtime returns it. A failed marker write aborts the launch or resume before spawning.
- On restart, a `starting` or `resuming` lane with a recorded process is no longer promoted to `running`: `foremand` kills that process, after checking its start time against the recorded one, and then settles the lane. If the kill fails, the lane keeps its state, process identity and port block, its capability is revoked, and `foremand` watches the process until it exits or `foreman stop` kills it.
- `resume` kills a process the lane still records before it starts another one, and refuses with a conflict while that process survives. The store also refuses the pre-spawn marker for a lane that still records a process, and a launch or resume that fails keeps the lane's state and recorded process when that process cannot be killed.

## Why

Restart recovery charged every lane left `starting`, so a daemon crash during workspace provisioning spent one of the issue's three automatic attempts although no lane process ever existed. It could not tell that case from a process that was created but not yet recorded, because neither the spawn nor the pid was stored before `running`.

## Decisions

- The marker is conservative: migration 0010 sets it on every existing lane, so a lane left `starting` by an older daemon is charged as before. Only a lane reserved by this version and never handed to the runtime is retired uncharged.
- A recorded but unattached process is killed rather than reattached as a running lane: its route update and `LaneStarted` event were never written. Only when the kill fails is it watched, so that its exit settles the lane and its port block stays reserved.
- `spawn_attempted` stays a column beside `pid` rather than a Rust-side enum over both: recovery and the store guard check `pid` as well, so a lane with a recorded process is never retired uncharged, whatever the flag says.
- A crash after the runtime created the process but before `foremand` stored its pid leaves a process with no recorded identity. Recovery still charges that lane, revokes its capability and reclaims its workspace, but it cannot kill the process.
