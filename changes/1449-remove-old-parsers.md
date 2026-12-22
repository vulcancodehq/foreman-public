# refactor(cli): remove the retired command parsers

## What changed

Delete the unused command-definition and shared argument parsers. Move the surviving error, help and snapshot helpers into modules with their own responsibilities, and update their consumers.

## Why

Every command now uses define, so retaining the old parsers leaves an unused path for new commands. CLI help, refusals, exit codes, JSON output and lazy command imports stay unchanged.

## Decisions

Keep error classification and help independent of snapshot loading. Narrow snapshot option types and remove the retired file's lint budget instead of carrying warnings into the new modules.
