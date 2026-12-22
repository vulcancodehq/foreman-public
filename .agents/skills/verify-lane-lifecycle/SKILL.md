---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: bb2aa6464f4fb14c9362d9848a258e3616d011f2
model: verification/tla/LaneLifecycle.tla
config: verification/tla/LaneLifecycle.cfg
statechart: verification/tla/LaneLifecycle.statechart.md
mutations:
  - name: LaneLifecycleMut1810
    config: verification/tla/LaneLifecycleMut1810.cfg
    expected_violation: NoStrandedCleanPr
  - name: LaneLifecycleMut1832
    config: verification/tla/LaneLifecycleMut1832.cfg
    expected_violation: RevokedCapFailClosed
  - name: LaneLifecycleMut1833
    config: verification/tla/LaneLifecycleMut1833.cfg
    expected_violation: NoLeasedResourceFreedWhileAlive
  - name: LaneLifecycleMut1638
    config: verification/tla/LaneLifecycleMut1638.cfg
    expected_violation: NoUnchargedRetirementWithSpawnedProcess
  - name: LaneLifecycleMut1638Lease
    config: verification/tla/LaneLifecycleMut1638Lease.cfg
    expected_violation: NoLeasedResourceFreedWhileAlive
  - name: LaneLifecycleMutRevoke
    config: verification/tla/LaneLifecycleMutRevoke.cfg
    expected_violation: RevokedCapFailClosed
  - name: LaneLifecycleMut1955
    config: verification/tla/LaneLifecycleMut1955.cfg
    expected_violation: DisarmHoldsUntilArmedOnRequest
  - name: LaneLifecycleMut1953
    config: verification/tla/LaneLifecycleMut1953.cfg
    expected_violation: ParkedCapRevocationSurvivesRestart
covered_files:
  crates/foreman-store/src/lanes.rs: "50f9b1b20c25dc77ca83c9e28cec8de589eed747"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foremand/src/config/mod.rs: "43c1c47b32c7aec5ef4d80d5858869dd26b1a8c5"
  crates/foremand/src/lifecycle/mod.rs: "32ecb454bccc8375d9e5a0e7512a26123bfeffbd"
  crates/foremand/src/lifecycle/launch.rs: "13a3e30f756858b5115ee55bfcb37bcb47dd7107"
  crates/foremand/src/lifecycle/resume.rs: "78dd37a2cbd155a496d741b44502ae9972dd676c"
  crates/foremand/src/lifecycle/supervisor.rs: "2208c90ba82a7360c6733e2746497b9eb88a7a21"
  crates/foremand/src/lifecycle/verify.rs: "100058673216d3b061ed26e3cc7c4301806343f0"
  crates/foremand/src/github_gateway/pulls.rs: "23cc0fa42dc7a3192b578e330c7635d3d5d39759"
  crates/foremand/src/ingress/engine/verification.rs: "bf0e136f7bb0804fe38716dc77e182ad476c0a62"
  crates/foremand/src/ingress/engine/auto_arm.rs: "2d34bb6b1bcddb38a99e868a427f30d542560a2b"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "21b24ee6d0b290be3cf4cfc8c63665ae0bd918b7"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "afda1bec5e54269f57018ec06cf7a0382da4beda"
  crates/foremand/src/rpc/lane.rs: "7fe279aa8c54481c302738a0185003ef6b56884c"
  crates/foremand/src/core/auth.rs: "ae12d39a06aae0c47b0362ec41c589ce292b0e56"
  crates/foreman-brokerd/src/capability.rs: "b1acf7327196cb897cf66bb0f765333296cad976"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
