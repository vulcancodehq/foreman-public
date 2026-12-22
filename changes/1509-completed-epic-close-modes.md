# fix(issue-write): close remaining completed-Epic review bypasses

## What changed

Decision close modes direct finished Epics to completed-Epic closure review. Epic and goal production links refuse verification issues closed as not planned. Completed-Epic reviews refuse a Reviewed date after the command's current UTC date.

## Why

A completed Epic needs a resolved closure review, and dropping verification does not establish a production outcome.

## Decisions

Keep empty-Epic decision closures, matching already-closed retries, duplicate verification links and legacy null closure reasons compatible. Read child stateReason in the existing closure query and use the command's injected UTC date.
