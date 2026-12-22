# feat(issue-write): append decisions and questions to closed issues

## What changed

Body-only decision appends and questions with an existing decision gate work on
closed issues, including dry runs and identical retries. Accompanying metadata
edits still refuse, and revision and read-back protections remain in place.

## Why

The coordinator must be able to record the outcome of a founder step after that
step closes an issue, without reopening it or changing its labels or relations.
