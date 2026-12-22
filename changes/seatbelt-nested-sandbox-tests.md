# fix(runtime): isolate nested macOS sandbox-exec tests for CI

## What changed

The macOS Rust CI job explicitly runs both live `sandbox-exec` tests. The default
runtime suite checks command construction and profile rendering on macOS and
verifies that Seatbelt requests fail closed on Linux.

## Why

macOS rejects nested Seatbelt initialization, so the live tests cannot start
their sandboxed subprocesses inside a Foreman lane.

## Decisions

The command-construction and live launch tests share one spawn fixture. Both live
tests use the ignored-test selector and require an unsandboxed macOS host.
