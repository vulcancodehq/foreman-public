# fix(foremand): keep the repository catalog for planning during a refresh

## What changed

- While `foremand` refreshes a repository's catalog, `bootstrap`, `plan`, `reconcile` and `refine.next` keep using the last published catalog. Goals that select by `type` or `priority` no longer fail during each catch-up sync.
- Automatic arming and `rearm` still refuse with `repo-catalog-unavailable` while a refresh is in flight, and after one that failed or was incomplete.

## Why

Each refresh cleared the cached catalog before it asked GitHub for a new one. Until the answer arrived, planning knew no issue types or labels.

## Decisions

- One read under one lock returns the catalog and whether it is fresh, so an old catalog is never paired with a newer refresh's freshness.
- A confirmed refresh failure still clears the catalog for planning too, so the failure stays visible.
