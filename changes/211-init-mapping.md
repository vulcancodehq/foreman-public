# fix(init): apply reviewed label mappings during setup

## What changed

`foreman init --mapping <file>` passes reviewed label renames, creates, and deletes to migration and checks the mapping's control issue against the effective config.

## Why

Existing trackers can retain label assignments when adopting contract labels instead of creating conflicting labels that block a later rename.
