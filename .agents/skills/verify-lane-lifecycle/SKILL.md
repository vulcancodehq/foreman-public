---
name: verify-lane-lifecycle
description: Check and update Foreman's TLA+ model of lane supervision, PR auto-arm, and lane capability revocation when the covered Rust code changes.
sync_commit: 3240983aa74a771c9e5bb409ca84743a85dcf0a2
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
  crates/foreman-store/src/lanes.rs: "d8e6e64cde540c3b69881d2f03425c7669da7da5"
  crates/foreman-store/src/scheduler.rs: "988f1cefcaf5a3a13679c37065fc551a107fd144"
  crates/foreman-store/src/sidecar.rs: "acd4e905aee04af34b55d2e1e936bb6d071cf1b5"
  crates/foremand/src/config/mod.rs: "adc6a26efcb0e7c1d1ef04721ea17f31f86ecb53"
  crates/foremand/src/daemon/catchup.rs: "f589282208c0630f744ea0fe5920b7286e9234d9"
  crates/foremand/src/lifecycle/mod.rs: "2c23af3bc276f3643b8240ecef3b466715d9540c"
  crates/foremand/src/lifecycle/launch.rs: "ee2295d6d0923fca90fdc8dacf241641fcb35b9e"
  crates/foremand/src/lifecycle/resume.rs: "c5a994c6e5fc85c7c4682f6d6ba522652c191c27"
  crates/foremand/src/lifecycle/supervisor.rs: "80cab68d28d621f355f32e9389e4b879969bc06c"
  crates/foremand/src/lifecycle/verify.rs: "53a5bec88e853ed10e70f017006799eefbf3dc0b"
  crates/foremand/src/github_gateway/pulls.rs: "75ff34cfdb4b06c41baff90800e8554d74f25ec9"
  crates/foremand/src/ingress/engine.rs: "52a34c19baaed2bf51c87d7389acc836f34f1e08"
  crates/foremand/src/ingress/engine/decided_arms.rs: "da23dab3ee8611903ecdabd0c1c0ef15d5a76a29"
  crates/foremand/src/ingress/engine/verification.rs: "75f506c9373ed7abf66f3ce083891bdad198dddc"
  crates/foremand/src/ingress/visual_qa/settlement.rs: "73215e86cb7bf3cee8c9f7e785f62f65bff3351e"
  crates/foremand/src/ingress/engine/auto_arm.rs: "b7d4abff7281efdce6d79fe5977ab901bde1d1d3"
  crates/foremand/src/tracker_ops/rearm_disarm.rs: "56e0d2bb4e11d3f3ce3f5282bfcedc9678cf4195"
  crates/foremand/src/tracker_ops/rearm_disarm/rearm.rs: "afda1bec5e54269f57018ec06cf7a0382da4beda"
  crates/foremand/src/rpc/lane.rs: "7fe279aa8c54481c302738a0185003ef6b56884c"
  crates/foremand/src/core/auth.rs: "70e7299e92f801ebac7a03bb6851be4d2db25116"
  crates/foreman-brokerd/src/capability.rs: "b1acf7327196cb897cf66bb0f765333296cad976"
---

Run `pnpm verify:formal --model verify-lane-lifecycle` from the repository root with Java on PATH. Pass `--no-download` to use the SHA-256-verified TLC v1.7.4 JAR offline. The baseline must pass and each mutation must fail on the property named here. TLC 2.19 omits the name from its temporal violation, so the runner verifies that the mutation config lists exactly that property.

Use the action labels and successive values in a TLC counterexample to locate the corresponding Rust transition. For a liveness failure, inspect where the trace loops or stutters and whether verification scheduled an arm. The liveness window starts with a qualifying verification observation for an eligible lane. It assumes the other arming gates pass and ends if the daemon stops, the lane becomes ineligible, or the PR ceases to be clean. [Statechart and scope](../../../verification/tla/LaneLifecycle.statechart.md)

Run `git diff <recorded-blob> <path>` for each changed covered file using the blob ID in `covered_files`. Check each changed guard and side effect against the model and update the model, statechart, and affected mutation proofs together. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-lane-lifecycle`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`.

`PersistDepartingProcesses` restores watches and port claims for surviving departures during recovery. The mutation disables that restoration and checks that TLC finds a live process whose port claim was lost. Graceful suspend assumes the interrupted PID write succeeds. The model treats a crash before spawn separately. [Known limits](../../../verification/tla/LaneLifecycle.statechart.md#known-limits)
