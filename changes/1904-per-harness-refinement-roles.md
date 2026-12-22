# feat(roles): configure refinement roles per harness

## What changed

The roles file stores a refinement drafter and verifier for each configured harness. `foreman roles show` and coordinator context report those entries. Earlier single entries still apply to their model's harness.

## Why

Claude, Codex and Antigravity coordinators can share one roles file while using the refinement models selected for their host.
