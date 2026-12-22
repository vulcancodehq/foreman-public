# fix(watch): back off review-independent Visual QA holds

## What changed

Permission and lane configuration holds ignore review-only fingerprint changes and retry with exponential backoff, within the existing six-attempt limit. New heads and review-dependent holds retain their existing retry behavior.

## Why

Review changes cannot resolve missing check publication permission or invalid lane configuration. Backoff avoids repeated launches while allowing a repaired environment to take effect without restarting watch.
