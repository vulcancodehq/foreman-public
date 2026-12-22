# feat(lanes): pass the implementer model and effort to lanes through the launcher file

## What changed

Launch and resume add an optional implementer object to Pair's launcher file. Claude lanes update its resolved model from the session init event.

## Why

Pair can attribute lane pull requests using the model and effort Foreman actually launched.

## Decisions

The object is absent when no model is configured. Resume uses the ledger's recorded role and refreshes the resolved Claude model for each attempt.
