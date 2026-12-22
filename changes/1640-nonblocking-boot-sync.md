# fix(foremand): serve requests during startup GitHub sync

## What changed

After lane recovery and revocation retries, foremand serves founder, lane and webhook requests while it syncs registered repositories. Launch and bootstrap wait for their own repository to finish syncing or report a failure.

## Why

A slow GitHub sync could cause post-upgrade doctor probes to time out and leave recovered lanes and webhook deliveries waiting.

## Decisions

Foremand records the pending repositories before accepting requests and runs startup sync before periodic catch-up in the same background task. Each repository sync runs in its own task so a failure or panic releases admission for that repository and lets the sweep continue. Waiting requests preserve subsequent frames on the same connection.
