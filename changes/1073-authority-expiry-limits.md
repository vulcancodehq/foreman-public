# feat(authority): apply per-action expiry limits and preview renewal reminders

## What changed

Grant and update allow up to 365 days for implementation-choice, recovery-followup, retry-extension and acceptance-change. Other actions, including mixed grants, retain a 30-day limit. Store validation uses the same limits for active and revoked records.

Authority show exposes due reminders within seven days of expiry, with a revision-specific alert key, deterministic message and exact renewal preview. The coordinator sends them through the existing deduplicated alert path on each wake.

## Why

Routine grants need fewer founder renewals while broader authority retains a short review window. Expiry reminders make renewals visible without renewing grants automatically.
