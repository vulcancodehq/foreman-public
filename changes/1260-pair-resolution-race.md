# fix(pair): clear pending resolution state with the final reply

## What changed

Posting the last resolution reply removes the pending list and any stale publication error before saving the job record. The finished-round polling test waits for the pending field to be absent.

## Why

Two consecutive writes briefly exposed an empty pending list, causing an intermittent assertion failure in the main check workflow.

## Decisions

Clear the completed publication state in the reply's existing write. Partially posted lists continue to retain only the unposted entries.
