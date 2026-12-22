# fix(doctor): use portable shell test for replay access probes

## What changed

Replay access probes use the POSIX shell's built-in `test` for read, execute and write checks on macOS and Linux. The sudo argv shape, answer parsing and doctor statuses stay unchanged.

## Why

macOS has no `/usr/bin/test`, so the probes incorrectly reported readable files as inaccessible and could conceal diagnostic write access. A real-shell regression covers readable temporary files and the Node executable; existing injected cases cover denied and allowed writes.
