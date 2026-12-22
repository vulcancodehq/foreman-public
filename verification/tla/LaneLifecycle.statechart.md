# Lane lifecycle

```mermaid
stateDiagram-v2
    [*] --> Starting
    Starting --> Running: mark spawn_attempted, spawn, commit PID and lease, attach watcher
    Starting --> Exited: possible or confirmed spawn, then settle after exit
    Starting --> Retired: prove no child for WithoutProcess, or retire Closed
    Running --> ParkedArmed: arm or confirm PR, save departing identity and port, clear lane PID, revoke capability
    Running --> Exited: confirm exit and release the generation's resources
    Running --> Merged: observe merge and finish teardown
    Running --> Retired: retire after teardown
    ParkedArmed --> Resuming: admit resume while a departing generation can still hold its lease
    ParkedArmed --> Exited: stop or settle failed manual departure
    ParkedArmed --> Merged: observe merge and finish teardown
    ParkedArmed --> Retired: retire after teardown
    Resuming --> Running: mark spawn_attempted, spawn and activate a new generation
    Resuming --> ParkedArmed: roll back a parked resume, settle a linked interruption, or auto-arm
    Resuming --> Exited: roll back an exited resume or settle an unlinked interruption
    Resuming --> Merged: observe merge and finish teardown
    Resuming --> Retired: retire after teardown
    Exited --> Resuming: admit manual resume
    Exited --> Exited: bind an observed open PR
    Exited --> Merged: verify a bound merge or a linked merge on a closed issue
    Exited --> Retired: retire or verify a closed issue with no open linked PR
    Merged --> [*]
    Retired --> [*]
```

The model bounds the attempt to two generations and one linked PR at a single head. Pair review can succeed before or after approval, including while changes are requested. Clearing those requests with Pair review already passing schedules another arm. An arm can enable auto-merge or merge the already-`CLEAN` head directly before the merge webhook arrives.

GitHub can switch auto-merge off while the daemon is up or down. A disarm by a person or a founder command stands until someone arms the PR on request. A disarm by the PR's running lane also stands, unless the exit that follows is stored as a hand-back. A failed exit or a stop is not a hand-back. The model takes the stored run boundaries as complete and has a single head, so event pruning, exits in the same second and the approval of a newer head are left to the Rust tests. An arm on request appears only after a disarm.

The model tracks issue closure independently of the PR. A linked PR can be recorded when an attempt exits or when an open PR links to an exited attempt. Verification can record a linked merge for an unbound attempt on a closed issue. The Rust integration tests cover PR selection, freshness and the latest-attempt guards.

Recovery runs before RPCs are served. A port claim is an in-memory lease or the persisted binding used to reserve a port on restart. TMPDIR ownership models runs with a private TMPDIR. The store permits `Merged → Retired`, while the runtime's `retire_lane` treats `Merged` as terminal.

Auto-arm progress starts when a Pair review success arrives after approval or an approval clears changes requested with Pair review already passing, while the lane is eligible. The window ends if the daemon stops, the lane becomes ineligible, the PR ceases to be clean, or a disarm stands. The delivery assumes the other arming gates pass, the plan's head and generation are current at arming, and GitHub accepts the write. Dispatch, start settlement, and recovery are weakly fair. [Arming gates](../../crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs)

For design PRs, the arming gates require delegated design approval on the linked product issue. Where Visual QA is required, publishing a delegated acceptance-only pass after Pair approval supplies another arming trigger. The model abstracts these eligibility checks in its assumption that the other arming gates pass. [Post-approval arming](../../crates/foremand/src/ingress/engine/auto_arm.rs)

## Known limits

- A recovered departure settles like an auto-parked process. Recovery restores its identity and port claim. Result-file handling requires the original generation's TMPDIR. [Recovery](../../crates/foremand/src/lifecycle/verify.rs)
- Graceful suspend assumes `persist_interrupted_survivors` succeeds. The model separately covers a crash after the marker and before spawn. The interval between spawn and durable PID publication belongs to the in-flight launch model. [Shutdown](../../crates/foremand/src/lifecycle/supervisor.rs)

| TLC property                                                               | Rust boundary                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `TypeOK`, `ValidStateTransition`                                           | [`lanes.rs`](../../crates/foreman-store/src/lanes.rs) defines persisted fields and the transition allowlist.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `NoConcurrentProcessesPerLane`                                             | [`mod.rs`](../../crates/foremand/src/lifecycle/mod.rs) keeps one non-departing generation. [`resume.rs`](../../crates/foremand/src/lifecycle/resume.rs) refuses replacement when the persisted PID survives a stop.                                                                                                                                                                                                                                                                                                                                                                                  |
| `NoLeasedResourceFreedWhileAlive`, `AliveProcessAlwaysTrackedWhenDaemonUp` | [`launch.rs`](../../crates/foremand/src/lifecycle/launch.rs) supervises an interrupted child after a failed kill. [`supervisor.rs`](../../crates/foremand/src/lifecycle/supervisor.rs) retains resources through exit and persists interrupted survivors on shutdown. [`lanes.rs`](../../crates/foreman-store/src/lanes.rs) records departing identities and ports during park. [`verify.rs`](../../crates/foremand/src/lifecycle/verify.rs) recovers departures before lane rows, and [`scheduler.rs`](../../crates/foreman-store/src/scheduler.rs) preserves their matching leases during pruning. |
| `NoUnchargedRetirementWithSpawnedProcess`                                  | [`supervisor.rs`](../../crates/foremand/src/lifecycle/supervisor.rs) uses the durable marker during stop and recovery. [`launch.rs`](../../crates/foremand/src/lifecycle/launch.rs) can also use a proven `NotSpawned` result.                                                                                                                                                                                                                                                                                                                                                                       |
| `RevokedCapFailClosed`                                                     | The [lane RPC](../../crates/foremand/src/rpc/lane.rs) checks [local revocations](../../crates/foremand/src/core/auth.rs) that persist across restart. [Resume](../../crates/foremand/src/lifecycle/resume.rs) revokes the previous capability as the lane enters `Resuming`. A revoked, unexpired token can retry the same parked PR when remembered or authenticated by the signing secret.                                                                                                                                                                                                         |
| `NoStrandedCleanPr`                                                        | [Verification](../../crates/foremand/src/ingress/engine/verification.rs) triggers [auto-arm](../../crates/foremand/src/ingress/engine/auto_arm.rs), including the [already-clean merge fallback](../../crates/foremand/src/tracker_ops/rearm_disarm.rs).                                                                                                                                                                                                                                                                                                                                             |
| `DisarmHoldsUntilArmedOnRequest`                                           | The [arming gates](../../crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs) apply [one check](../../crates/foremand/src/tracker_ops/rearm_disarm.rs) to post-approval arming and the sweep, before either enables auto-merge or merges a clean PR. The check reads the PR's [arming history](../../crates/foremand/src/github_gateway/pulls.rs) from GitHub and the stored lane exits.                                                                                                                                                                                                           |
