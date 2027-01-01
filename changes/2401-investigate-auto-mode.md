# feat(investigate): add opt-in auto mode and end-to-end delegation routing

## What changed

`foreman-investigate` accepts `--auto` in RFC mode. It approves the full bundle in advance: the session settles its recommendations before the final verification round, then opens, lands and files the RFC without another prompt. `/foreman` adds `--auto` only when the founder's message delegates the decisions, the merge and the filing together. `foreman routes` and the docs disclose the mode and its gates.

## Why

A founder who wants well-verified recommendations to land and file on their own still had to answer the handoff on every run.

## Decisions

Five gates over the final verifier reports must pass before any write outside the run directory. Afterwards only the status line, one log line and formatter output may change the RFC. The repository's deterministic hygiene check must pass before the push and before auto-merge is armed. A failed gate falls back to the usual handoff, and a repository without that check leaves the merge to the founder.
