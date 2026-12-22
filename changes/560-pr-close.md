# feat(lanes): close pull requests after a founder decision

## What changed

Add `foreman pr-close` with founder authority, dry-run output, running-lane and auto-merge refusals, App-only closure and state read-back. Document it and route coordinator PR closures through it.

## Why

A decided PR close should not require the founder to execute the command by hand.

## Decisions

Require `--founder` without adding a grant class. Treat closing references and the branch issue independently as ownership evidence. Leave branches, commits and local records untouched.
