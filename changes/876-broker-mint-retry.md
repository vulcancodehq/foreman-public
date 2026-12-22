# fix(broker): retry transient readiness and Pair publication failures

## What changed

Retry transient token readiness reads within the existing three-read, 2.75-second budget. Report sanitized key read, JWT, mint request and readiness failures to callers and the usage log. Pair API publication retries pre-request broker failures and EPIPE with bounded backoff, and counts failed final fetches within its sync budget.

## Why

Transient broker failures aborted lane publication, sometimes after the remote branch was already published, without identifying the failing stage.

## Decisions

Keep minting's existing transport retry policy and per-call repository token scope. HTTP failures from the publication request still fail immediately. Exhausted publication retries do not add remote-tree rerun detection.
