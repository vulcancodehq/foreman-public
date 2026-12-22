# fix(health): require head-only recovery for config-declared release incidents

## What changed

Config-declared releases recover only at the newest commit with a release result. Pending, missing or failed newer results keep ordinary admission stopped. Later successful releases do not repeat a recovery event.

## Why

An intervening stale-skipped release job concludes SUCCESS without publishing and must not clear an older incident once the newest release result registers.

## Decisions

Commits with no release result remain skipped, including heads whose checks have not registered yet. During this registration gap an older success can temporarily lift admission stops. No schema, lint rule or contract version changes are needed.
