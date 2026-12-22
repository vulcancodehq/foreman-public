# feat(authority): persist scoped founder delegation

## What changed

Added validated local authority grants, durable receipts, a deterministic evaluator and the `foreman authority` show/check/grant/update/revoke commands. Read commands and dry runs never write. Live issuance requires terminal confirmation; checks require lane identity. Process tests cover recovery, goal boundaries, retries, revocation, forged tracker text, store integrity and lane environment isolation.

## Why

Explicit founder delegation needs to survive process restart and compaction without treating tracker text or lane output as authority.

## Decisions

The founder-owned config store stays outside the ledger and contract. Consumer integration is left to the stage's dependent issues. History digests exclude the history field to avoid self-reference. The OS permission check remains a founder-run setup check; synthetic tests prove only the environment and store-validation portions.
