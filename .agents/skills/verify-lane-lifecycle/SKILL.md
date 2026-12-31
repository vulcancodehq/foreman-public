---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: f4581206e245750de273c8c301fbd39ea64ee2fd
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
  - name: LaneLifecycleMut1966
    config: verification/tla/LaneLifecycleMut1966.cfg
    expected_violation: OwedArmSurvivesRestart
  - name: LaneLifecycleMut2010
    config: verification/tla/LaneLifecycleMut2010.cfg
    expected_violation: SurvivingLaneAuthenticates
  - name: LaneLifecycleMutParkEntry
    config: verification/tla/LaneLifecycleMutParkEntry.cfg
    expected_violation: ParkEntersArmed
covered_files:
  crates/foreman-store/src/lanes.rs: "55ed76294fdb985856ee81605e45d0b6875adf3f"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foreman-store/src/sidecar.rs: "99c832a581e8c01e5f50d93a00e14f45b4fa76a4"
  crates/foremand/src/config/mod.rs: "ef3b9305357ad0eeb93a8ea39d415a78ef6f9203"
  crates/foremand/src/daemon/catchup.rs: "786113456d3be6ba992b896d357dbb2d8096fd09"
  crates/foremand/src/lifecycle/mod.rs: "f463f9472b28a2fa688f378d744b9c3d9aa42b00"
  crates/foremand/src/lifecycle/launch.rs: "62e7a855fe884863761e098af8f44a5760630f5e"
  crates/foremand/src/lifecycle/resume.rs: "a0c8f5502b6356f56b4cf7276dc748c4253ae525"
  crates/foremand/src/lifecycle/supervisor.rs: "aead0d4229501b8478baf18d2ede5403fb2bc912"
  crates/foremand/src/lifecycle/verify.rs: "0301710fde54eced5323755130afec0e9eadeef8"
  crates/foremand/src/github_gateway/pulls.rs: "7cf4276faf59b293b0801e1c2990e8062f2f7515"
  crates/foremand/src/ingress/engine.rs: "f07e48d2be5e0280ddbd4535af31b2bec52dcd20"
  crates/foremand/src/ingress/engine/decided_arms.rs: "da23dab3ee8611903ecdabd0c1c0ef15d5a76a29"
  crates/foremand/src/ingress/engine/verification.rs: "e12dbe745acffe4ce85f9ce7801b88595d4089dc"
  crates/foremand/src/ingress/visual_qa/settlement.rs: "73215e86cb7bf3cee8c9f7e785f62f65bff3351e"
  crates/foremand/src/ingress/engine/auto_arm.rs: "0557989e349007755cf444632a782e00aff15a38"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "6c327e8c72d61ae4b8870f6451fb6fa47d18185a"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "b51b217084623cd04ad220eb9310568fd73d636c"
  crates/foremand/src/rpc/lane.rs: "e807da76acac19adfc8b9c2ae7ebd8a2214c16c7"
  crates/foremand/src/core/auth.rs: "4693bc3f39ed593d3e3af3086b81397804113ebc"
  crates/foreman-brokerd/src/capability.rs: "0450855389d248c4cd64469a7593a34278010b31"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
