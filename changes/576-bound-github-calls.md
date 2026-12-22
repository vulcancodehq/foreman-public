# fix(github): bound and classify every GitHub call

## What changed

All GitHub reads, App writes and token or installation fetches share deadlines, classified failures and bounded retry backoff. Watch cancellation kills GitHub children. Reads recover from transient failures; writes retry only connection establishment and explicit rate limits, preserving uncertain outcomes for reconciliation.

## Why

A stalled GitHub request could freeze watch indefinitely, cancellation left child processes alive, and primary rate limits failed immediately.

## Decisions

Keep existing fetcher signatures using an AsyncLocalStorage context. Reset hints use one bounded rate_limit read after the first rate-limit failure. A repository check guards transport ownership and permits only named local credential probes outside it.
