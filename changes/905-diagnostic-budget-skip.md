# fix(diagnostic): skip later runs after a budget timeout

## What changed

A diagnostic step that times out exhausts the shared budget, so later runs
report `skipped: "budget"` even when the wall clock still shows time remaining.

## Why

A step timeout could complete before the wall clock reached the budget deadline,
allowing another run to start. The existing descendant cleanup and evidence test
now freezes the clock to reproduce that ordering and keeps all its assertions.
