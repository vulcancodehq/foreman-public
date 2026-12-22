# fix(refine): prefer local base tree and parallelize GitHub visual scenario hydration

## What changed

- `VisualTree::open` now prefers a materialized local base tree (`LocalVisualTree`) at the exact pinned `default_branch_sha` before falling back to GitHub API reads.
- On the GitHub fallback path, `VisualTree::inventory` traverses directory levels with bounded concurrency (`MAX_VISUAL_GITHUB_CONCURRENCY = 8`) and `VisualTree::read_many` fetches scenario blobs concurrently in deterministic input order.
- `visual_brief_evidence` and `missing_design_scenarios` use `VisualTree::read_many` instead of sequential per-scenario awaits.

## Why

Hydrating ~100 Visual QA scenarios on `foreman refine --brief-file` previously made ~129 sequential GitHub API calls even when the pinned base commit was already materialized locally, taking ~49 seconds and hitting the default 30-second CLI RPC timeout.
