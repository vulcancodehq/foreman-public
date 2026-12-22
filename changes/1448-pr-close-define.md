# refactor(cli): declare pr-close through define

## What changed

Declare `pr-close` through the shared command spec and move its handler into the lanes domain. Decode founder and delegated closure modes as a discriminated union.

## Why

Remove duplicated parsing and help while preserving usage, refusals, authority checks, output and exit codes.
