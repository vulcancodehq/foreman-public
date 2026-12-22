# fix(pair): refuse reviews served by a mismatched model

## What changed

Record the reviewer provider and credential source in results, status and job accounting. Include non-Anthropic providers in review attribution. Fail the Pair review check before posting when reported models do not match the configured reviewer model, retaining the served identity in the failed job.

## Why

A routed backend could serve a different model while Pair attributed and approved the review as the configured model.
