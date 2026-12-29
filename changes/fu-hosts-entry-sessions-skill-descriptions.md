# fix(test): align entry_sessions host test with compact skill descriptions

## What changed

The Claude slash-command menu check in `test/hosts/entry_sessions.py` now expects the opening words of each installed skill's frontmatter description.

## Why

PR #1937 compacted the `/foreman` and `/foreman-coordinator` descriptions, but the check still expected the old wording, so `pnpm test:hosts` failed.

## Decisions

The check matches the first four words because Claude wraps and truncates longer descriptions in the menu.
