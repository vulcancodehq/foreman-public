# refactor(authority): declare the command through the shared spec

## What changed

Authority uses generated help and a typed subcommand decoder. Its handler lives in `src/authority/command.ts`, and readiness receives parsed input. The store, confirmation, refusal exit codes and JSON results keep their existing behavior.

## Why

Remove the separate argument parser and duplicated flag help while keeping authority writes behind the existing checks.

## Decisions

Keep handler validation and the shared CLI failure path. As agreed in the issue, unknown or incomplete readiness flags use the shared parser error, and help takes priority over readiness/role scope refusals. Declared flags outside a readiness or role mode use the documented per-subcommand refusal text.

The command wiring passes the first argv word into the handler so it preserves the refusal when flags precede `role` or `readiness`, using only the shared parser. Mode values derive from the accepted-flag table, and update extends the grant flag set.
