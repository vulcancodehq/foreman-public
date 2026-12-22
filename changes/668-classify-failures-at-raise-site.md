# refactor(cli): declare failure prefixes beside command handlers

## What changed

Command modules declare their runtime failure prefixes. The CLI formats failures without a command prefix table, and commands create classified usage errors through one shared helper.

## Why

Keep failure classification and diagnostics consistent as commands are added, preserving existing stderr text, exit statuses and JSON runtime failures. All registered commands are checked for stderr-only JSON usage failures.
