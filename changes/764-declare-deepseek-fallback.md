# chore(lanes): declare the deepseek-flash implementer fallback

## What changed

`.github/foreman.yml` declares the `deepseek-flash` implementer fallback route (OpenRouter, Claude Code harness, preset `deepseek-only`) under `implementer.fallbacks`. No other key changes.

## Why

Route selection and `foreman launch --route deepseek-flash` found only the primary route in this repository, so the OpenRouter fallback built in M13 could not be used when the primary route has no capacity.

## Decisions

The founder chose the values on 2026-10-21: effort medium, minimum credits 2 USD, 1M context window, compaction at 400k tokens, 64k output tokens. The model is the OpenRouter preset `deepseek-only`, which pins the provider.
