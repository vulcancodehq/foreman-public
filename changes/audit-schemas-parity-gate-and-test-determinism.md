# fix(contract): align v2 command schemas and harden verification

## What changed

Command result schemas accept live v2 lane, route, refinement, state and notice output while preserving legacy fixtures. The watch event inventory checks production emitters and coordinator event declarations. Workspace checks enforce package containment and process tests use explicit rendezvous.

## Why

Schema drift rejected valid CLI output. Test-only constructors and incidental event mentions could count toward parity, while fixed sleeps and an assumed dead PID made process tests sensitive to host state.

## Decisions

The slot renewal test releases its child on the first heartbeat. The CLI's one-second heartbeat minimum and the diagnostic RPC's one-second timeout minimum set the lower bounds for those tests.
