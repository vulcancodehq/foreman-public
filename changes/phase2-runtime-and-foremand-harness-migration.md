# refactor(harness): share implementer drivers and report subprocess truncation

## What changed

Foreman now uses the shared harness crate for lane arguments, environment scrubbing, session detection and Antigravity prompt framing. Subprocess captures report whether the stdout or stderr byte limit was exceeded. Codex validates vision invocations and reports failed turns even when a result file exists. Antigravity explicitly rejects read-only vision requests.

## Why

Sharing the driver code removes duplicate AI parsers from the runtime and drops its YAML dependency. Explicit truncation lets reviewer subprocesses enforce the output limit while accepting complete responses that exactly fill it.
