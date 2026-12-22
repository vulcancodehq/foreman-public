# fix(pair): ignore QA reviews marked for an earlier head

## What changed

The QA gate ignores a re-attributed review when its well-formed review header names another head. Head comparisons are case-insensitive. Duplicate current-head reviews and malformed markers still fail verification.

## Why

GitHub can move an earlier review onto a rewritten head with the same tree. Counting that review alongside the current head's review incorrectly blocked approved QA evidence.
