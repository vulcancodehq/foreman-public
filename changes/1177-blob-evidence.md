# fix(visual): reuse blob evidence and read QA inputs from checkouts

## What changed

Snapshots retain scenario declaration text and derived reference metadata in private, bounded local storage keyed by repository and Git blob identity. QA readers use exact Git object bytes for commits available in their checkout.

## Why

Unchanged scenario files were downloaded on every fresh snapshot and QA run, exhausting the shared GitHub installation budget.

## Decisions

Live pinned tree reads establish blob identities before reuse under either read policy. Failed or truncated reads are not retained. Current scenario evidence is protected from retention eviction; commit-and-path tracker reuse retains its existing policy.
