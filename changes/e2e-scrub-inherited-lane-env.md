# fix(e2e): scrub inherited lane env vars when spawning CLI test binaries

## What changed

Foreman and Pair integration tests clear inherited lane credentials, socket
overrides, and JSON formatting settings when constructing CLI commands.

## Why

Running the suite from a Foreman lane made commands use the lane's credentials
with test daemons, causing authentication failures.

## Decisions

The shared scrub list also covers Pair's launcher and config overrides. Tests
apply their fixture environment after scrubbing.
