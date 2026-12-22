# fix(tests): gate GitHub deadline tests on child readiness

## What changed

The hung read and write cases stay in the shared pool and use a controlled startup gate and mock clock, allowing the PID marker to become ready before advancing the injectable deadline. Await the actual child exit and retain the timeout and dead-child assertions.

## Why

Main run 40056839582 failed because the one-second deadline could kill the fake GitHub child before even its shell wrapper wrote the PID marker. A deterministic delayed-startup reproduction covers both reads and writes without real sleeps or load assumptions.

## Decisions

Observe the transport's real child through a pass-through spy on Node's execFile; transport spawning, stdin and cancellation remain exercised unchanged. The mock clock advances a 60-second test policy deadline without waiting in real time, adding no fixed wall-clock delay. Production code and deadlines stay unchanged. Remove the superseded shell-wrapper helper and bounded liveness polling.
