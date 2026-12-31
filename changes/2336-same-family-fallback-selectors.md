# fix(investigate): forward valid model and effort selectors to same-family verifiers

## What changed

The same-family fallback in `foreman-investigate` now forwards `effort` to Claude's `Agent` and `reasoning_effort` to Codex's `spawn_agent`. On Antigravity it builds the `<Name> (<Effort>)` selector that `invoke_subagent` accepts. Every host omits a selector its tool rejects.

## Why

Antigravity was told to pass the raw catalogue identifier, which its subagent tool rejects. Claude and Codex dropped the configured effort and had no instruction for a rejected parameter.

## Decisions

The mapping lives in the skill reference and mirrors `subagent_model` in `crates/foreman-host-config`, so the `foreman roles show --json` schema is unchanged.
