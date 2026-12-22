# docs(coordinator): shrink Foreman startup context

## What changed

The entry confirms explicit route IDs directly. The entry and coordinator skills load route-specific and exceptional guidance from named references when it applies.

## Why

Coordinator startup needs room for live state, notices and handoffs across all supported hosts.

## Decisions

Check per-host rendered byte budgets for both skills and keep the startup estimate below 10,000 tokens, including the route listing used by plain-language requests.
