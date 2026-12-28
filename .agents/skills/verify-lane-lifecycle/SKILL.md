---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: ab9fac35068bbd41ab319e8dfcdbf1a81a8a5ca8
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
covered_files:
  crates/foreman-store/src/lanes.rs: "753ff91a501e65302bd2a35bc020ac3a11fd50d9"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foreman-store/src/sidecar.rs: "942fb5e014040a6aa34faa66c64d28a6eddb4a8d"
  crates/foremand/src/config/mod.rs: "ef3b9305357ad0eeb93a8ea39d415a78ef6f9203"
  crates/foremand/src/daemon/catchup.rs: "f589282208c0630f744ea0fe5920b7286e9234d9"
  crates/foremand/src/lifecycle/mod.rs: "55e0da475a58b0ac1be3c6fc82e82c4f7eb6e053"
  crates/foremand/src/lifecycle/launch.rs: "313dff27c77ee612478b50b61fe8d50b6d902e36"
  crates/foremand/src/lifecycle/resume.rs: "c58d264c8036f7f68d3dcfa64d60a506fb205fbb"
  crates/foremand/src/lifecycle/supervisor.rs: "1c299433d62c18d874ad29c6b9a0db63188050d2"
  crates/foremand/src/lifecycle/verify.rs: "17df472ab2d64a8fd16bc4655b91e4487df2a53f"
  crates/foremand/src/github_gateway/pulls.rs: "ea0458078704b361a2b51e2a17ae71f782a32c9b"
  crates/foremand/src/ingress/engine.rs: "4ea1d8f38966013c2712a23ebaf13383d8135fa4"
  crates/foremand/src/ingress/engine/decided_arms.rs: "da23dab3ee8611903ecdabd0c1c0ef15d5a76a29"
  crates/foremand/src/ingress/engine/verification.rs: "09b87a138b1c62afbc026f85407b8951c7696b12"
  crates/foremand/src/ingress/visual_qa/settlement.rs: "73215e86cb7bf3cee8c9f7e785f62f65bff3351e"
  crates/foremand/src/ingress/engine/auto_arm.rs: "d51bc76274478e2ef6df92fcd55e7d64ffb55b15"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "1cd22ffaa2219e06a32f684a29e87591f0506ac6"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "1b574533f5e78d6978466bf084371e54655d3ace"
  crates/foremand/src/rpc/lane.rs: "2d58591cc53eb13a4243ab4699e0bd94fdcb3665"
  crates/foremand/src/core/auth.rs: "70e7299e92f801ebac7a03bb6851be4d2db25116"
  crates/foreman-brokerd/src/capability.rs: "b1acf7327196cb897cf66bb0f765333296cad976"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
