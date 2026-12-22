# fix(workflow): reject . and .. repository segments in publish-backlog

## What changed

Reject repository owners or names equal to `.` or `..`. Guard default receipt paths so they stay strictly within the publish-backlog state root, and regenerate the embedded stage copies.

## Why

Malformed manifests could otherwise place publication receipts outside their state directory. Explicit `--state-dir` overrides remain a founder choice.
