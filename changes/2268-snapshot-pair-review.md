# fix(foremand): trust only the reviewer App in goal outcomes

## What changed

The planning snapshot now applies the same `Pair review` rule as the rest of `foremand`: only the latest run of the configured Reviewer App counts. Other checks are kept as before.

## Why

The snapshot copied every stored `Pair review` entry. A run from another App, or an older failed run next to a newer passing one, could switch a goal between `waiting` and `unresolved`.

## Decisions

- Pull request checks in the snapshot carry only a name and a state. Nothing reads their optional `issuer`, `run`, `job` and `url` fields, and the snapshot schema is unchanged.
