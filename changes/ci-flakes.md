# fix(ci): eliminate macos-e2e and lane_lifecycle test flakes

## What changed

- `foreman stop` no longer reports an internal error when a lane exits just before the signal reaches its process group.
- The macOS isolation probe accepts `ENOTCONN` as a dropped connection on `qa-founder.sock` and `diag.sock`. A bare close now settles the probe, and a partial reply fails it.
- macOS E2E polls limit each command whose failure they hide to 15 seconds and to the time left, so one hung command no longer uses up the whole wait.
- The macOS E2E doctor check retries a doctor run that crashes, times out or prints malformed JSON. It polls until every required check passes. Its failure message names each failing check and status from a closed list.

## Why

- On macOS, `killpg` returns `EPERM` for a process group whose members have all exited or are still exiting. The runtime read that as a refused signal, which made `restart_preserves_departing_parked_port_lease` fail in about 1 of 360 runs.
- When a daemon drops an unauthorized peer right after it accepts the connection, the client's write can fail with `ENOTCONN` as well as `EPIPE`.
- The doctor check stopped polling at the first command failure, or once strict mode passed with a required check skipped. It also hid which check failed.

## Decisions

- `EPERM` means that the lane has exited only when no live process remains in its group. Any other refusal still fails the stop.
- The doctor deadline is unchanged. Public logs did not retain which doctor check failed in `foreman-public` runs 51499366679 and 51512713908, so this change does not prove that failure fixed. The next one will name its check.
