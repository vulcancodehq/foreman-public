# refactor(foremand): split RPC handling and simplify the native harness

## What changed

Founder and lane RPCs, build slots, and event streams have dedicated modules. Failed response serialization returns an internal RPC error. Foremand uses the shared broker transport and runs harness integration tests from the integration suite.

## Why

This keeps the authority checks, slot waits, and replay logic close to their handlers and consolidates broker transport settings.

## Decisions

The positional harness functions delegate to typed requests so existing lifecycle callers can migrate independently. Broker health still forwards status and telemetry in the existing wire format.
