# refactor(test-support): remove unused CliRunner helper

## What changed

Removed the unused synchronous CLI runner and its re-export from `foreman-test-support`.

## Why

The last caller moved to `pair_cmd()` to scrub inherited lane environment variables.
