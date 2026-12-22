# refactor(pair-cli): split local commands and evaluate shared gates

## What changed

Pair accepts optional verification gate statuses on check events. Local commands use focused modules. QA scenario validation confines reference reads to the declaration directory. Pair validates effort removals before writing a separate user config and writes first when the edit targets the repository's `.pair.json`.

## Why

New verification gates can participate in landing without adding a Pair-specific state. Descriptor-relative reference reads prevent a symlink from redirecting validation outside the declaration directory.

## Decisions

Pair falls back to the existing check event when the gate list is unreadable. Reference paths must use real directory entries beneath the declaration directory. Pair uses gate types from Foreman's wire protocol and drops its direct `libc` and `base64` dependencies.
