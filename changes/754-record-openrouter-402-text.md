# feat(lanes): classify exhausted OpenRouter key credits

## What changed

Recognise the observed key-limit refusal as `credits_exhausted`, exempt it from the automatic attempt budget, and mark its route exhausted without a reset time until a credit probe reports usable credit. Resume refuses this kind and directs a fresh attempt through plan and launch. Command schemas, CLI documentation and the coordinator recovery guidance describe the new kind.

## Why

A spent OpenRouter key limit ends Claude Code with a host refusal. Recording that refusal keeps automatic attempts available for implementation and avoids selecting an exhausted route.

## Decisions

Match only the observed case-sensitive substring `Key limit exceeded`, including Claude's final error result. Empty-account HTTP 402 text remains unobserved and has no matcher. Null marks remain on disk after credit returns; fresh credit probes determine availability without changing writer inputs.
