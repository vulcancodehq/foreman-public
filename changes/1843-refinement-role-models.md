# feat(coordinator): select refinement models from the roles file

## What changed

Foreman now supports `drafter` and `verifier` in the root-owned roles file. Coordinator context supplies the model, effort, harness and subagent selector, and each host uses the settings for its own subagents.

## Why

The founder can set different models and efforts for drafting and verification while keeping role selection in one validated file.

## Decisions

Draft corrections use the drafter role. Missing roles and roles configured for another host use the current host's inherited defaults.
