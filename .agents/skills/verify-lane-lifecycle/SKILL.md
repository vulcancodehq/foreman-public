---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: 4626de92c1c25efe141a64a1d0175fe9e8a56e45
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
  crates/foreman-store/src/lanes.rs: "daeb0d712e83ecebea6f516730be90bbbd6f9824"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foreman-store/src/sidecar.rs: "942fb5e014040a6aa34faa66c64d28a6eddb4a8d"
  crates/foremand/src/config/mod.rs: "6ad263034d93108b778ead0a8d35e6b138ffb192"
  crates/foremand/src/daemon/catchup.rs: "f589282208c0630f744ea0fe5920b7286e9234d9"
  crates/foremand/src/lifecycle/mod.rs: "9bcc4df4403ea824379d279911390bbdf76f9b2e"
  crates/foremand/src/lifecycle/launch.rs: "ae510a5b5bb79a8d355ebca6158aef1d494b0427"
  crates/foremand/src/lifecycle/resume.rs: "bae262fec54b3eca3ed189a34efb1c36d041d39c"
  crates/foremand/src/lifecycle/supervisor.rs: "ec9bf7333403b1f07371a1f3892d715d6ff3f953"
  crates/foremand/src/lifecycle/verify.rs: "7aed4c5491a4596ec46702945ca1ebe6a31c7984"
  crates/foremand/src/github_gateway/pulls.rs: "c40b6526ef1c96109a2db3aa97b53e96aee404e9"
  crates/foremand/src/ingress/engine.rs: "4ea1d8f38966013c2712a23ebaf13383d8135fa4"
  crates/foremand/src/ingress/engine/decided_arms.rs: "da23dab3ee8611903ecdabd0c1c0ef15d5a76a29"
  crates/foremand/src/ingress/engine/verification.rs: "09b87a138b1c62afbc026f85407b8951c7696b12"
  crates/foremand/src/ingress/visual_qa/settlement.rs: "73215e86cb7bf3cee8c9f7e785f62f65bff3351e"
  crates/foremand/src/ingress/engine/auto_arm.rs: "467b5ef6c7dda30a7a25caadbc368a493088a5f5"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "1cd22ffaa2219e06a32f684a29e87591f0506ac6"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "1b574533f5e78d6978466bf084371e54655d3ace"
  crates/foremand/src/rpc/lane.rs: "7fe279aa8c54481c302738a0185003ef6b56884c"
  crates/foremand/src/core/auth.rs: "70e7299e92f801ebac7a03bb6851be4d2db25116"
  crates/foreman-brokerd/src/capability.rs: "b1acf7327196cb897cf66bb0f765333296cad976"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
