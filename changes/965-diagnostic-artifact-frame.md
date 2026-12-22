# feat(diagnostic): relay replay artifacts and extra trusted commits

## What changed

Programmatic diagnostic requests can opt in to replay evidence relay, with independently enforced file and byte caps, typed refusals and truncation, private retained files and reconciled summaries. Requests can also carry validated extra commits in the existing Git pack while keeping the run checkout unchanged.

## Why

The visual QA pipeline needs intact replay files and default-branch recipe inputs inside the diagnostic boundary. Existing CLI diagnostics and PR checks keep their default behavior.
