# refactor(cli): declare setup, reporting and tracker commands

## What changed

Declare the remaining 19 setup, reporting and tracker commands through `define`, generating their help from typed flag specs. Add repeatable strings, optional duplicate refusal and prefixed usage diagnostics to the shared parser.

## Why

Remove copied parsers and help tables while preserving usage lines, JSON results, exit statuses and dependency injection.

## Decisions

Keep ci-profile's existing prefixed parse errors and command-specific error wrappers. As decided on the issue, activity, capacity-clear, install-distribution and upgrade reject a bare `--` terminator with usage. Keep repeatable flags as arrays and preserve absence where domain operations distinguish it from false.
