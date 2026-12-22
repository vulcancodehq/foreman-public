# Recipe standards

Read before writing or repairing a recipe. Ground every command and handle in the consumer repository.

## Run layout and isolation

Use a unique absolute `VERIFY_RUN_DIR` outside version control for each run. If no suitable ignored default exists, ask where to put it instead of changing ignore rules without consent. Use an ephemeral port and `$VERIFY_RUN_DIR/scratch/` for disposable data. Keep `$VERIFY_RUN_DIR/evidence/` after cleanup. Record PIDs and the port file under `$VERIFY_RUN_DIR/state/`; write the cleanup log under `evidence/`. Never drive an instance that this run did not start. Recipes target isolated local or test environments only.

## Launch and doctor

Document the exact launch command, readiness signal, timeout, and matching teardown. A readiness signal may be a log line, answering port, or written port file. Timeout makes launch blocked. Launch records the process identity and command it started. Doctor is read-only: confirm the process is live, its version matches expectation, this run owns the port, and authentication is valid when needed. It must not change run files or app data.

## Drive and evidence

Use real user-facing routes, accessible names, data attributes, prompt strings, or field names. Prefer stable handles over screen coordinates or tab order. Drive through the same path users take; internal setters and test-only endpoints do not prove it. Capture the action, resulting state, and a second read-only view of the stored value. Check side effects as well as displayed responses. Mock only at an existing production boundary. Verify what a dry-run actually skips by observing files, network, and refs, rather than trusting its name.

## Cleanup and helpers

Stop only processes this run recorded starting. Before stopping, confirm the recorded command still matches the live process so a reused PID is not killed. Remove scratch state, keep evidence, and write the cleanup result into evidence. Run cleanup after failed attempts. Every shipped helper is executable and has an exact invocation in `SKILL.md`; it reads `VERIFY_RUN_DIR` as an absolute path and exits 2 when missing.
