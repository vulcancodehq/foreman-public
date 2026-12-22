# feat(refine): generate subagent assignments with the brief

## What changed

`foreman refine --brief-file` writes drafter, verifier and correction assignments beside the brief and reports their paths. The coordinator uses those paths to delegate with one-line prompts.

## Why

Generated assignments carry the inputs, write boundaries and reply limits for each role without the coordinator rebuilding them for each dispatch.

## Decisions

The command stages the assignments and brief together and publishes the brief last. The version 1 receipt schema accepts older receipts, and Antigravity verifiers still use the read-only `research` subagent.
