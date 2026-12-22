# refactor(test): exercise context, authority and resume commands in process

## What changed

Run context, authority and resume input variants through their exported command entries. Retain one CLI process per output, error, stdin or lane configuration mechanism.

## Why

Reduce competing CLI processes in the shared test pool while preserving the existing behavioural assertions and CLI boundary coverage.
