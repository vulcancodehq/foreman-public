# feat(checks): publish post-merge check results

## What changed

`run-check --publish` posts an App-authored issue comment with the result and a content-addressed reference to retained evidence. Repeated publication updates that comment only when its content changes.

## Why

The contract requires a durable GitHub result without turning verification into a merge or CI gate.

## Decisions

Issue comments use existing App permissions and do not enter commit status checks. Published host identity is a stable hash alias.
