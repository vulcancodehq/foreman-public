# ci: run check on Markdown-only main pushes

## What changed

Removed the Markdown path filter from hosted main validation. Added a regression test for push filters and guards against workflows that post shortcut commit statuses or dispatch PR checks.

## Why

Foreman tests read README.md, AGENTS.md and docs/. Markdown-only main pushes must run those tests so documentation failures cannot remain hidden until the next code push.
