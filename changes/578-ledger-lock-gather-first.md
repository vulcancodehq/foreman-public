# fix(lanes): gather reads and stop processes before taking the ledger lock

## What changed

Resume, notify, stop and queue gather network evidence and stop processes before locking the ledger. PR-check revalidation and App check publication also run outside the lock, with a comparison before committing publication metadata. Launch shares its recording and replay helpers with the other budget writers. Stale evidence refuses with a retry hint.

A runtime guard rejects GitHub requests and process stops or signals while a ledger mutation holds the lock. Local file work, process identity probes and lane spawning remain allowed.

## Why

Slow GitHub reads and process shutdowns held the lock long enough for concurrent writers to time out and miss ledger updates.

## Decisions

Keep each writer's ordering explicit, with a shared gather helper and async lock scope enforcing the boundary. A changed record after a stop remains untouched for watch to reconcile; matching records are marked exited after a locked refusal.
