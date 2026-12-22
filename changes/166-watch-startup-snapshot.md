# fix(watch): re-derive states after the first poll

## What changed

Watch refreshes the snapshot after its first successful poll before saving issue states.

## Why

An issue edited between startup and the first poll could otherwise leave stale states in the saved baseline and lose its change event.

## Decisions

Keep the startup snapshot for the first poll's config, then fetch a fresh snapshot unconditionally after that poll.
