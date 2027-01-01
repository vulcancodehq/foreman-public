# feat(investigate): default founder investigations to RFC mode

## What changed

- `/foreman-investigate <topic>` and `/foreman investigate <topic>` draft an RFC without asking which mode to use. `--rfc` still works as an alias.
- `--qa`, `--issue`, `--question` and `--commit` select read-only Q&A. `/foreman` adds `--qa` to factual how/why questions, unless you wrote a mode flag yourself.
- Conflicting, repeated or unknown leading options are refused before drafting, and so is RFC mode for the coordinator.
- `foreman routes` reports the new default and `--qa` for `investigate`.

## Why

Plan and design requests stopped on a question about `--rfc` before any work started. Coordinator questions always carry `--issue`, `--question` and `--commit`, so they stay read-only.

## Decisions

- The standing rule in `AGENTS.md` that only the founder merges RFC PRs covers both the default and `--rfc`.
