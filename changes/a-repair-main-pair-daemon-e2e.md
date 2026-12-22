# fix(e2e): update revoked-cap park-armed assertion and stabilize subscribe wait

## What changed

The Pair end-to-end test checks that retrying `--park-armed` with the revoked lane capability returns `parked_armed` for the same attempt and PR. It also checks that the capability is refused for another PR and for a regular lane RPC.

## Why

Automatic parking can race with the implementer, so the daemon accepts a retry for the already parked attempt and PR. Under CI load, an earlier watch stream could still be closing when the next command started, which could hide the new subscription from the test.

## Decisions

Wait for earlier watch streams to close before starting each cursor check. Allow 15 seconds for the new subscription and 20 seconds for the Pair watch. Report the exit code, stdout, and stderr if Pair exits before subscribing.
