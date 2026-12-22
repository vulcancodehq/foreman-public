# refactor(run): reuse status's founder queue and plan.paused in the brief

## What changed

The version 1 run brief now takes `paused` from its plan and builds `founder_queue` with status's shared function.

## Why

Run and status should derive these values from the same sources so their output cannot drift.
