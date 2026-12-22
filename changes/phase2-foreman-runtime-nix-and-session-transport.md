# refactor(runtime): harden process ownership and add session transport

## What changed

Foreman now keeps subprocess leaders unreaped while signaling their process groups. Failed lane starts hand their child and port lease to a background reaper. Runtime probes and signals use safe POSIX wrappers where available, and `foreman doctor` validates the Seatbelt launcher and profile without starting a subprocess.

## Why

Process group IDs can be reused after a leader is reaped. Keeping the leader through cleanup lets Foreman signal descendants safely. A shared session interface gives lanes and sidecars the same telemetry and a place to expose future attachment metadata.

## Decisions

Direct pipe sessions expose their existing output paths and report `attachable: false`. Live Seatbelt enforcement stays covered by macOS integration tests.
