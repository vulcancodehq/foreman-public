# chore(lanes): run foreman's lanes at medium implementer effort

## What changed

A repository `.pair.json` sets `implementer_effort` to `medium`. Foreman's own implementer lanes now launch at medium effort. The model and every other Pair setting still come from the global Pair config.

## Why

The founder chose medium effort for this repository only. `.pair.json` is the only per-repository Pair override today.

## Decisions

The file sets a single key, so every other setting stays with the global config.
