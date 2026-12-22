# fix(tests): isolate host-only assumptions in lane sandboxes and fix boot-sync test stall

## What changed

Rust and host test fixtures use disposable paths and isolated environments. Boot-sync shutdown uses a pipelined RPC exchange to establish a waiting request before shutdown. The 30-lane soak runs with its own file descriptor limit.

## Why

Tests run inside Foreman lanes as well as on the host. A lane can have a lower descriptor limit, a temporary directory inside the checkout, and a Seatbelt sandbox that restricts nested profiles, PTY allocation, and set-ID bits.

## Decisions

The tests probe the relevant macOS restriction before omitting an unavailable kernel operation. Profile generation, workspace cleanup, host installation, and headless Antigravity checks still run in a lane.
