# feat(refine): hand refinement drafts to the coordinator by file

## What changed

Refine briefs name a deterministic draft path under Foreman's state directory. The drafter writes there and returns a path and short summary; the coordinator reviews and corrects that file and passes its path to dry-run and apply. Missing draft files produce a refusal finding with exit 1. Stdin remains supported.

## Why

Returning full drafts to the coordinator and repeating them in apply heredocs consumes coordinator context. Sharing the file path removes that repetition.
