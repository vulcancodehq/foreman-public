# refactor: apply the comment audit of src, test, Pair and scripts

## What changed

Move comment intent into private helpers, names and assertion messages. Correct invocation and terminal notes, remove the unused reproduction override and dead branches, and drop the unsupported Codex 0.155 prompt alternative.

## Why

Keep the founder-selected audit cleanup explicit in code while preserving existing behavior and retained rationale.
