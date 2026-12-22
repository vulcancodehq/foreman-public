---
name: verify-store-shutdown
description: Check and update Foreman's TLA+ model of SQLite writer admission, shutdown cancellation, and panic unwinding when the covered Rust code changes.
sync_commit: 6efe1a3eb7b145a44c072a1202088220d7e80b99
model: verification/tla/StoreShutdown.tla
config: verification/tla/StoreShutdown.cfg
statechart: verification/tla/StoreShutdown.statechart.md
mutations:
  - name: StoreShutdownMut1639
    config: verification/tla/StoreShutdownMut1639.cfg
    expected_violation: ShutdownCompletesWithoutDeadlock
  - name: StoreShutdownMut1639Drop
    config: verification/tla/StoreShutdownMut1639Drop.cfg
    expected_violation: NoQueuedWriteDroppedOnGracefulShutdown
  - name: StoreShutdownMutPanic
    config: verification/tla/StoreShutdownMutPanic.cfg
    expected_violation: NoWriteExecutedAfterWriterPanic
  - name: StoreShutdownMutPanicStrand
    config: verification/tla/StoreShutdownMutPanicStrand.cfg
    expected_violation: NoCommandStrandedAtWriterExit
covered_files:
  crates/foreman-store/src/store.rs: "f2c3350d4ad92457be8ba2cdd2669a9f547d5098"
---

Run `pnpm verify:formal --model verify-store-shutdown --no-download` with Java and the cached TLC v1.7.4 JAR. The baseline must pass. Each mutation must fail on its named check. Keep `ShutdownCompletesWithoutDeadlock` as the sole property in the `reserve_many` mutation config so TLC 2.19's temporal error identifies that check.

Run `git diff <recorded-blob> <path>` for the covered Rust file using the blob ID in `covered_files`. Check each changed guard, ownership transfer, and `.await` boundary against the model and statechart. In a counterexample, follow queue order, capacity held by unpolled clients, and what the shutdown mutex retains after cancellation. Run `pnpm verify:formal`, then refresh `covered_files` with `node scripts/verify-formal.ts --print-covered --model verify-store-shutdown`. Record the audited Rust commit in `sync_commit` for reference and run `pnpm verify:formal:drift`. [Statechart and assumptions](../../../verification/tla/StoreShutdown.statechart.md)
