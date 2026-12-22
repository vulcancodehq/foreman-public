# test(watch): record which supervision changes watch does not report

## What changed

Added deterministic watch characterization tests for changes-requested stalls, lanes running past recent p90 duration, non-required workflow completion, and disarm payloads without reasons. Each silent result includes a neighbouring condition that watch reports.

## Why

Establish the current supervision gaps before designing alerts. Issue #550 records the evidence and routes missing signals to follow-up owners without adding events here.
