# fix(foremand): admit lanes whose base is the short default-head SHA refine writes

## What changed

`foreman plan` and launch admission now treat a ready issue as fresh when its `lane.base` is the repository's default-branch head in full or abbreviated to at least seven hex characters, compared case-insensitively. A base that names any other commit keeps the previous behaviour: held with `lane base freshness comparison unavailable`, or stale when a comparison says so.

## Why

`foreman refine` writes `lane.base` as a seven-character SHA, but the daemon only recognised the full forty-character `default_sha` as fresh. Every issue refined through the daemon was therefore held from `plan` and refused by `launch`.

## Decisions

- The match lives where the daemon builds its snapshot, which already injects an identical comparison for a base at the default head. Plan, launch admission, stale reasons and `refine` all read that one comparison, so they agree without separate checks.
- `refine` keeps writing short SHAs and no comparisons are fetched for older bases.
