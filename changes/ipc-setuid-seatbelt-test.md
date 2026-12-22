# fix(ipc): handle macOS Seatbelt set-ID stripping in config test

## What changed

The trusted-file test checks the on-disk mode of each fixture. It skips a setuid
or setgid case only when macOS strips the requested set-ID bits and the Seatbelt
probe confirms the test is sandboxed.

## Why

Seatbelt can clear set-ID bits even when `chmod` succeeds, leaving either
fixture with mode `0600` and causing a false test failure.

## Decisions

The test invokes `/usr/bin/sandbox-exec` directly with an empty environment.
The probe denies file-write operations on `/` so an enclosing Seatbelt profile
rejects the nested restriction even when it allows default operations.
