# fix(diagd): default subprocesses to a UTF-8 locale

## What changed

Diagnostic PR checks and replay commands get a platform UTF-8 `LC_ALL` fallback.

## Why

PostgreSQL 18 can abort at startup on macOS when a headless recipe runs with an empty locale environment.

## Decisions

Use `en_US.UTF-8` on macOS and `C.UTF-8` elsewhere. Preserve nonblank locale values and inherit the replay locale for a blank drive override.
