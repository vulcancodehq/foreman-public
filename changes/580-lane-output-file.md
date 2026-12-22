# fix(lanes): preserve harness output across relay failures

## What changed

Identity lanes write stdout directly to a private file in the lane home. The relay tails the file, and recovery fills missing founder-side transcript bytes and handoff files. Liveness and stop follow both the broker and harness identities. Launch, resume and notify accept a positive `--start-timeout` in seconds, defaulting to 120.

## Why

A failed pipe in the identity chain could interrupt harness output, and the fixed 30 second bound could classify a slow network start as hung.

## Decisions

Keep the existing broker pid and add an optional harness process identity. Stop an unregistered harness if its initial registration frame fails. Recover through the existing sudo boundary, outside ledger locks. Read commands and dry runs remain read-only.
