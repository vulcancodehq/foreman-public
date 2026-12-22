# feat(contract): identify decision questions and separate them from human actions

## What changed

Questions and decisions can carry issue-scoped identities, explicit answer and supersession links, declared owners and planning sources. Lint detects duplicate IDs, invalid links, owner mismatches and ambiguous legacy questions. Status and handover show unanswered questions and human completion tasks.

## Why

An unrelated later decision must not close another question. Human actions need different evidence from founder decisions or machine investigations.

## Decisions

Retain contract 2, snapshot format 1 and the legacy decisions API. Identities live in body headings; ambiguous legacy gates require explicit migration. Bodies record authority claims but do not authenticate consent.
