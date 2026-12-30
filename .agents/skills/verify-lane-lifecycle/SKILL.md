---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: d96affa7b378ccee1a26777a4c10a9626ded49c3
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
  crates/foreman-store/src/lanes.rs: "2fef7316b542be95b6b0532795fddb9605d19b8b"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foreman-store/src/sidecar.rs: "1a3c990d16db20a33bdeae8256aa67b462485276"
  crates/foremand/src/config/mod.rs: "ef3b9305357ad0eeb93a8ea39d415a78ef6f9203"
  crates/foremand/src/daemon/catchup.rs: "786113456d3be6ba992b896d357dbb2d8096fd09"
  crates/foremand/src/lifecycle/mod.rs: "f463f9472b28a2fa688f378d744b9c3d9aa42b00"
  crates/foremand/src/lifecycle/launch.rs: "cde44779481cb68994e202a4e4d8b740454fd0e4"
  crates/foremand/src/lifecycle/resume.rs: "2a1be505bb87a6c34beb0a0fd2c1a64aed947ad3"
  crates/foremand/src/lifecycle/supervisor.rs: "f45fdbf33370a6aa6c26f13b1910c76260f23841"
  crates/foremand/src/lifecycle/verify.rs: "0301710fde54eced5323755130afec0e9eadeef8"
  crates/foremand/src/github_gateway/pulls.rs: "d2c0bb87e6dc911cf856dc3ae38e9d6d63820d9d"
  crates/foremand/src/ingress/engine.rs: "10f33d41a079bd9147bbcba5c30e3ce800f6afbb"
  crates/foremand/src/ingress/engine/decided_arms.rs: "da23dab3ee8611903ecdabd0c1c0ef15d5a76a29"
  crates/foremand/src/ingress/engine/verification.rs: "96e21d2fa4419134900b4fc76ff692335b01f568"
  crates/foremand/src/ingress/visual_qa/settlement.rs: "73215e86cb7bf3cee8c9f7e785f62f65bff3351e"
  crates/foremand/src/ingress/engine/auto_arm.rs: "d0e0b2a6084c2a76ddbcd33d215224efc152fc9b"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "dc3f01ddaf0c33876e037aa0f198001254ad219d"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "19bdaca81d9655caf8a7d157dc706cd817fb3f36"
  crates/foremand/src/rpc/lane.rs: "a69db73d7cae51171ba8e18744fb56be9c0fe120"
  crates/foremand/src/core/auth.rs: "4693bc3f39ed593d3e3af3086b81397804113ebc"
  crates/foreman-brokerd/src/capability.rs: "b1acf7327196cb897cf66bb0f765333296cad976"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
