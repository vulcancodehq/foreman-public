# fix(ci): repair Visual QA gate ordering and packaging hangs

## What changed

An existing non-UI Visual QA pass stays valid when a file refresh returns no listing and the attestation still matches the live revision and policy. Native bundle packing and archive inspection use asynchronous child processes.

## Why

A duplicate webhook could revoke a current non-UI pass, and a stalled `tar` could block the event loop that runs the packaging test timeout.

## Decisions

Reuse the existing Visual QA backfill condition and let the existing test runner stop a stalled archive command.
