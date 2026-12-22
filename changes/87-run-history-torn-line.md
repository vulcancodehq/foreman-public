# fix(run): tolerate a torn last session line at startup

## What changed

Run history now uses the shared tolerant session reader. A torn final line leaves the next brief's `last_session` null.

## Why

An interrupted append to `sessions.jsonl` previously made every later run fail while reading history.

## Decisions

The regression test uses injected run dependencies to reach startup history without starting a coordinator session.
