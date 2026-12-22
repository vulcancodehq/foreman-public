# fix(foremand): isolate live nested Seatbelt tests for sandboxed runs

## What changed

The default `foremand` suite runs the non-Seatbelt launcher scenarios and the
non-macOS check that Seatbelt fails closed. The macOS Rust CI job explicitly runs
both live daemon Seatbelt tests alongside the live runtime tests.

## Why

macOS rejects nested Seatbelt initialization, so the two live tests need an
unsandboxed macOS host.
