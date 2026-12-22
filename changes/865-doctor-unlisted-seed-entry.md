# feat(diagnostic): warn about unlisted seed checkouts

## What changed

Doctor reports a non-blocking missing pnpm seed checkout entry and names the configuration and founder preparation fix. Missing seed refusals also name the absent entry. Setup and command documentation explain the warning.

## Why

Repositories omitted from the seed checkout list previously appeared healthy until a diagnostic needed an unprepared seed.
