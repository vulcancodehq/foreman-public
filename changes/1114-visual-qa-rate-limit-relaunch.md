# fix(visual): defer rate-limited QA retries and skip no-scope snapshots

## What changed

Visual QA records GitHub reset times as optional ledger retry deadlines. Watch waits for those deadlines before relaunching failed publication attempts, with bounded exponential backoff when no future reset is available.

No-scope PR classification uses a bounded GraphQL scope read and the trusted policy instead of a full snapshot. Ambiguous, truncated, visual or acceptance-changing inputs retain the full path.

## Why

Repeated rate-limited attempts amplified GitHub API exhaustion. Full snapshots also spent the founder credential budget on PRs without visual scope.

## Decisions

Keep older ledger rows valid and preserve non-rate-limit retry behavior, review holds and the attempt cap. Keep retry deadlines internal when projecting `lanes --json`, preserving its published schema. A missing target falls back to snapshot classification so missing PRs retain the existing refusal. Build shortcut attestations with the existing attestation builder so their identity and publication behavior match full no-scope classification.
