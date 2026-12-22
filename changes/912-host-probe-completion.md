# fix(scenarios): capture final checker completion and report unfinished commands

## What changed

Host probes observe the final output line even without a trailing newline. Host turns report command items that started or were in progress without a matching completion, and the checker assertion includes those unfinished commands in its failure diagnostic.

## Why

A missing checker completion should identify the unfinished command, while a completed checker must remain observable regardless of newline termination. A final success claim still cannot substitute for a completed checker action.

## Decisions

The synthetic event-order regression and the coordinator's earlier bounded investigation establish the capture guarantees. The cause of the original intermittent host omission remains unidentified; no retry, timeout change or relaxed completion assertion is introduced.
