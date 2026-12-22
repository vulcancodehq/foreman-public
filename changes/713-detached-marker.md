# fix(test): wait for completed detached harness marker content

## What changed

The detached-harness survival check waits for the marker to contain `done`, tolerating its absence while polling within the existing five-second deadline. A gated child reproduces the empty-file interval and an injected clock covers a writer that never finishes.

## Why

File creation can become visible before its content, causing the survival check to fail even when the detached harness finishes successfully. The harness script and complete stdout assertion remain unchanged.
