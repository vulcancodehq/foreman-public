# feat(qa): orchestrate UI Visual QA and default-branch Visual QA in foremand

## What changed

Foreman attests eligible UI pull requests from trusted scenario and recipe evidence and dispatches Visual QA in the background. It also assesses newly eligible declarations on default-branch merge commits and publishes their outcomes to the watch stream.

## Why

Open pull requests and merged scenario introductions need live Visual QA results after webhook delivery or catch-up sync.

## Decisions

PR assessments use the live head, trusted base and policy as their identity. A merge assessment has a separate identity and publishes its own check through the QA App.
