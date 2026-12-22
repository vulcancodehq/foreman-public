# feat(lanes): select implementer routes by capacity

## What changed

Usage-limit exits record machine-wide route exhaustion through the reset. Launch, queued launch and live plan select primary then declared fallbacks with enough OpenRouter key credit. Explicit routes override automatic selection. The read-only capacity command reports all routes, balances and reasons.

## Why

New work can use a funded fallback while the subscription is exhausted and return to primary automatically after reset.

## Decisions

Marks are locked separately from the ledger and only extend exhaustion; repeated exit handling converges. Failed credit probes and corrupt marks block automatic selection. Mark-write failures are reported while lane exits and host failures still persist. Unlimited key credit is unavailable. Resume and notify retain their recorded routes.
