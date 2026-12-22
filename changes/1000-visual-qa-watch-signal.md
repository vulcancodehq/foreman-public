# feat(watch): signal unavailable required Visual QA scheduling

## What changed

Status alerts and doctor checks report a required Visual QA check without a scheduling watch. Watch enables scheduling from the repository checkout by default and refuses startup when required QA lacks scheduling, trusted configuration or a QA lane identity. `--no-visual-qa` preserves an explicit diagnostic opt-out and is forwarded by watch services.

Watch heartbeats and status include the scheduling mode beside the CLI version. Older heartbeats remain readable with an unknown mode.

## Why

A required Visual QA check can otherwise leave every PR waiting without reporting that no watch can publish it.
