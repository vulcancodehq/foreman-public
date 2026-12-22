# fix(authority): preserve actions when adding grant classes

## What changed

Authority updates accept repeatable `--add-allow` to retain existing actions. Replacement updates name every removed action in previews, receipts and terminal confirmation. The coordinator’s founder command uses the additive flag.

## Why

Adding retry authority must not silently remove routine authority. Explicit `--allow` replacement remains available and now shows its changes.
