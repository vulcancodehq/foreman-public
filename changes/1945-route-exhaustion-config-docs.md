# docs(contract): align --route exhaustion text and pair config show README

## What changed

Contract §2 now states that an explicit `--route` stays subject to exhaustion checks, and says how harness, `primary`, named fallback and designer routes behave when exhausted. The Claude host README describes `implementer_harnesses` and the nullable `roles.implementer` in `pair config show --json`.

## Why

Both passages disagreed with the implementer roles behavior shipped in #1914. This corrects the descriptions only; runtime behavior, schemas and the contract version are unchanged.
