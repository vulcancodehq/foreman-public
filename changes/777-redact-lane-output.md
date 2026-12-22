# fix(lanes): redact loaded credentials from relayed output

## What changed

Live and recovery relays redact loaded credential values and GitHub installation tokens from founder-side transcripts, reports and results. Recovery offsets count redacted bytes and private lane files stay intact.

## Why

A failing harness assertion could expose model credentials in stored founder-side output.

## Decisions

Match loaded strings of at least eight characters and their JSON-escaped forms, longest first. Redact complete lines before frame splitting and replay from byte zero to resume the redacted stream without a new persisted offset format.
