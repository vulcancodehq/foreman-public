# fix(issue-write): guard whole-body amendments against stale revisions

## What changed

Whole-body edits read the current issue, accept an optional expected body revision, re-read before writing and verify the written body. Dry runs report the revision for a later live call. Closed issues and stale revisions refuse without writing.

## Why

Concurrent amendments could silently overwrite another body change. The read guard narrows the race window and read-back detects a differing result; GitHub issue PATCH has no compare-and-swap.
